//! An app its identity's signer removed (Dispatch spec 12.2): what proves the removal, what the
//! app answers from then on, and what the user's new approval finds of its payments.

use std::sync::{Arc, Mutex};

use futures_util::FutureExt;

use crate::common::{draft, request_from, store, World, ALICE_ORIGIN};
use crate::resume::SilentHomeserver;
use crate::sends::{asked, nobody};
use paykit_sdk::rail::{Behaviour, Rail};
use paykit_sdk::{
    AppScopes, ListsCall, MessageDelivery, PayOptions, Paykit, PaykitConfig, PaykitError,
    PeersCall, Refusal, RequestRef, RequestStatus,
};
use pubky_dispatch_client::app::{AppError, AppEvent, HomeserverReader, DOC_CACHE_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};
use pubky_dispatch_client::testing::Fault as DispatchFault;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use pubky_dispatch_core::enc::pubky_id;
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::records::{RemovedApp, IDENTITY_PATH};

/// Alice's wallet, which pays and requests, on `kept`, with bob invited.
async fn wallet_on(w: &World, name: &str, kept: Arc<dyn StateStore>) -> Paykit {
    let scopes = AppScopes::new().pay().request().contacts().build().unwrap();
    let mut wallet = w
        .join_with(&w.alice, name, scopes, PaykitConfig::default(), kept)
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    wallet
}

async fn reload(w: &World, kept: Arc<dyn StateStore>, app_id: [u8; 16]) -> Paykit {
    w.load_with(
        &w.alice,
        kept,
        app_id,
        w.clock.clone(),
        PaykitConfig::default(),
    )
    .await
}

/// Alice's signer publishes the version that removes `app` and raises the data epoch
/// (Dispatch spec 12.2 step 3), to the Dispatch and then the Homeserver.
fn publish_removal(w: &World, app: [u8; 16]) {
    let now = w.clock.now_ms();
    w.alice
        .next_doc(|body| {
            body.apps.retain(|listed| listed.app_id != app);
            body.removed.push(RemovedApp {
                app_id: app,
                distrust_from: now,
            });
            body.data_epoch += 1;
        })
        .unwrap();
}

/// Alice's signer removes `app`: revoked at the Dispatch, then published.
pub(crate) fn remove(w: &World, app: [u8; 16]) {
    w.alice.dispatch().revoke(app).unwrap();
    publish_removal(w, app);
}

#[track_caller]
fn assert_removed<T: std::fmt::Debug>(told: Result<T, PaykitError>) {
    let error = told.unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::AppRemoved), "{error:?}");
}

