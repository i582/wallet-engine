use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::channel::oneshot;
use futures::executor::block_on;
use serde_json::{Value, json};
use ton::ton_core::cell::TonHash;
use ton::ton_core::traits::tlb::TLB;
use ton::ton_wallet::{WALLET_SUBWALLET_ID_DEFAULT_TESTNET, WalletData, WalletVersion};
use wallet_engine::{
    HttpRequest, HttpRequestId, JournalKey, Network, PrepareTransferRequest, PreparedTransfer,
    ProtectedSecretRef, ProviderConfig, SendAmount, SendExpiration, SendIntent, SendMessage,
    SendMessageBody, SendPhase, SendPreviewRequest, StatuslessHostError, TransferSubmissionError,
    WalletClient, WalletClientConfig, WalletClientError, WalletPlatformHost, WalletStatuslessHost,
    WalletTransferPairHost,
};

use super::support::{MemoryPlatformHost, test_wallet};

struct Relay {
    platform: Arc<MemoryPlatformHost>,
    state: &'static str,
    sync_time: u64,
    indexed_on: Option<usize>,
    with_data: bool,
    outcome: Result<(), TransferSubmissionError>,
    calls: Mutex<Vec<&'static str>>,
    transfers: Mutex<Vec<PreparedTransfer>>,
}

impl Relay {
    fn new(state: &'static str, outcome: Result<(), TransferSubmissionError>) -> Arc<Self> {
        Arc::new(Self {
            platform: Arc::new(MemoryPlatformHost::default()),
            state,
            sync_time: 1_800_000_000,
            indexed_on: None,
            with_data: false,
            outcome,
            calls: Mutex::default(),
            transfers: Mutex::default(),
        })
    }

    fn client(self: &Arc<Self>) -> Arc<WalletClient> {
        let secret = ProtectedSecretRef {
            value: "pair-key".into(),
        };
        self.platform
            .store_test_secret(&secret, test_wallet().recovery_phrase_bytes());
        WalletClient::new_statusless(
            WalletClientConfig {
                record_id: "pair-wallet".try_into().expect("record id"),
                address: test_wallet().testnet_address().try_into().expect("address"),
                public_key: test_wallet().public_key(),
                local_secret_ref: Some(secret),
                network: Network::Testnet,
                send_validity_seconds: 300,
                resolution_margin_seconds: 60,
                providers: ProviderConfig::standard(Network::Testnet),
            },
            self.clone(),
            self.platform.clone(),
        )
        .expect("client")
    }
}

