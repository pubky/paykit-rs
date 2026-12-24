//! A payer's rejection of a request through the bindings (Paykit spec 8.1).

use super::{
    payee::refused,
    periods::{self, Wallets},
    wallet::run,
    TestResult,
};
use crate::{
    NativeWallet, OneTimeRequestStatus, PayeeRequest, PayeeStatus, RecurringRequestStatus,
    RequestId,
};
use pubky_dispatch_core::json::check_uuid_v4;
use pubky_dispatch_harness::{Backend, World};

/// The payee's view, through the bindings, of its request `id`.
async fn sale(
    wallets: &Wallets,
    id: &RequestId,
) -> Result<PayeeRequest, Box<dyn std::error::Error>> {
    wallets.read(&wallets.seller).await?;
    wallets
        .seller
        .payee_activity()
        .await?
        .entries
        .into_iter()
        .find(|row| row.request_hash.as_deref() == Some(id.request_hash.as_slice()))
        .ok_or_else(|| "missing payee activity".into())
}

/// How the payer's wallet shows the one-time request `id`.
async fn shown(
    payer: &NativeWallet,
    id: &RequestId,
) -> Result<OneTimeRequestStatus, Box<dyn std::error::Error>> {
    Ok(payer
        .requests()
        .await?
        .entries
        .into_iter()
        .find(|view| view.id.request_hash == id.request_hash)
        .ok_or("missing payer request")?
        .status)
}

async fn rejects_requests(world: &World) -> TestResult {
    let wallets = Box::pin(Wallets::open(world, false)).await?;
    let dismissed = wallets.send_request("btc", false).await?;
    let cancelled = wallets.send_request("btc", false).await?;
    let subscription = wallets.send_request("btc", true).await?;
    // Taken before the answers: what the restored wallet shows, it reads from the records.
    let backup = wallets.payer.backup().await?;

    let msg_id = wallets
        .payer
        .reject_request(dismissed.clone(), Some("not ordered".into()))
        .await?;
    check_uuid_v4(&msg_id)?;
    wallets
        .payer
        .reject_request(subscription.clone(), None)
        .await?;
    refused(
        wallets.payer.reject_request(dismissed.clone(), None).await,
        "permanent",
        "rejected",
    )?;
    // A cancellation of a request not yet answered isn't a rejection.
    wallets
        .payer
        .cancel_request(cancelled.clone(), None)
        .await?;

    assert!(matches!(
        shown(&wallets.payer, &dismissed).await?,
        OneTimeRequestStatus::Rejected
    ));
    assert!(matches!(
        shown(&wallets.payer, &cancelled).await?,
        OneTimeRequestStatus::Cancelled
    ));
    let subscriptions = wallets.payer.recurring_requests().await?.entries;
    assert!(matches!(
        subscriptions.as_slice(),
        [only] if matches!(only.status, RecurringRequestStatus::Rejected)
    ));

    let row = sale(&wallets, &dismissed).await?;
    assert_eq!(row.status, PayeeStatus::Rejected);
    assert_eq!(row.stop_reason.as_deref(), Some("not ordered"));
    assert_eq!(
        sale(&wallets, &subscription).await?.status,
        PayeeStatus::Rejected
    );

    wallets.payer.shutdown().await?;
    let restored = wallets.host.restore(wallets.app_id.clone(), backup).await?;
    periods::receive(&restored).await?;
    assert!(matches!(
        shown(&restored, &dismissed).await?,
        OneTimeRequestStatus::Rejected
    ));
    let subscriptions = restored.recurring_requests().await?.entries;
    assert!(matches!(
        subscriptions.as_slice(),
        [only] if matches!(only.status, RecurringRequestStatus::Rejected)
    ));
    restored.shutdown().await?;
    wallets.seller.shutdown().await?;
    Ok(())
}

#[test]
fn test_requests_reject_reads_rejected_on_both_sides_and_after_restore_on_scripted() {
    run(Backend::Scripted, rejects_requests);
}

#[test]
fn test_requests_reject_reads_rejected_on_both_sides_and_after_restore_on_service() {
    run(Backend::Service, rejects_requests);
}