/// A receive the Dispatch refuses while nothing proves the removal: it ends as the Dispatch or
/// the client says, and never as a removal.
async fn assert_not_told(w: &World, app: &mut Paykit) {
    for _ in 0..3 {
        match app.receive(None).await {
            Ok(summary) => assert!(summary.report.stopped, "{summary:?}"),
            Err(error) => assert_eq!(
                error.code(),
                Some(pubky_dispatch_core::http::ErrorCode::NotCurrent),
                "{error:?}"
            ),
        }
        assert!(!app.app_removed());
    }
    let sent = app
        .send_request(w.bob_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap_err();
    assert_ne!(sent.refusal(), Some(&Refusal::AppRemoved), "{sent:?}");
}

#[tokio::test]
async fn test_removed_app_is_told_by_the_first_receive_and_every_call_after() {
    // The wallet learns of its removal at the first receive after a restart, not at a later
    // one, and every call that needs the approval says the same from then on, also after
    // another restart with no network. Nothing is sent or paid, and what it paid, and a request
    // it kept with no network before, still read.
    let w = World::new();
    let kept = store();
    let mut wallet = wallet_on(&w, "wallet", Arc::clone(&kept)).await;
    let mut shop = w.shop().await;
    let paid = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let open = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    w.router.remove(ALICE_ORIGIN);
    let offline = draft("4", w.clock.now_ms());
    let unsent = wallet.send_request(w.bob_id(), offline).await.unwrap();
    w.router.add_dispatch(ALICE_ORIGIN, w.alice.dispatch());
    let app_id = wallet.app_id();
    drop(wallet);
    remove(&w, app_id);

    let mut wallet = reload(&w, Arc::clone(&kept), app_id).await;
    assert_removed(wallet.receive(None).await);
    for restarted in [false, true] {
        if restarted {
            drop(wallet);
            w.router.remove(ALICE_ORIGIN);
            w.homeserver.set_down(true);
            wallet = reload(&w, Arc::clone(&kept), app_id).await;
        }
        assert!(wallet.app_removed());
        assert_removed(wallet.receive(None).await);
        let request = draft("3", w.clock.now_ms());
        assert_removed(wallet.send_request(w.bob_id(), request).await);
        assert_removed(wallet.keep_peer(&w.bob_id()).await);
        let refused = wallet.pay_request(&open, PayOptions::default()).await;
        assert_removed(refused.outcome);
        assert_removed(wallet.resume_payments().await);
        assert_removed(wallet.reconcile().await);
        assert_eq!(wallet.payments().await.unwrap().len(), 1);
        wallet.payment_outcomes().await.unwrap();
        let delivery = wallet.message_delivery(&unsent.msg_id).await.unwrap();
        assert!(
            matches!(delivery, Some(MessageDelivery::Kept { .. })),
            "{delivery:?}"
        );
    }
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_removed_app_send_and_payment_tell_the_removal_themselves() {
    // With no receive in between, the first request or payment after the removal says it too.
    for pays in [false, true] {
        let w = World::new();
        let mut wallet = wallet_on(&w, "wallet", store()).await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        remove(&w, wallet.app_id());
        if pays {
            let refused = wallet.pay_request(&request, PayOptions::default()).await;
            assert_removed(refused.outcome);
            assert!(wallet.payments().await.unwrap().is_empty());
        } else {
            let request = draft("3", w.clock.now_ms());
            assert_removed(wallet.send_request(w.bob_id(), request).await);
        }
        assert!(w.rail.all_executions().is_empty());
    }
}

#[tokio::test]
async fn test_removed_app_refused_before_the_publication_is_told_once_published() {
    // The signer revokes at the Dispatch first and publishes after (Dispatch spec 12.2). A
    // wallet that reads in between is stopped by its client, which reports `Removed` and reads
    // no document from then on. The published one still proves the removal, and the proof is
    // kept.
    let w = World::new();
    let kept = store();
    let mut wallet = wallet_on(&w, "wallet", Arc::clone(&kept)).await;
    let app_id = wallet.app_id();
    w.alice.dispatch().revoke(app_id).unwrap();
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary
        .report
        .events
        .iter()
        .any(|event| matches!(event, AppEvent::Removed)));
    assert_not_told(&w, &mut wallet).await;

    publish_removal(&w, app_id);
    assert_removed(wallet.receive(None).await);
    drop(wallet);
    w.homeserver.set_down(true);
    let mut wallet = reload(&w, kept, app_id).await;
    assert!(wallet.app_removed());
    assert_removed(wallet.receive(None).await);
}

#[tokio::test]
async fn test_removed_app_stays_told_when_its_backup_is_restored_again() {
    // The same backup restored again into its store restores nothing, so the wallet opens as
    // a load opens it: the removal found since is told at once, with no Homeserver to read.
    let w = World::new();
    let kept = store();
    let mut wallet = wallet_on(&w, "wallet", store()).await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let restore = || {
        Paykit::restore(
            w.env(&w.alice, Arc::clone(&kept)),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
    };
    let mut wallet = restore().await.unwrap();
    wallet.receive(None).await.unwrap();
    remove(&w, wallet.app_id());
    let request = draft("1", w.clock.now_ms());
    assert_removed(wallet.send_request(w.bob_id(), request).await);
    drop(wallet);

    w.homeserver.set_down(true);
    let mut wallet = restore().await.unwrap();
    assert!(wallet.app().already_restored());
    assert!(wallet.app_removed());
    assert_removed(wallet.receive(None).await);
}

#[tokio::test]
async fn test_removed_app_is_told_over_a_pause() {
    // Another copy took over from the wallet, which paused, and the user then removed the app
    // in the signer. A pause can end and a removal can't, so once the wallet knows both, every
    // call says the removal, also after a restart with no network.
    let w = World::new();
    let kept = store();
    let mut old = wallet_on(&w, "wallet", Arc::clone(&kept)).await;
    let app_id = old.app_id();
    let backup = old.backup().await.unwrap();
    let mut new = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    new.receive(None).await.unwrap();
    old.receive(None).await.unwrap();
    assert!(old.paused().is_some());
    remove(&w, app_id);
    assert!(old.confirm_removed().await.unwrap());

    assert_removed(old.receive(None).await);
    drop(old);
    w.homeserver.set_down(true);
    let mut old = reload(&w, kept, app_id).await;
    assert!(old.paused().is_some());
    assert_removed(old.receive(None).await);
    let request = draft("1", w.clock.now_ms());
    assert_removed(old.send_request(w.bob_id(), request).await);
}

#[tokio::test]
async fn test_removed_app_is_never_told_from_the_dispatch_alone() {
    // A Dispatch that lost the identity, or was set back to before the wallet joined, refuses it
    // as it refuses a removed app. The published identity.json still lists the wallet, so it
    // isn't removed.
    let w = World::new();
    let mut wallet = wallet_on(&w, "wallet", store()).await;
    w.alice.dispatch().lose_identity();
    assert_not_told(&w, &mut wallet).await;

    let w = World::new();
    let _tablet = w.wallet("tablet").await;
    let before = w.homeserver.identity_doc(&w.alice_id()).unwrap();
    let mut wallet = wallet_on(&w, "wallet", store()).await;
    w.alice.dispatch().set_back_to(&before);
    assert_not_told(&w, &mut wallet).await;
    // Nor does a Homeserver set back with it, whose older document lists no such app yet.
    w.homeserver.publish(&before).unwrap();
    assert_not_told(&w, &mut wallet).await;
}

#[tokio::test]
async fn test_removed_app_is_not_told_while_the_homeserver_is_down() {
    // The Dispatch refuses the wallet and nothing can be proven yet: no removal is told, and
    // the first receive that reaches the Homeserver tells it.
    let w = World::new();
    let mut wallet = wallet_on(&w, "wallet", store()).await;
    remove(&w, wallet.app_id());
    w.homeserver.set_down(true);
    assert_not_told(&w, &mut wallet).await;
    w.homeserver.set_down(false);
    assert_removed(wallet.receive(None).await);
}

/// A new approval of Alice's wallet after `old` was removed: received, and reconciled as often
/// as it asks for.
async fn approved_again(w: &World, old: &Paykit, kept: Arc<dyn StateStore>) -> Paykit {
    remove(w, old.app_id());
    let mut wallet = wallet_on(w, "wallet again", kept).await;
    wallet.receive(None).await.unwrap();
    if let Err(error) = wallet.reconcile().await {
        assert!(
            matches!(
                error.refusal(),
                Some(Refusal::NotNow(
                    paykit_sdk::NotNowReason::RecordsUnlisted { .. }
                ))
            ),
            "{error:?}"
        );
        wallet.reconcile().await.unwrap();
    }
    wallet
}

async fn requested(w: &World) -> (Paykit, RequestRef) {
    let mut wallet = wallet_on(w, "wallet", store()).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    (wallet, request)
}

#[tokio::test]
async fn test_removed_app_payment_is_paid_for_the_new_approval_too() {
    // A request paid before the removal is never paid again by the user's new approval.
    let w = World::new();
    let (mut old, request) = requested(&w).await;
    old.pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let mut wallet = approved_again(&w, &old, store()).await;
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Paid
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::AlreadyPaid));
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_removed_app_open_payment_stays_in_doubt_for_the_new_approval() {
    // A payment open at the removal reads "may already be paid" for the user's new approval,
    // also after a restart, and is never paid again by itself (Paykit spec 7.3). The host asks
    // nothing and answers nothing: the attempt stays open.
    let w = World::new();
    let (mut old, request) = requested(&w).await;
    w.rail.next(Behaviour::Hang);
    old.pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let kept = store();
    let mut wallet = approved_again(&w, &old, Arc::clone(&kept)).await;
    for restarted in [false, true] {
        if restarted {
            let app_id = wallet.app_id();
            drop(wallet);
            wallet = reload(&w, Arc::clone(&kept), app_id).await;
            wallet.receive(None).await.unwrap();
        }
        assert_eq!(
            wallet.request(&request).await.unwrap().status,
            RequestStatus::MayBePaid
        );
        let refused = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert!(
            matches!(
                refused.refusal(),
                Some(Refusal::MayBePaid { doubt: None, .. })
            ),
            "{refused:?}"
        );
    }
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_removed_app_open_payment_is_refused_before_any_reconciliation() {
    // The user's new approval has only read the feed and the records, which don't tell of an
    // attempt the removed app left open. A payment reads the claim itself, and what it found
    // stays known (Paykit spec 7.1, 7.3).
    let w = World::new();
    let (old, request) = {
        let (mut old, request) = requested(&w).await;
        w.rail.next(Behaviour::Hang);
        old.pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        (old, request)
    };
    remove(&w, old.app_id());
    let mut wallet = wallet_on(&w, "wallet again", store()).await;
    while wallet
        .receive(None)
        .await
        .unwrap()
        .records_unlisted
        .is_some()
    {}
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::MayBePaid { doubt: None, .. })
        ),
        "{refused:?}"
    );
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::MayBePaid
    );
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_removed_app_is_refused_by_the_steps_its_calls_share() {
    // The removal is known from a read of the Homeserver alone: the client still takes itself
    // for current. The step a host runs before a direct call of the client, the calls that act,
    // the read of the lists and every end of reconcile mode refuse it, also after a restart with
    // no network. What the wallet holds still reads.
    let w = World::new();
    let kept = store();
    let mut wallet = wallet_on(&w, "wallet", Arc::clone(&kept)).await;
    let app_id = wallet.app_id();
    remove(&w, app_id);
    assert!(wallet.refuse_removed().is_ok());
    assert!(wallet.confirm_removed().await.unwrap());
    for restarted in [false, true] {
        if restarted {
            w.router.remove(ALICE_ORIGIN);
            w.homeserver.set_down(true);
            drop(wallet);
            wallet = reload(&w, Arc::clone(&kept), app_id).await;
        }
        let held = wallet.app().own_identity();
        assert!(held.listed_cert(&app_id).is_some());
        assert_removed(wallet.refuse_removed());
        assert_removed(wallet.read_first_after_restore().await);
        assert_removed(wallet.flush().await);
        assert_removed(wallet.block(&w.bob_id()).await);
        assert_removed(wallet.unblock(&w.bob_id()).await);
        assert_removed(wallet.allow_connect(&w.bob_id()).await);
        assert_removed(wallet.update_own_record().await);
        assert_removed(wallet.allow_list().await);
        assert_removed(wallet.finish_reconcile().await);
        assert_removed(wallet.counterparty_blocked_now(&w.bob_id()).await);
        assert_removed(wallet.recovery_members().await);
        assert_removed(wallet.reconcile_allowance(&[7; 32]).await);
        assert_removed(wallet.protocol_reconcile_held("paykit_pay").await);
        assert_removed(wallet.end_protocol_reconcile("paykit").await);
        assert!(wallet.payments().await.unwrap().is_empty());
        assert!(wallet.requests().await.unwrap().entries.is_empty());
        wallet.unacknowledged_events().await.unwrap();
    }
}