#[async_trait]
impl WalletStatuslessHost for Relay {
    async fn execute_statusless(
        &self,
        request: HttpRequest,
    ) -> Result<Vec<u8>, StatuslessHostError> {
        let (name, response) = if request.url.contains("/api/v2/getAddressInformation?") {
            let mut account = json!({
                "state": self.state, "balance": "100", "sync_utime": self.sync_time
            });
            if self.with_data {
                let key =
                    TonHash::from_slice(&test_wallet().public_key()).expect("test wallet key");
                let mut data = WalletData::new(WALLET_SUBWALLET_ID_DEFAULT_TESTNET, key);
                data.seqno = 42;
                let code = WalletVersion::get_code(WalletVersion::Wallet).expect("wallet code");
                account["code"] = json!(code.to_boc_base64().expect("code BOC"));
                account["data"] = json!(data.to_boc_base64().expect("data BOC"));
            }
            ("account", json!({"ok": true, "result": account}))
        } else if request.url.ends_with("/api/v2/jsonRPC") {
            let rpc: Value = serde_json::from_slice(&request.body).expect("JSON-RPC request");
            assert_eq!(
                rpc["method"], "runGetMethod",
                "must not broadcast a separate BOC"
            );
            assert_eq!(rpc["params"]["method"], "seqno");
            (
                "seqno",
                json!({"ok": true, "result": {"stack": [["num", "0x2a"]]}}),
            )
        } else if request.url.ends_with("/api/emulate/v1/emulateTrace") {
            (
                "emulate",
                json!({
                    "mc_block_seqno": 42,
                    "trace": {"tx_hash": "root", "children": []},
                    "transactions": {"root": {
                        "account": test_wallet().testnet_address(),
                        "total_fees": "3",
                        "description": {
                            "aborted": false,
                            "compute_ph": {"success": true, "exit_code": 0},
                            "action": {
                                "success": true, "result_code": 0,
                                "tot_actions": 1, "skipped_actions": 0, "msgs_created": 1,
                                "total_action_fees": "1", "total_fwd_fees": "3"
                            }
                        }
                    }}
                }),
            )
        } else if request.url.contains("/api/v3/transactionsByMessage?") {
            let lookup = 1 + self
                .calls
                .lock()
                .expect("calls")
                .iter()
                .filter(|&&name| name == "executed")
                .count();
            let transactions = if self.indexed_on == Some(lookup) {
                json!([{"hash": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=", "lt": "42"}])
            } else {
                json!([])
            };
            ("executed", json!({"transactions": transactions}))
        } else if request.url.contains("/api/v2/getTransactions?") {
            ("activity", json!({"ok": true, "result": []}))
        } else if request.url.contains("/api/v3/pendingTransactions?") {
            ("pending", json!({"transactions": []}))
        } else if request.url.contains("/api/v3/walletStates?") {
            ("wallet", json!({"wallets": [{"seqno": 42}]}))
        } else {
            panic!("unexpected provider request");
        };
        self.calls.lock().expect("calls").push(name);
        Ok(response.to_string().into_bytes())
    }

    async fn cancel_statusless(&self, _: HttpRequestId) {}
}

#[async_trait]
impl WalletTransferPairHost for Relay {
    async fn submit_transfer_pair(
        &self,
        transfer: PreparedTransfer,
    ) -> Result<(), TransferSubmissionError> {
        let record = self
            .platform
            .load_journal(JournalKey {
                record_id: "pair-wallet".into(),
                slot: "outgoing-transfer".into(),
            })
            .await
            .expect("journal read")
            .expect("persist before handoff");
        let journal: Value = serde_json::from_slice(&record.payload).expect("journal");
        assert_eq!(journal["stage"], "ready_to_submit");
        assert_eq!(
            journal["signed_boc_base64"],
            transfer.external_boc.to_base64()
        );
        assert_eq!(journal["seqno"], transfer.seqno);
        assert_eq!(journal["valid_until"], transfer.valid_until);
        self.calls.lock().expect("calls").push("submit");
        self.transfers.lock().expect("transfers").push(transfer);
        self.outcome.clone()
    }
}

fn message(value: &str) -> SendMessage {
    SendMessage {
        destination: test_wallet().testnet_address().try_into().expect("address"),
        amount: SendAmount::exact(value).expect("amount"),
        body: SendMessageBody::Empty,
        bounce: false,
        state_init: None,
    }
}

fn request(id: &str) -> PrepareTransferRequest {
    PrepareTransferRequest {
        operation_id: id.try_into().expect("operation id"),
        intent: SendIntent {
            expiration: SendExpiration::EngineDefault,
            messages: vec![message("50")],
        },
        gasless_messages: None,
    }
}

fn preview_request() -> SendPreviewRequest {
    SendPreviewRequest {
        intent: request("preview").intent,
    }
}

#[test]
fn paired_preview_returns_the_same_quote_with_one_account_read() {
    let mut relay = Relay::new("active", Ok(()));
    Arc::get_mut(&mut relay).expect("unique relay").with_data = true;
    let client = relay.client();
    let normal = preview_request();
    let gasless = vec![message("20"), message("10")];
    let expected = block_on(client.preview_send(normal.clone())).expect("normal quote");
    let mut internal = normal.clone();
    internal.intent.messages = gasless.clone();
    let sign = block_on(client.preview_sign_message(internal)).expect("gasless validation");
    assert_eq!(
        *relay.calls.lock().expect("calls"),
        ["account", "emulate", "account"]
    );
    relay.calls.lock().expect("calls").clear();

    let preview = block_on(client.preview_transfer_pair(normal, gasless)).expect("paired quote");
    assert_eq!(preview, expected);
    assert_eq!(preview.valid_until, sign.valid_until);

    assert_eq!(*relay.calls.lock().expect("calls"), ["account", "emulate"]);
    assert_eq!(relay.platform.secret_read_count(), 0);
    assert!(relay.transfers.lock().expect("transfers").is_empty());
}

#[test]
fn paired_preview_reuses_the_fallback_getter_and_preserves_exact_expiration() {
    let relay = Relay::new("active", Ok(()));
    let mut normal = preview_request();
    normal.intent.expiration = SendExpiration::Exact {
        unix_timestamp: 1_800_000_123,
    };
    let preview = block_on(
        relay
            .client()
            .preview_transfer_pair(normal, vec![message("30")]),
    )
    .expect("paired quote");
    assert_eq!(preview.valid_until, 1_800_000_123);
    assert_eq!(
        *relay.calls.lock().expect("calls"),
        ["account", "seqno", "emulate"]
    );
    assert_eq!(relay.platform.secret_read_count(), 0);
}

#[test]
fn invalid_relay_batches_are_refused_before_provider_access() {
    let relay = Relay::new("active", Ok(()));
    let client = relay.client();
    let mut all = message("1");
    all.amount = SendAmount::All;
    for messages in [vec![], vec![message("1"); 256], vec![message("1"), all]] {
        let mut sign = preview_request();
        sign.intent.messages = messages.clone();
        let error = block_on(client.preview_sign_message(sign)).expect_err("invalid sign intent");
        let paired = block_on(client.preview_transfer_pair(preview_request(), messages));
        assert_eq!(paired, Err(error));
    }
    assert!(relay.calls.lock().expect("calls").is_empty());
    assert_eq!(relay.platform.secret_read_count(), 0);
}

#[test]
fn paired_preview_preserves_wallet_and_expiration_refusals() {
    for state in ["frozen", "active"] {
        let relay = Relay::new(state, Ok(()));
        let client = relay.client();
        let mut normal = preview_request();
        normal.intent.expiration = SendExpiration::Exact {
            unix_timestamp: 1_800_000_000,
        };
        let expected = block_on(client.preview_send(normal.clone())).expect_err("invalid preview");
        let paired = block_on(client.preview_transfer_pair(normal, vec![message("30")]));
        assert_eq!(paired, Err(expected));
        assert_eq!(relay.platform.secret_read_count(), 0);
    }
}

#[test]
fn active_wallet_sends_both_variants_with_one_account_and_one_seqno_read() {
    let relay = Relay::new("active", Ok(()));
    let mut request = request("distinct");
    request.intent.messages = vec![message("101")];
    request.gasless_messages = Some(vec![message("90")]);
    let expected = block_on(
        Relay::new("active", Ok(()))
            .client()
            .prepare_transfer(request.clone()),
    )
    .expect("the cheaper alternative fits the balance");
    let result = block_on(relay.client().send_transfer_pair(request, relay.clone())).expect("send");

    assert_eq!(
        *relay.calls.lock().expect("calls"),
        ["account", "seqno", "submit"]
    );
    assert_eq!(relay.platform.secret_read_count(), 1);
    assert_eq!(result.phase, SendPhase::Submitted);
    assert_eq!(result.signed_boc, expected.external_boc);
    assert_eq!(result.operation_id, expected.operation_id);
    assert_eq!(expected.seqno, 42);
    assert_eq!(expected.valid_until, 1_800_000_300);
    assert_ne!(expected.external_boc, expected.internal_boc);
    assert_eq!(*relay.transfers.lock().expect("transfers"), [expected]);
}

#[test]
fn deployment_uses_zero_seqno_without_a_getter() {
    let relay = Relay::new("uninit", Ok(()));
    let result = block_on(
        relay
            .client()
            .send_transfer_pair(request("deploy"), relay.clone()),
    )
    .expect("deploy");
    assert_eq!(result.phase, SendPhase::Submitted);
    assert_eq!(*relay.calls.lock().expect("calls"), ["account", "submit"]);
    assert_eq!(relay.transfers.lock().expect("transfers")[0].seqno, 0);
}

#[test]
fn pair_handoff_holds_the_send_slot_until_the_service_answers() {
    struct PausedHost(Mutex<Option<oneshot::Receiver<()>>>);

    #[async_trait]
    impl WalletTransferPairHost for PausedHost {
        async fn submit_transfer_pair(
            &self,
            _: PreparedTransfer,
        ) -> Result<(), TransferSubmissionError> {
            let receiver = self.0.lock().expect("gate").take().expect("one handoff");
            receiver.await.expect("release handoff");
            Ok(())
        }
    }

    block_on(async {
        let relay = Relay::new("active", Ok(()));
        let client = relay.client();
        let (release, receiver) = oneshot::channel();
        let host = Arc::new(PausedHost(Mutex::new(Some(receiver))));
        let first = client.send_transfer_pair(request("first"), host);
        futures::pin_mut!(first);
        assert!(futures::poll!(&mut first).is_pending());
        assert_eq!(
            client.snapshot().expect("snapshot").send.phase,
            SendPhase::Submitting
        );
        assert_eq!(
            client.cancel_send().await,
            Err(WalletClientError::SendCancellationTooLate)
        );
        assert_eq!(
            client
                .send_transfer_pair(request("second"), relay.clone())
                .await,
            Err(WalletClientError::SendAlreadyInProgress)
        );
        release.send(()).expect("waiting callback");
        assert_eq!(first.await.expect("send").phase, SendPhase::Submitted);
        assert_eq!(relay.platform.secret_read_count(), 1);
    });
}

fn submitted_relay(sync_time: u64, indexed_on: Option<usize>) -> Arc<Relay> {
    let mut relay = Relay::new("active", Ok(()));
    let result = block_on(
        relay
            .client()
            .send_transfer_pair(request("payment"), relay.clone()),
    )
    .expect("send");
    assert_eq!(result.phase, SendPhase::Submitted);
    let provider = Arc::get_mut(&mut relay).expect("client dropped");
    provider.sync_time = sync_time;
    provider.indexed_on = indexed_on;
    provider.calls.get_mut().expect("calls").clear();
    relay
}

#[test]
fn account_refresh_confirms_with_one_lookup_and_one_balance_request() {
    let relay = submitted_relay(1_800_000_010, Some(1));
    let client = relay.client();
    let activity = client.snapshot().expect("snapshot").activity;
    let update = block_on(client.refresh_account()).expect("account refresh");
    assert_eq!(
        update.outcome,
        wallet_engine::WalletOperationOutcome::Completed
    );
    assert_eq!(update.snapshot.send.phase, SendPhase::Confirmed);
    assert_eq!(update.snapshot.activity, activity);
    assert_eq!(
        update.snapshot.account.expect("account").sync_utime,
        1_800_000_010
    );
    assert_eq!(*relay.calls.lock().expect("calls"), ["executed", "account"]);
    assert_eq!(relay.platform.secret_read_count(), 1);

    let restarted = relay.client();
    assert_eq!(
        block_on(restarted.resolve_pending())
            .expect("stored evidence")
            .phase,
        SendPhase::Confirmed
    );
    assert_eq!(*relay.calls.lock().expect("calls"), ["executed", "account"]);
}

#[test]
fn account_refresh_preserves_activity_loaded_by_a_full_refresh() {
    let relay = Relay::new("active", Ok(()));
    let client = relay.client();
    let full = block_on(client.refresh()).expect("full refresh");
    assert_eq!(
        full.snapshot.activity.resource.phase,
        wallet_engine::ResourcePhase::Ready
    );
    let account = block_on(client.refresh_account()).expect("account refresh");
    assert_eq!(account.snapshot.activity, full.snapshot.activity);
    assert_eq!(
        *relay.calls.lock().expect("calls"),
        ["account", "activity", "account"]
    );
}

#[test]
fn a_message_indexed_during_the_clock_read_wins_over_expiration() {
    for (indexed_on, expected) in [(Some(2), SendPhase::Confirmed), (None, SendPhase::Expired)] {
        let relay = submitted_relay(1_800_000_361, indexed_on);
        let snapshot = block_on(relay.client().resolve_pending()).expect("resolve");
        assert_eq!(snapshot.phase, expected);
        assert_eq!(
            *relay.calls.lock().expect("calls"),
            ["executed", "account", "pending", "wallet", "executed"]
        );
        assert_eq!(relay.platform.secret_read_count(), 1);
    }
}

#[test]
fn standalone_resolution_keeps_the_exact_expiration_boundary_pending() {
    let relay = submitted_relay(1_800_000_360, None);
    let snapshot = block_on(relay.client().resolve_pending()).expect("resolve");
    assert_eq!(
        snapshot.resolution.expect("resolution").pending_reason,
        Some(wallet_engine::PendingReason::AwaitingWindow)
    );
    assert_eq!(
        *relay.calls.lock().expect("calls"),
        ["executed", "account", "pending", "wallet"]
    );
}

#[test]
fn uncertain_handoff_blocks_another_signature_even_after_restart() {
    let relay = Relay::new(
        "active",
        Err(TransferSubmissionError::Unknown {
            diagnostic: "receipt timeout".into(),
        }),
    );
    let result = block_on(
        relay
            .client()
            .send_transfer_pair(request("first"), relay.clone()),
    )
    .expect("ambiguous send");
    assert_eq!(result.phase, SendPhase::SubmissionUnknown);
    let retry = block_on(
        relay
            .client()
            .send_transfer_pair(request("second"), relay.clone()),
    );
    assert_eq!(retry, Err(WalletClientError::PreviousSubmissionUnresolved));
    assert_eq!(relay.platform.secret_read_count(), 1);
    assert_eq!(
        *relay.calls.lock().expect("calls"),
        [
            "account", "seqno", "submit", "account", "executed", "pending", "wallet"
        ]
    );
}

#[test]
fn definite_refusal_releases_the_wallet_slot() {
    let relay = Relay::new(
        "active",
        Err(TransferSubmissionError::Rejected {
            diagnostic: "refused".into(),
        }),
    );
    let client = relay.client();
    for id in ["first", "second"] {
        let result = block_on(client.send_transfer_pair(request(id), relay.clone())).expect("send");
        assert_eq!(result.phase, SendPhase::Failed);
    }
    assert_eq!(relay.transfers.lock().expect("transfers").len(), 2);
}

#[test]
fn failed_journal_commit_never_hands_off_either_boc() {
    let relay = Relay::new("active", Ok(()));
    relay.platform.fail_journal_write(1);
    let result = block_on(
        relay
            .client()
            .send_transfer_pair(request("fail"), relay.clone()),
    );
    assert!(matches!(
        result,
        Err(WalletClientError::SubmissionUnknown { .. })
    ));
    assert_eq!(*relay.calls.lock().expect("calls"), ["account", "seqno"]);
}

#[test]
fn invalid_or_unaffordable_alternatives_do_not_authorize_signing() {
    let relay = Relay::new("active", Ok(()));
    let client = relay.client();
    let mut invalid = request("invalid");
    invalid.gasless_messages = Some(Vec::new());
    assert_eq!(
        block_on(client.send_transfer_pair(invalid, relay.clone())),
        Err(WalletClientError::InvalidSendRequest)
    );
    assert!(relay.calls.lock().expect("calls").is_empty());

    let mut costly = request("costly");
    costly.intent.messages = vec![message("110")];
    costly.gasless_messages = Some(vec![message("105")]);
    assert!(matches!(
        block_on(client.send_transfer_pair(costly, relay.clone())),
        Err(WalletClientError::InsufficientBalance { .. })
    ));
    assert_eq!(*relay.calls.lock().expect("calls"), ["account"]);
    assert_eq!(relay.platform.secret_read_count(), 0);
}
