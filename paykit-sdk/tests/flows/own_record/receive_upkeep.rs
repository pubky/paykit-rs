//! The app record's upkeep at a receive is held to its own outcome (Paykit spec 4): none of
//! the receive's other steps depends on the record, so a failure every later step would take
//! as one to try again later leaves the record owed, the receive's other work done and the
//! host told in the summary; any other failure still ends the receive at once.

use paykit_sdk::{AppScopes, Paykit, RequestRef, RequestStatus};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::http::ErrorCode;

use super::{change_record, oversized_capabilities, RecordChange};
use crate::common::{draft, endpoint, refuse_writes, request_from, World};
use crate::stored::kept;

/// How the upkeep of the record fails at the receive under test.
#[derive(Clone, Copy)]
enum UpkeepFailure {
    /// The payment method pays a list the record can't carry: the Dispatch client refuses the
    /// update before anything is signed (Dispatch wire 6.1).
    Uncarriable,
    /// The own Dispatch answers the record's delivery that it is unavailable now.
    DispatchUnavailable,
    /// The own Dispatch can't be reached for the record's delivery.
    Unreachable,
    /// The Dispatch answers the record's delivery with `code`, which a later write would take
    /// as a refusal, or as a wallet-wide stop, rather than one to try again later.
    Refused(ErrorCode),
}

/// Alice's wallet with bob's request stored unrecorded, its record's write refused, and
/// bob's cancellation of it sent and not yet read. The upkeep of the wallet's record is due
/// at the next receive, and fails as `failure` says. Returns the wallet and the request.
async fn upkeep_due_over_pending_work(w: &World, failure: UpkeepFailure) -> (Paykit, RequestRef) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    // The receive step's write is refused for good, and so is the app's first write of it.
    refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Unrecorded
    );
    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    // The payment method pays another list now: the record's upkeep writes at the next
    // receive, its first write after the read, before the request's own.
    let fault = |code| Fault::Error {
        path: "/ops".into(),
        code,
        current: serde_json::Value::Null,
    };
    match failure {
        UpkeepFailure::Uncarriable => w.rail.set_endpoint_identifiers(oversized_capabilities()),
        UpkeepFailure::DispatchUnavailable => {
            w.rail
                .set_endpoint_identifiers(vec![endpoint("btc-onchain-address")]);
            w.alice.dispatch().fail_next(fault(ErrorCode::Unavailable));
        }
        UpkeepFailure::Unreachable => {
            w.rail
                .set_endpoint_identifiers(vec![endpoint("btc-onchain-address")]);
            w.alice.dispatch().fail_next(Fault::Unreachable {
                path: "/ops".into(),
                after: 0,
            });
        }
        UpkeepFailure::Refused(code) => {
            w.rail
                .set_endpoint_identifiers(vec![endpoint("btc-onchain-address")]);
            w.alice.dispatch().fail_next(fault(code));
        }
    }
    (wallet, request)
}

/// The upkeep fails as a later step would try again later: the stored request is written and bob's
/// cancellation placed over it in the same receive, and the summary tells the host the
/// record is owed. A later receive brings the record up to date.
async fn work_done_past_failed_upkeep(failure: UpkeepFailure) {
    let w = World::new();
    let (mut wallet, request) = upkeep_due_over_pending_work(&w, failure).await;
    let signed = wallet.app().record().clone();
    let app_id = wallet.app_id();
    let at_dispatch = || w.alice.dispatch().app(&app_id).record.unwrap();
    let delivered = at_dispatch();
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.app_record_owed.is_some(), "{summary:?}");
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Cancelled
    );
    assert!(wallet.app_mut().parked_entries().await.unwrap().is_empty());
    // Placed in the request record, not only kept: the kept copy is gone.
    assert!(kept(&wallet, "kc/").await.is_empty());
    // Nothing new reached the dispatch.
    assert_eq!(at_dispatch(), delivered);
    if let UpkeepFailure::Uncarriable = failure {
        // Refused before anything is signed: the record is the one signed before.
        assert_eq!(wallet.app().record(), &signed);
        w.rail
            .set_endpoint_identifiers(vec![endpoint("btc-onchain-address")]);
    }
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(summary.app_record_owed, None, "{summary:?}");
    // The record brought up to date is the one the Dispatch holds now.
    assert_ne!(at_dispatch(), delivered);
    assert_eq!(&at_dispatch(), wallet.app().record());
}