#[tokio::test]
async fn test_removed_app_reads_nothing_for_the_calls_it_refuses() {
    // The removal is known and the network answers. The calls that would read the deny list, the
    // recovery's directory or an Allowance's ledger refuse it first, and a delivery makes no read
    // of the lists for the message that waits for one.
    let w = World::new();
    let mut wallet = wallet_on(&w, "wallet", store()).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let bob = w.bob_id();
    wallet.app_mut().hold_queued(&bob).await.unwrap();
    wallet.reject_request(&request, None).await.unwrap();
    wallet.app_mut().release_queued(&bob).await.unwrap();
    remove(&w, wallet.app_id());
    assert!(wallet.confirm_removed().await.unwrap());

    let sent = w.router.log().len();
    let read = w.homeserver.identity_reads(&w.alice_id());
    assert_removed(wallet.counterparty_blocked_now(&bob).await);
    assert_removed(wallet.recovery_members().await);
    assert_removed(wallet.reconcile_allowance(&[7; 32]).await);
    assert_removed(wallet.flush_outbox_in_delivery().await);
    assert_eq!(w.router.log().len(), sent);
    assert_eq!(w.homeserver.identity_reads(&w.alice_id()), read);
}

/// The removal is known, and the client still takes itself for current: a message waits to be
/// sent to bob, and one of his for him to be looked up. Neither goes on, whether his server was
/// asked before the removal or not, and nothing is listed to be asked again.
#[tokio::test]
async fn test_removed_app_looks_nobody_up_and_sends_nothing() {
    for asked in [false, true] {
        let w = World::new();
        let mut wallet = wallet_on(&w, "wallet", store()).await;
        let mut shop = w.shop().await;
        wallet.receive(None).await.unwrap();
        wallet.send_apart(true);
        w.clock.advance_ms(DOC_CACHE_MS);
        request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let report = wallet.receive(None).await.unwrap().report;
        assert_eq!(report.senders_awaited, 1);
        let request = draft("2", w.clock.now_ms());
        let sent = wallet.send_request(w.bob_id(), request).await.unwrap();
        let mut due = wallet.work_due();
        assert_eq!(due.iter().filter(|work| work.looks_up()).count(), 1);
        assert_eq!(due.len(), 2);
        // The look-up first: it asks nothing while the send already reads the document.
        due.sort_by_key(|work| !work.looks_up());
        let mut steps = Vec::new();
        for work in due {
            let answer = if asked {
                let ask = wallet.peer_step(&work, None).await.unwrap().unwrap();
                Some(ask.ask().await)
            } else {
                None
            };
            steps.push((work, answer));
        }

        remove(&w, wallet.app_id());
        assert!(wallet.confirm_removed().await.unwrap());
        let requests = w.router.log().len();
        let reads = w.homeserver.identity_reads(&w.bob_id());
        for (work, answer) in steps {
            assert_removed(wallet.peer_step(&work, answer).await);
        }
        assert!(wallet.work_due().is_empty() && wallet.messages_to_send().is_empty());
        assert_eq!(w.router.log().len(), requests);
        assert_eq!(w.homeserver.identity_reads(&w.bob_id()), reads);
        let delivery = wallet.message_delivery(&sent.msg_id).await.unwrap();
        assert!(
            matches!(delivery, Some(MessageDelivery::Queued { tries: 0, .. })),
            "{delivery:?}"
        );
    }
}

