//! Toncenter Emulate API request construction and response parsing.

use std::collections::HashMap;
use std::str::FromStr;

use num_bigint::BigUint;
use serde::Deserialize;
use ton::ton_core::types::TonAddress;

use crate::domain::bounded_diagnostic;
use crate::transport::build_toncenter_url;
use crate::types::Boc;
use crate::{
    Base64Hash, DomainError, EmulationTraceStatus, ErrorCategory, ErrorCode, HttpHeader,
    HttpMethod, HttpRequest, HttpRequestId, NonEmptyString, RetryAdvice, SendEmulation,
    SendEmulationAction, SendEmulationTransaction, TonAddressString, WalletClientConfig,
    WalletClientError,
};

#[derive(Debug)]
pub(super) struct EvaluatedEmulation {
    pub(super) summary: SendEmulation,
    pub(super) wallet_succeeded: bool,
    pub(super) compute_exit_code: Option<i32>,
    pub(super) action_result_code: Option<i32>,
}

pub(super) fn build_emulation_request(
    config: &WalletClientConfig,
    id: HttpRequestId,
    signed_boc: &Boc,
) -> Result<HttpRequest, WalletClientError> {
    let body = serde_json::to_vec(&serde_json::json!({
        "boc": signed_boc,
        "ignore_chksig": true,
        "include_code_data": false,
        "include_address_book": false,
        "include_metadata": false,
        "with_actions": true,
        "mc_block_seqno": null,
    }))
    .map_err(|_| WalletClientError::StateUnavailable)?;

    Ok(HttpRequest {
        id,
        method: HttpMethod::Post,
        url: build_toncenter_url(config, &["api", "emulate", "v1", "emulateTrace"], &[])?,
        headers: vec![
            HttpHeader {
                name: "Accept".to_owned(),
                value: "application/json".to_owned(),
            },
            HttpHeader {
                name: "Content-Type".to_owned(),
                value: "application/json".to_owned(),
            },
        ],
        body,
        timeout_ms: config.providers.request_timeout_ms,
    })
}

pub(super) fn parse_emulation(
    body: &[u8],
    expected_source: &TonAddressString,
) -> Result<EvaluatedEmulation, DomainError> {
    let response: EmulateTraceResponse =
        serde_json::from_slice(body).map_err(|error| invalid_response(error.to_string()))?;

    let wallet = response
        .transactions
        .get(&response.trace.tx_hash)
        .ok_or_else(|| invalid_response("emulation trace root transaction is missing"))?;

    let wallet_address = TonAddress::from_str(&wallet.account)
        .map_err(|error| invalid_response(format!("invalid emulated wallet address: {error}")))?;

    if &wallet_address != expected_source.as_address() {
        return Err(invalid_response(
            "emulation trace root belongs to another account",
        ));
    }

    let wallet_fees = parse_nanograms(&wallet.total_fees, "wallet transaction fees")?;
    let trace_fees =
        response
            .transactions
            .values()
            .try_fold(BigUint::default(), |total, transaction| {
                parse_nanograms(&transaction.total_fees, "trace transaction fees").map(|fees| {
                    #[allow(
                        clippy::arithmetic_side_effects,
                        reason = "BigUint addition cannot overflow"
                    )]
                    let total = total + fees;
                    total
                })
            })?;

    #[allow(
        clippy::as_conversions,
        reason = "usize fits into u64 on every supported Rust target"
    )]
    let transaction_count = response.transactions.len() as u64;

    let actions = response
        .actions
        .into_iter()
        .map(parse_action)
        .collect::<Result<Vec<_>, _>>()?;

    let wallet_succeeded = transaction_succeeded(wallet, true);
    let mut failed = !wallet_succeeded || actions.iter().any(|action| !action.succeeded);
    let mut has_no_gas = false;
    let mut transactions = response
        .transactions
        .iter()
        .map(|(hash, transaction)| {
            let account =
                TonAddressString::try_from(transaction.account.clone()).map_err(|error| {
                    invalid_response(format!("invalid emulated transaction account: {error}"))
                })?;
            let is_root = hash == &response.trace.tx_hash;
            let succeeded = if is_root {
                wallet_succeeded
            } else {
                transaction_succeeded(transaction, false)
            };
            if !is_root && !succeeded {
                if skipped_for_no_gas(&transaction.description) {
                    has_no_gas = true;
                } else {
                    failed = true;
                }
            }
            Ok(SendEmulationTransaction {
                account,
                succeeded,
                is_root,
            })
        })
        .collect::<Result<Vec<_>, DomainError>>()?;
    transactions.sort_by(|left, right| {
        right
            .is_root
            .cmp(&left.is_root)
            .then_with(|| left.account.as_str().cmp(right.account.as_str()))
    });

    let trace_status = if failed {
        EmulationTraceStatus::Failed
    } else if response.is_incomplete {
        EmulationTraceStatus::Incomplete
    } else if has_no_gas {
        EmulationTraceStatus::OkNoGas
    } else {
        EmulationTraceStatus::Ok
    };

    Ok(EvaluatedEmulation {
        summary: SendEmulation {
            mc_block_seqno: response.mc_block_seqno,
            wallet_fees_nanograms: wallet_fees.into(),
            trace_fees_nanograms: trace_fees.into(),
            transaction_count,
            actions,
            transactions,
            trace_succeeded: !failed && !has_no_gas,
            is_incomplete: response.is_incomplete,
            trace_status,
        },
        wallet_succeeded,
        compute_exit_code: wallet
            .description
            .compute_ph
            .as_ref()
            .and_then(|phase| phase.exit_code),
        action_result_code: wallet
            .description
            .action
            .as_ref()
            .and_then(|phase| phase.result_code),
    })
}