#[tokio::test]
async fn test_own_record_uncarriable_capabilities_leave_the_receive_work_done() {
    work_done_past_failed_upkeep(UpkeepFailure::Uncarriable).await;
}

#[tokio::test]
async fn test_own_record_unavailable_dispatch_leaves_the_receive_work_done() {
    work_done_past_failed_upkeep(UpkeepFailure::DispatchUnavailable).await;
}

#[tokio::test]
async fn test_own_record_unreachable_delivery_leaves_the_receive_work_done() {
    work_done_past_failed_upkeep(UpkeepFailure::Unreachable).await;
}

/// The upkeep's delivery is answered with `code`: the receive ends with that answer, as
/// before, and nothing after the upkeep ran.
async fn receive_ended_by_the_upkeep(code: ErrorCode) {
    let w = World::new();
    let (mut wallet, request) =
        upkeep_due_over_pending_work(&w, UpkeepFailure::Refused(code)).await;
    let error = wallet.receive(None).await.unwrap_err();
    assert_eq!(error.code(), Some(code), "{error:?}");
    // The request is still unrecorded and bob's cancellation only kept.
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Unrecorded
    );
    assert!(!kept(&wallet, "kc/").await.is_empty());
}

#[tokio::test]
async fn test_own_record_upkeep_stop_ends_the_receive() {
    // A wallet-wide stop (Dispatch spec 3.6).
    receive_ended_by_the_upkeep(ErrorCode::CertExpired).await;
}

#[tokio::test]
async fn test_own_record_upkeep_refused_by_the_dispatch_ends_the_receive() {
    // A refusal the stored entries' writes would count toward their window, not try again.
    receive_ended_by_the_upkeep(ErrorCode::PermissionMissing).await;
}

#[tokio::test]
async fn test_own_record_homeserver_write_owed_told_at_the_receive() {
    // The Dispatch takes the record listing what the payment method pays now, and its
    // Homeserver write fails: the receive tells the host the record is owed, and the next one,
    // which writes it, clears that.
    let w = World::new();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new()
                .request()
                .pay()
                .build()
                .unwrap(),
            super::publishing(),
            crate::common::store(),
        )
        .await;
    w.rail
        .set_endpoint_identifiers(vec![endpoint("btc-onchain-address")]);
    w.homeserver.fail_writes(1, false);
    let summary = shop.receive(None).await.unwrap();
    let owed = summary.app_record_owed.unwrap();
    assert!(owed.contains("Homeserver"), "{owed}");
    let summary = shop.receive(None).await.unwrap();
    assert_eq!(summary.app_record_owed, None, "{summary:?}");
}

#[tokio::test]
async fn test_own_record_unchanged_record_with_its_homeserver_write_owed_told() {
    // The record goes to the client unchanged at the upkeep, and its Homeserver write, owed
    // since the last one failed, fails again: the receive tells the host it is owed.
    let w = World::new();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new()
                .request()
                .pay()
                .build()
                .unwrap(),
            super::publishing(),
            crate::common::store(),
        )
        .await;
    w.rail
        .set_endpoint_identifiers(vec![endpoint("btc-onchain-address")]);
    w.homeserver.fail_writes(1, false);
    let signed = shop.receive(None).await.unwrap();
    assert!(signed.app_record_owed.is_some(), "{signed:?}");
    let held = shop.app().record().clone();
    // Nothing to change now; every Homeserver write of this receive fails, the client's own
    // at its read and the upkeep's.
    w.homeserver.fail_writes(4, false);
    let unchanged = shop.receive(None).await.unwrap();
    assert_eq!(shop.app().record(), &held);
    let owed = unchanged.app_record_owed.unwrap();
    assert!(owed.contains("Homeserver"), "{owed}");
}

