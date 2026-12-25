//! Account and first-page activity refresh operation.

use futures::future::join;

use crate::{
    AccountSnapshot, DomainError, ResourcePhase, ResourceState, WalletClientError,
    WalletOperationOutcome, WalletUpdate,
};

use super::WalletClient;
use super::activity::{
    PAGE_SIZE, apply_refreshed_activity_page, build_refresh_requests, mark_loading_cancelled,
};
use super::provider::{ActivityPage, parse_account, parse_activity};
use super::state::{OperationFamily, ensure_running, update};

#[uniffi::export]
impl WalletClient {
    /// Refreshes account and first-page activity data concurrently.
    ///
    /// Each resource publishes independently. One request can succeed while
    /// the other fails, which produces [`WalletOperationOutcome::PartiallyCompleted`].
    /// A newer refresh supersedes the older refresh and cancels its host requests.
    pub async fn refresh(&self) -> Result<WalletUpdate, WalletClientError> {
        self.refresh_resources(true).await
    }

    /// Recovers pending sends and refreshes the account without fetching activity.
    /// Shares cancellation and supersession with [`Self::refresh`].
    pub async fn refresh_account(&self) -> Result<WalletUpdate, WalletClientError> {
        self.refresh_resources(false).await
    }
}

impl WalletClient {
    async fn refresh_resources(
        &self,
        with_activity: bool,
    ) -> Result<WalletUpdate, WalletClientError> {
        // A client has no runtime of its own, so startup recovery is driven by
        // the first host-polled async operation. Resolution failure must not
        // prevent the independent read-only refresh from proceeding.
        let _ = self.resolve_pending().await;

        let (generation, requests, previous_request_ids) = {
            let mut state = self.lock()?;
            ensure_running(&state)?;

            let config = state.config.clone();
            let account_id = state.allocate_request_id()?;
            let activity_id = with_activity
                .then(|| state.allocate_request_id())
                .transpose()?;

            let requests = build_refresh_requests(&config, account_id, activity_id)?;

            state.refresh_generation = state
                .refresh_generation
                .checked_add(1)
                .ok_or(WalletClientError::IdentifierExhausted)?;
            let generation = state.refresh_generation;

            let mut request_ids = vec![account_id];
            request_ids.extend(activity_id);
            let mut previous_request_ids = state
                .active_refresh
                .replace((generation, request_ids))
                .map(|active| active.1)
                .unwrap_or_default();
            if with_activity {
                if let Some((_, page_request_id)) = state.active_pagination.take() {
                    previous_request_ids.push(page_request_id);
                }
                state.snapshot.activity.resource = ResourceState::loading();
                state.snapshot.activity.pagination_resource = ResourceState::idle();
            } else {
                mark_loading_cancelled(&mut state.snapshot.activity.resource);
            }

            state.snapshot.account_resource = ResourceState::loading();
            state.next_revision()?;

            (generation, requests, previous_request_ids)
        };

        for request_id in previous_request_ids {
            self.transport.cancel(request_id).await;
        }

        let (account, activity) = join(self.transport.execute(&requests.0), async {
            let request = requests.1.as_ref()?;
            Some(self.transport.execute(request).await)
        })
        .await;

        let account = account.and_then(|body| parse_account(&body));
        self.publish_refresh_component(generation, RefreshValue::Account(account))?;

        if let Some(activity) = activity {
            let activity = activity.and_then(|body| parse_activity(&body, PAGE_SIZE));
            self.publish_refresh_component(generation, RefreshValue::Activity(activity))?;
        }

        let mut state = self.lock()?;
        if !state.is_current(OperationFamily::Refresh, generation) {
            return Ok(update(WalletOperationOutcome::Superseded, 0, &state));
        }

        state.active_refresh = None;

        let account_failed = state.snapshot.account_resource.phase == ResourcePhase::Failed;
        let activity_failed =
            with_activity && state.snapshot.activity.resource.phase == ResourcePhase::Failed;
        let outcome = match (account_failed, activity_failed) {
            (false, false) => WalletOperationOutcome::Completed,
            (true, _) if !with_activity => WalletOperationOutcome::Failed,
            (true, true) => WalletOperationOutcome::Failed,
            _ => WalletOperationOutcome::PartiallyCompleted,
        };

        Ok(update(outcome, 0, &state))
    }
}

#[uniffi::export]
impl WalletClient {
    /// Cancels the active refresh and requests cancellation of its provider requests.
    ///
    /// This method has no effect when no refresh is active.
    pub async fn cancel_refresh(&self) -> Result<(), WalletClientError> {
        let request_ids = {
            let mut state = self.lock()?;
            let request_ids = state
                .active_refresh
                .take()
                .map(|active| active.1)
                .unwrap_or_default();
            if !request_ids.is_empty() {
                mark_loading_cancelled(&mut state.snapshot.account_resource);
                mark_loading_cancelled(&mut state.snapshot.activity.resource);
                state.next_revision()?;
            }

            request_ids
        };

        for request_id in request_ids {
            self.transport.cancel(request_id).await;
        }

        Ok(())
    }
}

impl WalletClient {
    fn publish_refresh_component(
        &self,
        generation: u64,
        value: RefreshValue,
    ) -> Result<(), WalletClientError> {
        let mut state = self.lock()?;
        if !state.is_current(OperationFamily::Refresh, generation) {
            return Ok(());
        }

        match value {
            RefreshValue::Account(result) => match result {
                Ok(account) => {
                    state.snapshot.account = Some(account);
                    state.snapshot.account_resource = ResourceState::ready();
                }
                Err(error) => state.snapshot.account_resource = ResourceState::failed(error),
            },
            RefreshValue::Activity(result) => match result {
                Ok(page) => {
                    apply_refreshed_activity_page(&mut state, page);
                    state.snapshot.activity.resource = ResourceState::ready();
                }
                Err(error) => state.snapshot.activity.resource = ResourceState::failed(error),
            },
        }

        state.next_revision()?;

        Ok(())
    }
}

enum RefreshValue {
    Account(Result<AccountSnapshot, DomainError>),
    Activity(Result<ActivityPage, DomainError>),
}