#[tokio::test]
async fn test_removed_app_without_the_lists_still_knows_of_no_block() {
    // An app that doesn't read the lists needs no read to answer, so its removal changes nothing.
    let w = World::new();
    let scopes = AppScopes::new().allowance().build().unwrap();
    let mut other = w.join(&w.alice, "other", scopes).await;
    remove(&w, other.app_id());
    assert!(other.confirm_removed().await.unwrap());
    let blocked = other.counterparty_blocked_now(&w.bob_id()).await;
    assert_eq!(blocked.unwrap(), Some(false));
}

#[tokio::test]
async fn test_removed_app_is_refused_before_the_reload_of_a_failing_store() {
    // Every end of reconcile mode reloads the local state first. A known removal is told all the
    // same when the store fails that reload.
    let w = World::new();
    let fault = Arc::new(FaultStore::new(store(), Fault::None));
    let kept = Arc::clone(&fault) as Arc<dyn StateStore>;
    let mut wallet = wallet_on(&w, "wallet", kept).await;
    remove(&w, wallet.app_id());
    assert!(wallet.confirm_removed().await.unwrap());
    fault.fail_scan(b"duty/", 0);
    assert_removed(wallet.finish_reconcile().await);
}

#[tokio::test]
async fn test_removed_app_found_by_the_first_read_of_a_restore_does_nothing_more() {
    // The app is removed between its restore and its first read, which confirms the own identity
    // before anything else. That read learns of the removal, whether the client then asks for a
    // new data epoch's keys, which the Dispatch refuses it, or not. The work after it never
    // starts: its first step scans this app's block marks, and that scan would fail here.
    for (blocks, epoch_rises) in [(false, false), (false, true), (true, false), (true, true)] {
        let w = World::new();
        let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
        let mut wallet = w.join(&w.alice, "wallet", scopes).await;
        let backup = wallet.backup().await.unwrap();
        let app_id = wallet.app_id();
        drop(wallet);
        let fault = Arc::new(FaultStore::new(store(), Fault::None));
        let mut restored = Paykit::restore(
            w.env(&w.alice, Arc::clone(&fault) as Arc<dyn StateStore>),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        let removed = RemovedApp {
            app_id,
            distrust_from: w.clock.now_ms(),
        };
        w.alice
            .next_doc(|body| {
                body.apps.retain(|listed| listed.app_id != app_id);
                body.removed.push(removed);
                body.data_epoch += u64::from(epoch_rises);
            })
            .unwrap();
        assert!(restored.refuse_removed().is_ok());
        let sent = w.router.log().len();
        fault.fail_scan(b"p/paykit/bk/", 0);
        if blocks {
            assert_removed(restored.block(&w.bob_id()).await);
        } else {
            assert_removed(restored.receive(None).await);
        }
        assert!(restored.app_removed());
        let after = w.router.log().split_off(sent);
        let keys = |read: &String| read.starts_with("GET ") && read.ends_with("/keys");
        assert_eq!(after.len(), usize::from(epoch_rises), "{after:?}");
        assert!(after.iter().all(keys), "{after:?}");
    }
}

#[tokio::test]
async fn test_removed_app_is_known_before_its_mark_is_kept() {
    // The store fails the write that keeps the removal, or applies it and loses the answer. The
    // removal is known at once either way, and the next refused call writes it again: a restart
    // with no network still knows it.
    for lost in [false, true] {
        let w = World::new();
        let fault = Arc::new(FaultStore::new(store(), Fault::None));
        let kept = Arc::clone(&fault) as Arc<dyn StateStore>;
        let mut wallet = wallet_on(&w, "wallet", Arc::clone(&kept)).await;
        let app_id = wallet.app_id();
        remove(&w, app_id);
        if lost {
            fault.apply_put_once_as_unknown(b"p/paykit/rm");
        } else {
            fault.fail_put_once(b"p/paykit/rm");
        }
        let failed = wallet.confirm_removed().await.unwrap_err();
        assert_eq!(failed.refusal(), None, "{failed:?}");
        assert!(wallet.app_removed());
        assert_removed(wallet.receive(None).await);
        drop(wallet);
        w.router.remove(ALICE_ORIGIN);
        w.homeserver.set_down(true);
        let wallet = reload(&w, kept, app_id).await;
        assert!(wallet.app_removed(), "lost: {lost}");
    }
}

#[tokio::test]
async fn test_removed_app_stays_known_when_the_document_that_proved_it_was_not_kept() {
    // The store fails the commit of the version that removes the wallet, at a restore's first
    // read or in an ordinary receive, and the write of the mark after it. The client goes back to
    // the version it stored, which lists the wallet, when a call reloads its state. The removal
    // stays known, and is kept by the next refused call: a restart with no network knows it.
    for restoring in [true, false] {
        let w = World::new();
        let fault = Arc::new(FaultStore::new(store(), Fault::None));
        let kept = Arc::clone(&fault) as Arc<dyn StateStore>;
        let first = if restoring {
            store()
        } else {
            Arc::clone(&kept)
        };
        let mut wallet = wallet_on(&w, "wallet", first).await;
        wallet.receive(None).await.unwrap();
        let app_id = wallet.app_id();
        if restoring {
            let backup = wallet.backup().await.unwrap();
            drop(wallet);
            wallet = Paykit::restore(
                w.env(&w.alice, Arc::clone(&kept)),
                PaykitConfig::default(),
                &backup,
                Arc::clone(&w.rail) as Arc<dyn Rail>,
                w.timer(),
            )
            .await
            .unwrap();
        }
        let removed = RemovedApp {
            app_id,
            distrust_from: w.clock.now_ms(),
        };
        w.alice
            .next_doc(|body| {
                body.apps.retain(|listed| listed.app_id != app_id);
                body.removed.push(removed);
            })
            .unwrap();
        let document = format!("ident/{}/doc", pubky_id(&w.alice_id()));
        fault.fail_put_once(document.as_bytes());
        let failed = wallet.receive(None).await.unwrap_err();
        let listed = |wallet: &Paykit| wallet.app().own_identity().listed_cert(&app_id).is_some();
        // What a call that only looks at the local state does first.
        wallet.app_mut().pending_duty_events().await.unwrap();
        assert!(listed(&wallet), "{restoring} {failed:?}");
        assert!(wallet.app_removed(), "{restoring} {failed:?}");
        assert_removed(wallet.refuse_removed());
        assert_removed(wallet.receive(None).await);
        drop(wallet);
        w.router.remove(ALICE_ORIGIN);
        w.homeserver.set_down(true);
        let wallet = reload(&w, kept, app_id).await;
        assert!(listed(&wallet) && wallet.app_removed(), "{restoring}");
    }
}

#[tokio::test]
async fn test_removed_app_stays_known_from_the_read_beside_a_claim_that_failed() {
    // A payment reads its claim and the own document at the same time (Paykit spec 4, 14). The
    // claim's read fails, and the store fails the commit of the version that removes the wallet.
    // The client goes back to the version it stored, which lists the wallet. The removal stays
    // known, and nothing is paid.
    let w = World::new();
    let fault = Arc::new(FaultStore::new(store(), Fault::None));
    let kept = Arc::clone(&fault) as Arc<dyn StateStore>;
    let mut wallet = wallet_on(&w, "wallet", kept).await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    publish_removal(&w, app_id);
    let document = format!("ident/{}/doc", pubky_id(&w.alice_id()));
    fault.fail_put_once(document.as_bytes());
    w.alice.dispatch().fail_next(DispatchFault::Error {
        path: "/claims".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    let paid = wallet.pay_request(&request, PayOptions::default()).await;
    let Err(PaykitError::Client(error)) = &paid.outcome else {
        panic!("{paid:?}");
    };
    assert!(matches!(error.unkept(), AppError::Store(_)), "{error:?}");
    // What a call that only looks at the local state does first.
    wallet.app_mut().pending_duty_events().await.unwrap();
    let own = wallet.app().own_identity();
    assert!(own.listed_cert(&app_id).is_some());
    assert!(wallet.app_removed());
    assert_removed(wallet.refuse_removed());
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_removed_app_is_told_by_the_recovery_read_that_finds_it() {
    // The read takes the version that removes the wallet, then fails to fetch the new keys.
    let w = World::new();
    let mut wallet = wallet_on(&w, "wallet", store()).await;
    wallet.receive(None).await.unwrap();
    remove(&w, wallet.app_id());
    assert_removed(wallet.recovery_members().await);
}

#[tokio::test]
async fn test_removed_app_is_not_told_by_a_document_that_does_not_verify() {
    // The Dispatch refuses the wallet, and the Homeserver serves the version that would remove
    // it signed by another key, or bytes that are no document. Neither proves a removal.
    let w = World::new();
    let mut wallet = wallet_on(&w, "wallet", store()).await;
    let app_id = wallet.app_id();
    w.alice.dispatch().revoke(app_id).unwrap();
    let mut body = wallet.app().own_identity().body().clone();
    body.version += 1;
    body.apps.retain(|listed| listed.app_id != app_id);
    body.removed.push(RemovedApp {
        app_id,
        distrust_from: w.clock.now_ms(),
    });
    let forged = w.bob.identity().key().sign_doc(
        pubky_dispatch_core::labels::sig::IDENTITY,
        &[],
        body.to_json().unwrap(),
    );
    let forged = serde_json::to_vec(&forged).unwrap();
    let cut = forged[..forged.len() - 1].to_vec();
    for served in [forged, cut, b"{}".to_vec()] {
        w.homeserver.put(w.alice_id(), IDENTITY_PATH, served);
        assert!(!wallet.confirm_removed().await.unwrap());
        assert_not_told(&w, &mut wallet).await;
    }
}

/// Alice's way to the Dispatch, on which her signer removes `app` before one request.
struct RemovedMidway {
    w: Arc<World>,
    app: [u8; 16],
    /// How many requests go first; `None` before a test sets it and once the app is removed.
    first: Mutex<Option<usize>>,
}

impl Transport for RemovedMidway {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.w.router.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        let mut first = self.first.lock().unwrap();
        if *first == Some(0) {
            remove(&self.w, self.app);
        }
        *first = first.and_then(|left| left.checked_sub(1));
        drop(first);
        self.w.router.send(request)
    }
}

#[tokio::test]
async fn test_removed_app_is_told_by_the_receive_the_removal_falls_into() {
    // The signer removes the wallet before one request of a receive, each in turn, those after
    // its read included. The receive ends well or tells the removal, never as the Dispatch's
    // refusal, and the one after it tells it.
    let mut told = 0;
    for first in 0.. {
        assert!(first < 100, "a receive makes fewer requests");
        let w = Arc::new(World::new());
        let kept = store();
        let mut wallet = wallet_on(&w, "wallet", Arc::clone(&kept)).await;
        wallet.receive(None).await.unwrap();
        let app = wallet.app_id();
        drop(wallet);
        let mut shop = w.shop().await;
        request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let way = Arc::new(RemovedMidway {
            w: Arc::clone(&w),
            app,
            first: Mutex::new(None),
        });
        let transport = Arc::clone(&way) as Arc<dyn Transport>;
        let mut wallet = w.load_with_transport(&w.alice, kept, app, transport).await;
        *way.first.lock().unwrap() = Some(first);
        let read = wallet.receive(None).await;
        if way.first.lock().unwrap().is_some() {
            read.unwrap();
            break;
        }
        if read.is_err() {
            assert_removed(read);
            told += 1;
        }
        assert_removed(wallet.receive(None).await);
    }
    assert!(told > 1, "{told}");
}

/// The Dispatch refuses the app during a call for many contacts. What was done keeps its answer,
/// the Dispatch is asked nothing more, and every other contact is told the removal, as a call for
/// one is.
#[tokio::test]
async fn test_removed_app_is_told_for_each_of_many_contacts() {
    let w = World::new();
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    let mut wallet = w.join(&w.alice, "wallet", scopes).await;
    let contacts: Vec<_> = (0..70).map(|n| nobody(&w, &format!("{n}"))).collect();
    let from = w.router.log().len();
    let mut call = PeersCall::keep(&contacts);
    let added = wallet.peers_turn(&mut call).await.unwrap();
    assert!(added.iter().all(|one| one.answer.is_ok()));
    remove(&w, wallet.app_id());
    let refused = wallet.peers_turn(&mut call).await.unwrap();
    assert_eq!((added.len(), refused.len(), call.is_done()), (32, 38, true));
    for one in refused {
        assert_removed(one.answer);
    }
    assert_eq!(asked(&w, from, "/ops"), 8);
    assert!(wallet.app_removed());
}

/// The host drops a turn that waits for the Homeserver, which tells whether the app was removed.
/// The turn decided no contact: the next one has an answer for each.
#[tokio::test]
async fn test_removed_app_is_told_for_the_contacts_of_a_dropped_turn() {
    let w = World::new();
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    let kept = store();
    let config = PaykitConfig::default();
    let joined = w.join_with(&w.alice, "wallet", scopes, config, kept.clone());
    let app_id = joined.await.app_id();
    let homeserver = SilentHomeserver::new(&w);
    let reads = Arc::clone(&homeserver) as Arc<dyn HomeserverReader>;
    let mut wallet = w.load_with_homeserver(&w.alice, kept, app_id, reads).await;
    let contacts: Vec<_> = (0..8).map(|n| nobody(&w, &format!("{n}"))).collect();
    remove(&w, app_id);
    homeserver.silence(Some(w.alice_id()));
    let from = w.router.log().len();
    let mut call = PeersCall::keep(&contacts);
    let turn = Box::pin(wallet.peers_turn(&mut call)).now_or_never();
    assert!(turn.is_none(), "{turn:?}");
    assert_eq!(asked(&w, from, "/ops"), 1);
    assert!(!call.is_done());
    homeserver.silence(None);
    let told = wallet.peers_turn(&mut call).await.unwrap();
    assert_eq!((told.len(), call.is_done()), (8, true));
    for one in told {
        assert_removed(one.answer);
    }
}

/// Batches sent at the same time are each refused for a reason of their own. If the Dispatch no
/// longer takes the app, by any of them, the app asks once whether it was removed, and tells that to
/// the contacts not sent any more too.
#[tokio::test]
async fn test_removed_app_is_told_beside_another_refusal() {
    for published in [true, false] {
        let w = World::new();
        let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
        let mut wallet = w.join(&w.alice, "wallet", scopes).await;
        let contacts: Vec<_> = (0..40).map(|n| nobody(&w, &format!("{n}"))).collect();
        for code in [
            ErrorCode::PermissionMissing,
            ErrorCode::NotCurrent,
            ErrorCode::PermissionMissing,
            ErrorCode::NotCurrent,
        ] {
            w.alice.dispatch().fail_next(DispatchFault::Error {
                path: "/ops".into(),
                code,
                current: serde_json::Value::Null,
            });
        }
        if published {
            publish_removal(&w, wallet.app_id());
        }
        let reads = w.homeserver.identity_reads(&w.alice_id());
        let mut call = PeersCall::keep(&contacts);
        let answers = wallet.peers_turn(&mut call).await.unwrap();
        assert!(call.is_done());
        assert_eq!(w.homeserver.identity_reads(&w.alice_id()), reads + 1);
        for (place, one) in answers.into_iter().enumerate() {
            let code = |code| assert_eq!(one.answer.as_ref().unwrap_err().code(), Some(code));
            match (place, published) {
                (0..8 | 16..24, _) => code(ErrorCode::PermissionMissing),
                (_, true) => assert_removed(one.answer),
                (_, false) => code(ErrorCode::NotCurrent),
            }
        }
    }
}

/// A removal of contacts whose read of the lists is refused tells the removal of the app as well.
#[tokio::test]
async fn test_removed_app_is_told_by_the_read_before_a_removal_of_contacts() {
    let w = World::new();
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    let mut wallet = w.join(&w.alice, "wallet", scopes).await;
    let contacts: Vec<_> = (0..5).map(|n| nobody(&w, &format!("{n}"))).collect();
    wallet
        .peers_turn(&mut PeersCall::keep(&contacts))
        .await
        .unwrap();
    remove(&w, wallet.app_id());
    w.alice.dispatch().fail_next(DispatchFault::Error {
        path: "/allow".into(),
        code: ErrorCode::NotCurrent,
        current: serde_json::Value::Null,
    });
    let from = w.router.log().len();
    let mut call = PeersCall::remove(&contacts);
    assert_removed(wallet.peers_turn(&mut call).await);
    assert_eq!(asked(&w, from, "/allow"), 1);
    assert_eq!(asked(&w, from, "/ops"), 0);
    assert!(wallet.app_removed());
}

/// The same for the lists of many counterparties.
#[tokio::test]
async fn test_removed_app_is_told_for_each_of_many_lists() {
    let w = World::new();
    let mut wallet = wallet_on(&w, "wallet", store()).await;
    let share = |n| crate::list_delivery::share(nobody(&w, &format!("{n}")), &format!("lno1{n}"));
    let mut call = ListsCall::new((0..12).map(share));
    let made = wallet.lists_turn(&mut call).await.unwrap();
    assert!(made.iter().all(|one| one.answer.is_ok()));
    remove(&w, wallet.app_id());
    let refused = wallet.lists_turn(&mut call).await.unwrap();
    assert_eq!((made.len(), refused.len(), call.is_done()), (8, 4, true));
    for one in refused {
        assert_removed(one.answer);
    }
    assert!(wallet.app_removed());
}