#[tokio::test]
async fn test_own_record_unknown_store_result_told_at_a_receive_that_skips_the_upkeep() {
    // The store can't tell whether the wallet's last write of its record was applied. Its
    // account is then gone at the dispatch: the receive returns at once, before the upkeep,
    // and still tells the host the record is owed until the app is loaded again.
    use std::sync::atomic::{AtomicBool, Ordering};
    let w = World::new();
    let base = crate::common::store();
    let faulty = std::sync::Arc::new(super::UnknownOnce {
        inner: std::sync::Arc::clone(&base),
        armed: AtomicBool::new(false),
    });
    let wallet = w
        .wallet_on(
            "wallet",
            std::sync::Arc::clone(&faulty)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let wallet_id = wallet.app_id();
    drop(wallet);
    let transport = std::sync::Arc::new(crate::erasure::ErasedDispatch {
        inner: std::sync::Arc::clone(&w.router),
        erased: AtomicBool::new(false),
    });
    let mut wallet = w
        .load_with_transport(
            &w.alice,
            std::sync::Arc::clone(&faulty)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
            wallet_id,
            std::sync::Arc::clone(&transport)
                as std::sync::Arc<dyn pubky_dispatch_client::transport::Transport>,
        )
        .await;
    wallet.receive(None).await.unwrap();
    w.rail
        .set_endpoint_identifiers(vec![endpoint("btc-onchain-address")]);
    faulty.armed.store(true, Ordering::SeqCst);
    assert!(wallet.update_own_record().await.is_err());
    transport.erased.store(true, Ordering::SeqCst);
    w.homeserver
        .remove(w.alice_id(), pubky_dispatch_core::records::IDENTITY_PATH);
    for _ in 0..4 {
        assert!(wallet.receive(None).await.is_err());
        w.clock.advance_ms(6 * crate::common::HOUR_MS);
    }
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.account_gone, "{summary:?}");
    let owed = summary.app_record_owed.unwrap();
    assert!(owed.contains("loaded again"), "{owed}");
}

#[tokio::test]
async fn test_own_record_missing_copy_on_shared_keys_told_until_written_back() {
    // Alice's wallet runs on two devices that share its keys, and the record's copy on the
    // Homeserver goes missing: another device may have deleted it to leave, so the client
    // writes it back only once the Dispatch shows the app current. After a `missed` item, the
    // second device's read waits for a data epoch's scope key, so it reads no feed to its end
    // and shows nothing current: the receive tells the host the copy is owed. Once the key
    // comes and the listing is done, a receive reads the feed, writes the copy back and clears
    // that.
    let w = World::new();
    let mut first = w
        .join_with(
            &w.alice,
            "wallet",
            paykit_sdk::AppScopes::new()
                .request()
                .pay()
                .build()
                .unwrap(),
            super::publishing(),
            crate::common::store(),
        )
        .await;
    first.receive(None).await.unwrap();
    let backup = first.backup().await.unwrap();
    let mut second = Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        super::publishing(),
        &backup,
        std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    // The host marks the device as one of several sharing the app's keys.
    second.app_mut().set_multi_device(true).await.unwrap();
    // The client's reads settle the restore's verdict; Paykit's own listing is still to come.
    crate::common::restore_with_unknown_cursor(&mut second).await;
    let path = pubky_dispatch_core::records::app_record_path(&second.app_id());
    let alice = w.alice_id();
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    second.app_mut().receive(None).await.unwrap();
    w.homeserver.remove(alice, &path);
    w.clock
        .advance_ms(pubky_dispatch_client::app::PUBLISHED_CHECK_MS + 1);
    let summary = second.receive(None).await.unwrap();
    assert!(summary.scope_keys_awaited, "{summary:?}");
    let owed = summary.app_record_owed.unwrap();
    assert!(owed.contains("missing"), "{owed}");
    assert!(w.homeserver.file(alice, &path).is_none());
    crate::certificate::store_bundle(&w, second.app_id(), &second.app().cert().clone());
    let mut cleared = None;
    for _ in 0..3 {
        let summary = second.receive(None).await.unwrap();
        if !summary.scope_keys_awaited && !summary.report.more {
            cleared = Some(summary);
            break;
        }
    }
    let summary = cleared.expect("the key comes");
    assert_eq!(summary.app_record_owed, None, "{summary:?}");
    assert!(w.homeserver.file(alice, &path).is_some());
}