pub(super) fn is_message_not_accepted(error: &DomainError) -> bool {
    let diagnostic = error.developer_message.to_ascii_lowercase();
    diagnostic.contains("external message") && diagnostic.contains("not accepted")
}

fn parse_action(action: RawEmulationAction) -> Result<SendEmulationAction, DomainError> {
    let accounts = action
        .accounts
        .into_iter()
        .map(|account| {
            TonAddressString::try_from(account).map_err(|error| {
                invalid_response(format!("invalid emulation action account: {error}"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let transaction_hashes = action
        .transactions
        .into_iter()
        .map(|hash| {
            Base64Hash::try_from(hash).map_err(|error| {
                invalid_response(format!(
                    "invalid emulation action transaction hash: {error}"
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let details_json = serde_json::to_string(&action.details)
        .map_err(|error| invalid_response(format!("invalid emulation action details: {error}")))?;

    Ok(SendEmulationAction {
        action_id: Base64Hash::try_from(action.action_id)
            .map_err(|error| invalid_response(format!("invalid emulation action id: {error}")))?,
        kind: NonEmptyString::try_from(action.kind)
            .map_err(|_| invalid_response("emulation action type is empty"))?,
        succeeded: action.success,
        accounts,
        transaction_hashes,
        details_json,
    })
}

fn skipped_for_no_gas(description: &EmulatedTransactionDescription) -> bool {
    description.aborted.is_some()
        && description.action.is_none()
        && description.compute_ph.as_ref().is_some_and(|phase| {
            phase.skipped == Some(true)
                && phase.reason.as_deref() == Some("no_gas")
                && phase.success != Some(true)
                && phase.exit_code.is_none()
        })
}

fn transaction_succeeded(transaction: &EmulatedTransaction, require_phases: bool) -> bool {
    if transaction.description.aborted != Some(false) {
        return false;
    }

    let compute = transaction.description.compute_ph.as_ref();
    let action = transaction.description.action.as_ref();
    let compute_succeeded = compute.map(|phase| {
        phase.skipped != Some(true)
            && phase.success == Some(true)
            && matches!(phase.exit_code, Some(0 | 1))
    });
    let action_succeeded =
        action.map(|phase| phase.success == Some(true) && phase.result_code == Some(0));

    if require_phases {
        compute_succeeded == Some(true) && action_succeeded == Some(true)
    } else {
        compute_succeeded != Some(false) && action_succeeded != Some(false)
    }
}

fn parse_nanograms(value: &str, field: &str) -> Result<BigUint, DomainError> {
    BigUint::from_str(value).map_err(|error| invalid_response(format!("invalid {field}: {error}")))
}

fn invalid_response(message: impl Into<String>) -> DomainError {
    DomainError {
        code: ErrorCode::InvalidProviderResponse,
        category: ErrorCategory::ProviderProtocol,
        retry: RetryAdvice::None,
        developer_message: bounded_diagnostic(message.into()),
        provider_status: None,
        retry_after_ms: None,
        host_kind: None,
    }
}

#[derive(Deserialize)]
struct EmulateTraceResponse {
    mc_block_seqno: u32,
    trace: EmulatedTraceNode,
    transactions: HashMap<String, EmulatedTransaction>,
    #[serde(default)]
    actions: Vec<RawEmulationAction>,
    #[serde(default)]
    is_incomplete: bool,
}

#[derive(Deserialize)]
struct RawEmulationAction {
    action_id: String,
    #[serde(rename = "type")]
    kind: String,
    success: bool,
    #[serde(default)]
    accounts: Vec<String>,
    #[serde(default)]
    transactions: Vec<String>,
    #[serde(default)]
    details: serde_json::Value,
}

#[derive(Deserialize)]
struct EmulatedTraceNode {
    tx_hash: String,
}

#[derive(Deserialize)]
struct EmulatedTransaction {
    account: String,
    total_fees: String,
    description: EmulatedTransactionDescription,
}

#[derive(Deserialize)]
struct EmulatedTransactionDescription {
    aborted: Option<bool>,
    compute_ph: Option<EmulatedComputePhase>,
    action: Option<EmulatedActionPhase>,
}

#[derive(Deserialize)]
struct EmulatedComputePhase {
    skipped: Option<bool>,
    reason: Option<String>,
    success: Option<bool>,
    exit_code: Option<i32>,
}

#[derive(Deserialize)]
struct EmulatedActionPhase {
    success: Option<bool>,
    result_code: Option<i32>,
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::*;
    use crate::types::Boc;
    use crate::{Network, ProviderConfig, UnsignedDecimalString};
    use ton::ton_core::cell::TonCell;

    const ADDRESS: &str = "0:1111111111111111111111111111111111111111111111111111111111111111";

    #[test]
    fn builds_the_emulate_trace_request_from_the_provider_base() {
        let config = config("https://provider.example/custom/");
        let boc = Boc::try_from(TonCell::EMPTY_BOC.to_vec()).expect("valid BOC fixture");
        let request = build_emulation_request(&config, HttpRequestId { value: 9 }, &boc)
            .expect("emulation request must build");
        let body: serde_json::Value =
            serde_json::from_slice(&request.body).expect("request body must be JSON");

        assert_eq!(request.method, HttpMethod::Post);
        assert_eq!(
            request.url,
            "https://provider.example/custom/api/emulate/v1/emulateTrace"
        );
        assert_eq!(body["boc"], boc.to_base64());
        assert_eq!(body["ignore_chksig"], true);
        assert_eq!(body["with_actions"], true);
    }

    #[test]
    fn parses_fees_and_detects_a_failed_child_transaction() {
        let source = TonAddressString::try_from(ADDRESS).expect("test address must parse");
        let child = "0:2222222222222222222222222222222222222222222222222222222222222222";
        let parsed = parse_emulation(
            serde_json::to_vec(&serde_json::json!({
                "mc_block_seqno": 17,
                "trace": { "tx_hash": "root", "children": [] },
                "transactions": {
                    "root": transaction(ADDRESS, "11", false, true, true, 0, 0),
                    "child": transaction(child, "7", true, false, false, 32, 37),
                },
                "rand_seed": "seed",
                "is_incomplete": true,
            }))
            .expect("fixture must serialize")
            .as_slice(),
            &source,
        )
        .expect("fixture must parse");

        assert!(parsed.wallet_succeeded);
        assert_eq!(parsed.summary.mc_block_seqno, 17);
        assert_eq!(
            parsed.summary.wallet_fees_nanograms,
            UnsignedDecimalString::from(11_u64)
        );
        assert_eq!(
            parsed.summary.trace_fees_nanograms,
            UnsignedDecimalString::from(18_u64)
        );
        assert_eq!(parsed.summary.transaction_count, 2);
        assert_eq!(parsed.summary.transactions.len(), 2);
        assert!(parsed.summary.transactions[0].is_root);
        assert!(parsed.summary.transactions[0].succeeded);
        assert_eq!(parsed.summary.transactions[0].account, source);
        assert!(!parsed.summary.transactions[1].is_root);
        assert!(!parsed.summary.transactions[1].succeeded);
        assert_eq!(parsed.summary.transactions[1].account.as_str(), child);
        assert!(!parsed.summary.trace_succeeded);
        assert!(parsed.summary.is_incomplete);
        assert_eq!(parsed.summary.trace_status, EmulationTraceStatus::Failed);
    }

    fn parse_trace(trace: &serde_json::Value) -> EvaluatedEmulation {
        let source = TonAddressString::try_from(ADDRESS).expect("wallet address");
        parse_emulation(&serde_json::to_vec(trace).expect("trace JSON"), &source)
            .expect("valid emulation")
    }

    fn trace_with_excess() -> serde_json::Value {
        serde_json::json!({
            "mc_block_seqno": 17,
            "trace": {"tx_hash": "root"},
            "transactions": {
                "root": transaction(ADDRESS, "11", false, true, true, 0, 0),
                "excess": {
                    "account": ADDRESS,
                    "total_fees": "2",
                    "description": {
                        "aborted": true,
                        "compute_ph": {"skipped": true, "reason": "no_gas"}
                    }
                }
            }
        })
    }

    #[test]
    fn only_no_gas_children_keep_the_fee_quote_and_strict_failure_flags() {
        let mut trace = trace_with_excess();
        trace["transactions"]["notification"] = trace["transactions"]["excess"].clone();
        let result = parse_trace(&trace);
        assert!(result.wallet_succeeded);
        let summary = result.summary;
        assert_eq!(summary.trace_status, EmulationTraceStatus::OkNoGas);
        assert!(!summary.trace_succeeded);
        assert!(!summary.is_incomplete);
        assert_eq!(summary.wallet_fees_nanograms, 11_u64.into());
        assert_eq!(summary.trace_fees_nanograms, 15_u64.into());
        assert_eq!(summary.transactions.len(), 3);
        assert!(
            summary
                .transactions
                .iter()
                .all(|tx| tx.succeeded == tx.is_root)
        );
        let json = serde_json::to_value(&summary).expect("serialize preview");
        assert_eq!(json["traceStatus"], "okNoGas");
        assert_eq!(json["traceSucceeded"], false);
    }

    #[test]
    fn no_gas_never_overrides_a_wallet_transaction_or_action_failure() {
        let mut trace = trace_with_excess();
        trace["transactions"]["root"] = trace["transactions"]["excess"].clone();
        let rejected = parse_trace(&trace);
        assert!(!rejected.wallet_succeeded);
        assert_eq!(rejected.summary.trace_status, EmulationTraceStatus::Failed);

        let mut mixed = trace_with_excess();
        mixed["transactions"]["contract"] = transaction(ADDRESS, "7", true, false, false, 13, 0);
        assert_eq!(
            parse_trace(&mixed).summary.trace_status,
            EmulationTraceStatus::Failed
        );

        let mut actions = trace_with_excess();
        actions["actions"] = serde_json::json!([{
            "action_id": base64::engine::general_purpose::STANDARD.encode([3_u8; 32]),
            "type": "nft_transfer",
            "success": false
        }]);
        assert_eq!(
            parse_trace(&actions).summary.trace_status,
            EmulationTraceStatus::Failed
        );
    }

    #[test]
    fn no_gas_requires_an_explicit_skip_without_conflicting_phase_results() {
        use serde_json::json;
        for compute in [
            json!({"skipped": true, "reason": "no_state"}),
            json!({"skipped": true}),
            json!({"reason": "no_gas"}),
            json!({"skipped": false, "reason": "no_gas"}),
            json!({"skipped": true, "reason": "no_gas", "exit_code": 13}),
            json!({"skipped": true, "reason": "no_gas", "success": true}),
        ] {
            let mut trace = trace_with_excess();
            trace["transactions"]["excess"]["description"]["compute_ph"] = compute;
            assert_eq!(
                parse_trace(&trace).summary.trace_status,
                EmulationTraceStatus::Failed
            );
        }
        let mut trace = trace_with_excess();
        trace["transactions"]["excess"]["description"]["action"] =
            json!({"success": false, "result_code": 37});
        assert_eq!(
            parse_trace(&trace).summary.trace_status,
            EmulationTraceStatus::Failed
        );
    }

    #[test]
    fn incomplete_traces_do_not_report_either_ok_status() {
        let mut trace = trace_with_excess();
        trace["is_incomplete"] = true.into();
        let summary = parse_trace(&trace).summary;
        assert_eq!(summary.trace_status, EmulationTraceStatus::Incomplete);
        assert!(!summary.trace_succeeded);
        trace["transactions"]["excess"] = transaction(ADDRESS, "2", false, true, true, 0, 0);
        let summary = parse_trace(&trace).summary;
        assert_eq!(summary.trace_status, EmulationTraceStatus::Incomplete);
        assert!(summary.trace_succeeded);
    }

    #[test]
    fn returns_validated_high_level_actions() {
        let source = TonAddressString::try_from(ADDRESS).expect("test address must parse");
        let action_id = base64::engine::general_purpose::STANDARD.encode([3_u8; 32]);
        let transaction_hash = base64::engine::general_purpose::STANDARD.encode([4_u8; 32]);
        let parsed = parse_emulation(
            serde_json::to_vec(&serde_json::json!({
                "mc_block_seqno": 17,
                "trace": { "tx_hash": "root" },
                "transactions": {
                    "root": transaction(ADDRESS, "11", false, true, true, 0, 0),
                },
                "actions": [{
                    "action_id": action_id,
                    "type": "ton_transfer",
                    "success": true,
                    "accounts": [ADDRESS],
                    "transactions": [transaction_hash],
                    "details": { "value": "7", "destination": ADDRESS }
                }],
                "is_incomplete": false,
            }))
            .expect("fixture must serialize")
            .as_slice(),
            &source,
        )
        .expect("fixture must parse");

        assert_eq!(parsed.summary.actions.len(), 1);
        assert_eq!(parsed.summary.trace_status, EmulationTraceStatus::Ok);
        let action = &parsed.summary.actions[0];
        assert_eq!(action.kind.as_str(), "ton_transfer");
        assert!(action.succeeded);
        assert_eq!(action.accounts[0].as_str(), ADDRESS);
        assert_eq!(action.action_id.as_str(), action_id);
        assert_eq!(action.transaction_hashes[0].as_str(), transaction_hash);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&action.details_json)
                .expect("details must remain valid JSON"),
            serde_json::json!({ "value": "7", "destination": ADDRESS })
        );
    }

    #[test]
    fn nonzero_compute_and_action_codes_reject_even_inconsistent_success_flags() {
        let source = TonAddressString::try_from(ADDRESS).expect("test address must parse");

        for (compute_exit_code, action_result_code) in [(33, 0), (0, 34)] {
            let parsed = parse_emulation(
                serde_json::to_vec(&serde_json::json!({
                    "mc_block_seqno": 17,
                    "trace": { "tx_hash": "root" },
                    "transactions": {
                        "root": transaction(
                            ADDRESS,
                            "11",
                            false,
                            true,
                            true,
                            compute_exit_code,
                            action_result_code,
                        ),
                    },
                    "is_incomplete": false,
                }))
                .expect("fixture must serialize")
                .as_slice(),
                &source,
            )
            .expect("fixture must parse");

            assert!(!parsed.wallet_succeeded);
        }
    }

    #[test]
    fn tvm_alternative_success_exit_code_is_accepted() {
        let source = TonAddressString::try_from(ADDRESS).expect("test address must parse");
        let parsed = parse_emulation(
            serde_json::to_vec(&serde_json::json!({
                "mc_block_seqno": 17,
                "trace": { "tx_hash": "root" },
                "transactions": {
                    "root": transaction(ADDRESS, "11", false, true, true, 1, 0),
                },
                "is_incomplete": false,
            }))
            .expect("fixture must serialize")
            .as_slice(),
            &source,
        )
        .expect("fixture must parse");

        assert!(parsed.wallet_succeeded);
    }

    #[test]
    fn recognizes_the_provider_message_not_accepted_diagnostic() {
        let error = diagnostic("TVM execution error: External message was not accepted");

        assert!(is_message_not_accepted(&error));
        assert!(!is_message_not_accepted(&diagnostic(
            "external message failed for another reason"
        )));
        assert!(!is_message_not_accepted(&diagnostic(
            "internal message was not accepted"
        )));
    }

    #[test]
    fn optional_transaction_phases_reject_each_explicit_failure_independently() {
        let successful = emulated_transaction(Some((true, 0)), Some((true, 0)));
        assert!(transaction_succeeded(&successful, false));
        assert!(transaction_succeeded(&successful, true));

        let compute_failed = emulated_transaction(Some((false, 0)), Some((true, 0)));
        assert!(!transaction_succeeded(&compute_failed, false));

        let action_failed = emulated_transaction(Some((true, 0)), Some((false, 0)));
        assert!(!transaction_succeeded(&action_failed, false));
    }

    fn diagnostic(message: &str) -> DomainError {
        DomainError {
            code: ErrorCode::HttpRejected,
            category: ErrorCategory::ProviderProtocol,
            retry: RetryAdvice::None,
            developer_message: message.to_owned(),
            provider_status: Some(422),
            retry_after_ms: None,
            host_kind: None,
        }
    }

    fn emulated_transaction(
        compute: Option<(bool, i32)>,
        action: Option<(bool, i32)>,
    ) -> EmulatedTransaction {
        EmulatedTransaction {
            account: ADDRESS.to_owned(),
            total_fees: "0".to_owned(),
            description: EmulatedTransactionDescription {
                aborted: Some(false),
                compute_ph: compute.map(|(success, exit_code)| EmulatedComputePhase {
                    skipped: Some(false),
                    reason: None,
                    success: Some(success),
                    exit_code: Some(exit_code),
                }),
                action: action.map(|(success, result_code)| EmulatedActionPhase {
                    success: Some(success),
                    result_code: Some(result_code),
                }),
            },
        }
    }

    #[test]
    fn rejects_a_trace_root_for_another_wallet() {
        let source = TonAddressString::try_from(ADDRESS).expect("test address must parse");
        let other = "0:2222222222222222222222222222222222222222222222222222222222222222";
        let body = serde_json::to_vec(&serde_json::json!({
            "mc_block_seqno": 17,
            "trace": { "tx_hash": "root" },
            "transactions": {
                "root": transaction(other, "1", false, true, true, 0, 0),
            },
            "is_incomplete": false,
        }))
        .expect("fixture must serialize");

        let error = parse_emulation(&body, &source).expect_err("wrong source must fail");
        assert_eq!(error.code, ErrorCode::InvalidProviderResponse);
        assert_eq!(
            error.developer_message,
            "emulation trace root belongs to another account"
        );
    }

    fn transaction(
        account: &str,
        total_fees: &str,
        aborted: bool,
        compute_success: bool,
        action_success: bool,
        exit_code: i32,
        result_code: i32,
    ) -> serde_json::Value {
        serde_json::json!({
            "account": account,
            "total_fees": total_fees,
            "description": {
                "type": "ord",
                "aborted": aborted,
                "compute_ph": { "success": compute_success, "exit_code": exit_code },
                "action": { "success": action_success, "result_code": result_code },
            }
        })
    }

    fn config(base: &str) -> WalletClientConfig {
        WalletClientConfig {
            record_id: NonEmptyString::try_from("record").expect("valid record identifier"),
            address: TonAddressString::try_from(ADDRESS).expect("valid TON address"),
            public_key: vec![0; 32],
            local_secret_ref: None,
            network: Network::Testnet,
            send_validity_seconds: 300,
            resolution_margin_seconds: 60,
            providers: ProviderConfig {
                toncenter_base_url: base.to_owned(),
                dns_root_address: None,
                request_timeout_ms: 15_000,
            },
        }
    }
}
