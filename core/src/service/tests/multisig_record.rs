//! What every scheme's tests share: a token added to the wallet's list, and
//! a recorded submission, which is in the history before it is sent, holds
//! its session until what became of it is known, and settles there.

use super::*;
use crate::store::persistence_models::{TransactionFailure, TransactionRecord};
use crate::store::wallet_domain::TransactionStatus;

/// Take `contract` off the wallet's token list, where it is there.
pub(super) async fn untrack(service: &WalletService, chain: Chain, contract: &str) {
    let _ = service
        .apply_state_command(crate::store::state::StateCommand::RemoveCustomToken {
            chain_id: chain,
            contract: contract.into(),
        })
        .await;
}

/// Put `contract` on the wallet's token list as `TEST`, `decimals` places to
/// its unit, in place of what the list has for it.
pub(super) async fn track(service: &WalletService, chain: Chain, contract: &str, decimals: u32) {
    use crate::store::state::{StateCommand, StateEvent};
    untrack(service, chain, contract).await;
    let added = service
        .apply_state_command(StateCommand::AddCustomToken {
            standard: chain.token_standard_for_identifier(contract),
            chain_id: chain,
            symbol: "TEST".into(),
            name: "Test".into(),
            contract: contract.into(),
            coingecko_id: String::new(),
            coinpaprika_id: String::new(),
            decimals: Some(decimals),
        })
        .await
        .unwrap();
    assert!(
        added
            .events
            .iter()
            .any(|event| matches!(event, StateEvent::TokenPreferencesChanged { .. })),
        "{:?}",
        added.events
    );
}

/// Poll `chain`'s records now, whatever their schedule: the status changes
/// made.
pub(super) async fn poll(service: &WalletService, chain: Chain) -> Vec<TransactionStatus> {
    for tracker in service.status_trackers.write().await.values_mut() {
        tracker.next_check_at_unix = 0.0;
    }
    service
        .poll_pending_transactions(chain)
        .await
        .unwrap()
        .into_iter()
        .map(|change| change.new_status)
        .collect()
}

/// The history record of `session`'s submission.
pub(super) async fn record(
    service: &WalletService,
    session: &MultisigSession,
) -> TransactionRecord {
    service.history_record(&session.id).await.unwrap().unwrap()
}

/// Submit `session` where no server takes it: it is recorded under its id as
/// one that may be out, and until that is known the session takes no
/// signature and is not discarded.
pub(super) async fn submit_unanswered(service: &WalletService, session: &MultisigSession) {
    service
        .submit_multisig(session.id.clone())
        .await
        .unwrap_err();
    let record = record(service, session).await;
    assert_eq!(
        record.transaction_hash.as_ref(),
        Some(&session.transaction_id)
    );
    assert_eq!(
        (record.status, record.failure_reason),
        (
            TransactionStatus::Pending,
            Some(TransactionFailure::SubmissionOutcomeUnknown)
        )
    );
    let shown = service.multisig_session(session.id.clone()).await.unwrap();
    assert_eq!(shown.notice, Some(unresolved()));
    assert!(!shown.takes_signatures && shown.submitted_txid.is_none());
    refused_discard(service, session).await;
}

/// `session` is kept while its record is pending.
pub(super) async fn refused_discard(service: &WalletService, session: &MultisigSession) {
    let refusal = service
        .discard_multisig(session.id.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("cannot be discarded"), "{refusal}");
}

/// Store `stored`, its transaction made another, and its record as following
/// that one, `hash`.
pub(super) async fn refile(service: &WalletService, stored: &StoredSession, hash: String) {
    let mut record = service.history_record(&stored.id).await.unwrap().unwrap();
    record.transaction_hash = Some(hash);
    service.save_send_record(record).await.unwrap();
    service.multisig_save(stored).await.unwrap();
}

/// The network has now proved that `session`'s transaction never landed: its
/// record closes for its expiry, and the session is free to go.
pub(super) async fn closes_as_expired(service: &WalletService, session: &MultisigSession) {
    assert_eq!(
        poll(service, session.chain).await,
        [TransactionStatus::Failed]
    );
    assert_eq!(
        record(service, session).await.failure_reason,
        Some(TransactionFailure::Expired)
    );
    let shown = service.multisig_session(session.id.clone()).await.unwrap();
    assert_eq!(shown.notice, Some(failed()));
    service.discard_multisig(session.id.clone()).await.unwrap();
}