/// Alice's wallet's scopes with the scope `chat`, whose root no protocol of the wallet owns:
/// the Dispatch client refuses a renewal carrying it (Dispatch spec 3.5).
fn scopes_with_an_unowned_root() -> paykit_sdk::RequestedScopes {
    let mut scopes = paykit_sdk::AppScopes::new().pay().build().unwrap();
    scopes.scopes.push("chat".into());
    scopes
}

/// `error` says that only another certificate from the signer lets the app's record change,
/// as a wait of the record alone.
fn waits_for_the_signer(error: &paykit_sdk::PaykitError) {
    use paykit_sdk::{NotNowReason, PaykitError, Refusal};
    assert!(
        matches!(
            error,
            PaykitError::Refused(Refusal::NotNow(NotNowReason::RecordRenewalRefused))
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_own_record_change_under_a_refused_renewal_waits_for_the_signer() {
    // The app refused the renewal its `identity.json` lists. No later read ends that, so every
    // call that changes its record says so, also after a restart, and goes through once the
    // signer's next one is taken (Dispatch spec 3.5, 4.2).
    let w = World::new();
    let storage = crate::common::store();
    let runs_with = AppScopes::new().request().pay().build().unwrap();
    let mut refused_scopes = runs_with.clone();
    refused_scopes.scopes.push("chat".into());
    let joined = w.join_with(
        &w.alice,
        "wallet",
        runs_with.clone(),
        super::publishing(),
        std::sync::Arc::clone(&storage),
    );
    let mut wallet = joined.await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    wallet.receive(None).await.unwrap();
    let refused = crate::certificate::renew(&w, me, &refused_scopes, 1_000);
    crate::certificate::list(&w, me, &old, &refused);
    wallet.receive(None).await.unwrap();
    let changes = [
        RecordChange::Set,
        RecordChange::Replace,
        RecordChange::Remove,
        RecordChange::Capabilities,
    ];
    for change in changes {
        waits_for_the_signer(&change_record(&mut wallet, change).await.unwrap_err());
        drop(wallet);
        let clock = w.clock.clone();
        let loaded = w.load_with(
            &w.alice,
            std::sync::Arc::clone(&storage),
            me,
            clock,
            super::publishing(),
        );
        wallet = loaded.await;
        waits_for_the_signer(&change_record(&mut wallet, change).await.unwrap_err());
    }
    let taken = crate::certificate::renew(&w, me, &runs_with, 2_000);
    crate::certificate::list(&w, me, &refused, &taken);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), taken.hash());
    for change in changes {
        change_record(&mut wallet, change).await.unwrap();
    }
}

#[tokio::test]
async fn test_own_record_listed_renewal_the_app_refused_leaves_the_receive_work_done() {
    // Alice's newest `identity.json` lists a renewal of her wallet's certificate that the
    // wallet refuses: the Dispatch would refuse a record under the certificate it presents, so
    // the client signs and sends none (Dispatch spec 3.5, 4.2). The upkeep's record is owed,
    // and the receive's other work goes on: bob's request is taken in the same receive.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let me = wallet.app_id();
    let old = wallet.app().cert().clone();
    let refused = crate::certificate::renew(&w, me, &scopes_with_an_unowned_root(), 1_000);
    wallet.receive(None).await.unwrap();
    crate::certificate::list(&w, me, &old, &refused);
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), old.hash());
    let owed = summary.app_record_owed.unwrap();
    assert!(
        owed.contains("refused the app record's update for now"),
        "{owed}"
    );
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
    // Every later receive goes on too, while the listing stands.
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.app_record_owed.is_some(), "{summary:?}");
    // No receive ends this, so an update of the record names the signer's next renewal.
    waits_for_the_signer(&wallet.update_own_record().await.unwrap_err());
    // A renewal the wallet runs with, listed in its place, is taken at a read, and the
    // record goes again under it.
    let fixed = crate::certificate::renew(
        &w,
        me,
        &paykit_sdk::AppScopes::new().pay().build().unwrap(),
        2_000,
    );
    wallet.receive(None).await.unwrap();
    crate::certificate::list(&w, me, &refused, &fixed);
    let mut owed = Some(String::new());
    for _ in 0..3 {
        owed = wallet.receive(None).await.unwrap().app_record_owed;
        if owed.is_none() {
            break;
        }
    }
    assert_eq!(owed, None);
    assert_eq!(wallet.app().cert().hash(), fixed.hash());
}

/// A protocol that owns the scope root `chat` and takes nothing, so an app registering it
/// beside Paykit runs with a renewal carrying `chat`.
struct Chat;

impl pubky_dispatch_client::app::Protocol for Chat {
    fn name(&self) -> String {
        "chat".into()
    }
    fn has_keys(&self, _: &str) -> bool {
        false
    }
    fn sent_between_own_apps(&self, _: &str) -> bool {
        false
    }
    fn check_scopes(
        &self,
        _: &pubky_dispatch_core::message::Message,
        _: &pubky_dispatch_core::records::AppCert,
        _: &pubky_dispatch_core::records::AppCert,
    ) -> Result<(), String> {
        Err("chat takes nothing here".into())
    }
    fn accepts(&self, _: &pubky_dispatch_core::records::AppCert) -> Vec<String> {
        Vec::new()
    }
    fn check_body(&self, _: &pubky_dispatch_client::app::ReceivedMessage) -> Result<(), String> {
        Err("chat takes nothing here".into())
    }
    fn resend_needed(
        &self,
        _: &pubky_dispatch_client::app::ResendNeeded,
    ) -> Result<Vec<pubky_dispatch_client::app::LocalWrite>, pubky_dispatch_client::app::StoreFailure>
    {
        Ok(Vec::new())
    }
    fn missed(
        &self,
        _: &pubky_dispatch_client::app::MissedEntries,
    ) -> Result<Vec<pubky_dispatch_client::app::LocalWrite>, pubky_dispatch_client::app::StoreFailure>
    {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn test_own_record_restore_over_a_record_under_a_refused_renewal_waits_for_the_next_one() {
    // Alice's wallet is backed up. Another installation of it, restored from that backup
    // beside a protocol owning `chat`, takes a listed renewal carrying `chat` and puts its
    // record under it. A third installation, restored from the same backup with Paykit alone,
    // refuses that renewal: its first read leaves the record the Dispatch holds unread as the
    // base of its next one, and no record is signed or sent (Dispatch spec 4.2). Its reads get
    // to no page of the feed, so nothing tells yet whether another copy went further (Dispatch
    // spec 12.4): the receives go on, and a payment and a message wait. Once the signer
    // issues a renewal the installation takes, both go.
    use std::sync::Arc;

    use pubky_dispatch_client::app::{AppEvent, ProtocolSet, RecordBaseCause};

    let w = World::new();
    let mut first = w.wallet("wallet").await;
    let me = first.app_id();
    let old = first.app().cert().clone();
    let mut shop = w.shop().await;
    let to_pay = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let to_reject = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    first.receive(None).await.unwrap();
    let backup = first.backup().await.unwrap();
    drop(first);
    let renewed = crate::certificate::renew(&w, me, &scopes_with_an_unowned_root(), 1_000);
    crate::certificate::list(&w, me, &old, &renewed);
    let mut second = Paykit::restore_with_protocols(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
        |p| ProtocolSet::new(vec![p, Arc::new(Chat)]),
    )
    .await
    .unwrap();
    for _ in 0..4 {
        second.receive(None).await.unwrap();
        w.clock.advance_ms(1_000);
    }
    assert_eq!(second.app().cert().hash(), renewed.hash());
    assert_eq!(
        w.alice.dispatch().app(&me).record.as_ref(),
        Some(second.app().record())
    );
    drop(second);
    let mut third = Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..4 {
        let summary = third.receive(None).await.unwrap();
        assert_eq!(summary.report.held_cursor, None, "{summary:?}");
        assert_eq!(summary.app_record_owed, None, "{summary:?}");
        w.clock.advance_ms(1_000);
    }
    assert_eq!(third.app().restore_held_cursor(), None);
    let unread: Vec<_> = third
        .app_mut()
        .unacknowledged_events()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event {
            AppEvent::RecordBaseUnread { cause, .. } => Some(cause),
            _ => None,
        })
        .collect();
    assert_eq!(unread, [RecordBaseCause::CertificateRefused]);
    assert_eq!(third.app().cert().hash(), old.hash());
    // The record at the Dispatch is still the one the other installation put.
    assert_ne!(
        w.alice.dispatch().app(&me).record.as_ref(),
        Some(third.app().record())
    );
    // No receive ends this, so an update of the record names the signer's next renewal.
    waits_for_the_signer(&third.update_own_record().await.unwrap_err());
    let paid = third
        .pay_request(&to_pay, paykit_sdk::PayOptions::default())
        .await;
    waits_for_the_first_read(&paid.outcome.unwrap_err());
    waits_for_the_first_read(&third.reject_request(&to_reject, None).await.unwrap_err());
    assert!(w.rail.all_pay_calls().is_empty());

    let next = crate::certificate::renew(&w, me, &AppScopes::new().pay().build().unwrap(), 1_000);
    crate::certificate::list(&w, me, &renewed, &next);
    crate::common::finish_listing(&mut third).await;
    assert_eq!(third.app().cert().hash(), next.hash());
    assert!(third.app().restore_held_cursor().is_some());
    third.reconcile().await.unwrap();
    third
        .end_reconcile(pubky_dispatch_client::app::UserConfirmed::new())
        .await
        .unwrap();
    let options = crate::common::over_hold(&third, &to_pay).await;
    let paid = third.pay_request(&to_pay, options).await.outcome.unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
    third.reject_request(&to_reject, None).await.unwrap();
    shop.receive(None).await.unwrap();
    let mut statuses: Vec<_> = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .map(|record| record.status)
        .collect();
    statuses.sort_by_key(|status| format!("{status:?}"));
    assert_eq!(
        statuses,
        [
            paykit_sdk::PayeeStatus::ProofReceived,
            paykit_sdk::PayeeStatus::Rejected
        ]
    );
}

/// `error` says that a restored wallet's outgoing work waits for its first read (Dispatch
/// spec 12.4).
fn waits_for_the_first_read(error: &paykit_sdk::PaykitError) {
    use paykit_sdk::PaykitError;
    use pubky_dispatch_client::app::{AppError, Refusal};
    assert!(
        matches!(
            error,
            PaykitError::Client(AppError::Refused(Refusal::NotNow(why)))
                if why.contains("awaits the restore's first read")
        ),
        "{error:?}"
    );
}
