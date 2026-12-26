//! After a provider loss the history record may be gone with the service: what is old is judged
//! as if records of its side were moved, until the app has found no history file in the folder
//! (Paykit spec 6.1, "Histories").

use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_sdk::rail::Rail;
use paykit_sdk::{AppScopes, PayOptions, Paykit, PaykitConfig, Refusal, RequestStatus, Stage};
use pubky_dispatch_client::app::DOC_CACHE_MS;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::ScriptedDispatch;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::{CLOCK_TOLERANCE_MS, DAY_MS};

use super::{as_listed, is_paid, moved_some, one_time, pay, signed};
use crate::common::{finish_listing, request_from, store, World};
use crate::credit_once::selling;
use crate::history::idle;
use crate::over_a_delete::credited_by_hand;
use crate::paid_after_failure::{handed_off_with, undated};
use crate::paid_periods::{notes, Side};
use crate::period_payments::{by_policy, by_user, february, january, march, monthly};
use crate::provider_loss::{declare_loss, doubt_of, executions, follow_loss, kept_loss, restored};
use crate::stored::kept;

/// Bob's `plaintext` comes to alice's `app` at `next`, the service she uses since the loss.
pub(crate) async fn comes(
    w: &World,
    next: &ScriptedDispatch,
    app: &mut Paykit,
    plaintext: &MessagePlaintext,
) {
    let keys = w.bob.identity().app_keys("shop");
    let cert = w.bob.dispatch().app(&keys.app_id_bytes()).cert.unwrap();
    next.send_plaintext(w.bob_id(), &cert, plaintext, &[app.app_id()])
        .unwrap();
    app.receive(None).await.unwrap();
}

/// Alice's wallet, which joins at `next` after the loss, and keeps no record of hers.
async fn joins(w: &World, next: &ScriptedDispatch) -> Paykit {
    let scopes = AppScopes::new().pay().build().unwrap();
    let approved = w.approve(&w.alice, "wallet", &scopes);
    let doc = w.homeserver.identity_doc(&w.alice_id()).unwrap();
    next.deliver_identity(&doc).unwrap();
    let rail = Arc::clone(&w.rail) as Arc<dyn Rail>;
    let env = w.env(&w.alice, store());
    let config = PaykitConfig::default();
    let mut wallet = Paykit::join(env, config, approved, rail, w.timer())
        .await
        .unwrap();
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    finish_listing(&mut wallet).await;
    wallet
}

/// Move the clock past the window of the loss `app` knows of.
async fn past_the_loss(w: &World, app: &Paykit) {
    let until = kept_loss(app).await.uncertain_until_ms() + 2 * CLOCK_TOLERANCE_MS;
    w.clock.set_ms(until.max(w.clock.now_ms()));
}

#[tokio::test]
async fn test_not_here_after_loss_ended_subscription_sent_again_stays_by_hand() {
    // Alice rejected or cancelled the subscription, and its record moved. The service then lost
    // everything, and the shop sends the request again to her new wallet.
    for ended in ["rejected", "cancelled"] {
        let w = World::new();
        let mut phone = w.wallet("phone").await;
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let (plaintext, request) = signed(&w, monthly());
        w.deliver(&w.bob, "shop", &w.alice, &[phone.app_id()], &plaintext);
        phone.receive(None).await.unwrap();
        if ended == "rejected" {
            phone.reject_request(&request, None).await.unwrap();
        } else {
            phone.accept_subscription(&request).await.unwrap();
            phone.cancel_request(&request, None).await.unwrap();
        }
        moved_some(&mut phone, Collection::PayerHistory).await;
        drop(phone);
        w.clock.advance_ms(MOVED_AFTER_MS);
        let next = declare_loss(&w);
        let mut wallet = joins(&w, &next).await;
        comes(&w, &next, &mut wallet, &plaintext).await;
        let shown = as_listed(&wallet, &request).await;
        assert!(shown.manual_only, "{ended}");
        // Accepted once more by its user, it still pays nothing on its own.
        wallet.accept_subscription(&request).await.unwrap();
        for period in [january(), february(), march()] {
            w.clock.set_ms(w.clock.now_ms().max(period.starts_at));
            wallet.receive(None).await.unwrap();
            let paid = by_policy(&mut wallet, &request, period).await;
            assert!(paid.is_err(), "{ended}: {paid:?}");
        }
        let paid = by_user(&mut wallet, &request, march(), PayOptions::default()).await;
        assert!(doubt_of(&paid).may_be_moved, "{ended}");
        assert_eq!(executions(&w), 0, "{ended}");
    }
}

#[tokio::test]
async fn test_not_here_after_loss_later_requests_are_in_no_doubt() {
    // Dated after the loss's window. The host was idle before, and the wallet found no history at
    // the Homeserver. Read in time they are paid as ever, and sent again once old for their user
    // to pay.
    for late in [false, true] {
        let w = World::new();
        drop(w.wallet("phone").await);
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let next = declare_loss(&w);
        let mut wallet = joins(&w, &next).await;
        past_the_loss(&w, &wallet).await;
        idle(&w, &mut wallet).await;
        let (once, request) = signed(&w, one_time(&w));
        let (monthly, subscription) = signed(&w, monthly());
        let old = w.clock.now_ms() + MOVED_AFTER_MS;
        if late {
            w.clock.set_ms(old);
        }
        comes(&w, &next, &mut wallet, &once).await;
        comes(&w, &next, &mut wallet, &monthly).await;
        w.clock.set_ms(old.max(w.clock.now_ms()));
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Open);
        assert_eq!(shown.manual_only, late);
        let paid = pay(&mut wallet, &request, PayOptions::default()).await;
        assert!(is_paid(&paid), "{late}: {paid:?}");
        let shown = as_listed(&wallet, &subscription).await;
        assert_eq!(shown.manual_only, late);
        wallet.accept_subscription(&subscription).await.unwrap();
        w.clock.set_ms(w.clock.now_ms().max(february().starts_at));
        wallet.receive(None).await.unwrap();
        let mut paid = by_policy(&mut wallet, &subscription, february()).await;
        if late {
            assert!(paid.is_err(), "{paid:?}");
            paid = by_user(
                &mut wallet,
                &subscription,
                february(),
                PayOptions::default(),
            )
            .await;
        }
        assert!(is_paid(&paid), "{late}: {paid:?}");
    }
}

#[tokio::test]
async fn test_not_here_after_loss_payee_keeps_the_proof_of_an_old_period() {
    // The shop is alice's here, and hers is the loss. January is old, February isn't. Its request's
    // record may be an older copy at the new service, so one without a note says nothing, and one
    // with it that January was credited.
    for (period, noted, by_hand) in [
        (january(), false, true),
        (january(), true, false),
        (february(), false, false),
    ] {
        let w = World::new();
        let mut shop = w.join(&w.alice, "shop", selling()).await;
        let pays = AppScopes::new().pay().build().unwrap();
        let mut wallet = w.join(&w.bob, "wallet", pays).await;
        wallet.app_mut().invite(&w.alice_id()).await.unwrap();
        shop.app_mut().invite(&w.bob_id()).await.unwrap();
        let request = request_from(&mut shop, w.bob_id(), monthly()).await;
        wallet.receive(None).await.unwrap();
        wallet.accept_subscription(&request).await.unwrap();
        shop.receive(None).await.unwrap();
        if noted {
            notes(&mut shop, Side::Payee, &request, &[period]).await;
        }
        w.clock.set_ms(period.ends_at + 60_000);
        declare_loss(&w);
        follow_loss(&mut shop).await;
        let old = january().ends_at + MOVED_AFTER_MS;
        w.clock.set_ms(old.max(w.clock.now_ms()));
        shop.receive(None).await.unwrap();
        w.clock.advance_ms(DOC_CACHE_MS);
        let paid = by_user(&mut wallet, &request, period, PayOptions::default()).await;
        assert!(is_paid(&paid), "{paid:?}");
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
            assert_eq!(kept(&shop, "pr/").await.len(), usize::from(by_hand));
        }
        let shown = shop.payee_activity().await.unwrap()[0].periods[0].clone();
        assert!(shown.paid);
        assert_eq!((shown.credited, shown.record_unread), (noted, noted));
        if by_hand {
            credited_by_hand(&mut shop, &shown.record).await;
            assert!(kept(&shop, "pr/").await.is_empty());
        } else if !noted {
            let held = shop.app().shared_record(&shown.record).await.unwrap();
            let held = held.unwrap();
            let value = held.content.value().unwrap();
            let period = ActivityRecord::read(value, &w.alice_id(), ActivitySide::Payee).unwrap();
            assert!(period.proof.is_some());
        }
    }
}

#[tokio::test]
async fn test_not_here_after_loss_own_old_payment_found_paid_writes_no_record() {
    // Its record moved before the loss, and only the restored wallet knows of the payment. One
    // of a day ago can't have moved: its record is written again.
    for (after_ms, moved) in [(MOVED_AFTER_MS + 2 * DAY_MS, true), (DAY_MS, false)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (request, attempt) = handed_off_with(&w, &mut wallet, &mut shop, undated()).await;
        let record = as_listed(&wallet, &request).await.record;
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        w.clock.advance_ms(after_ms);
        let next = declare_loss(&w);
        w.rail.settle(&attempt, true);
        let mut wallet = restored(&w, &backup).await;
        follow_loss(&mut wallet).await;
        wallet.resume_payments().await.unwrap();
        let payment = wallet.payments().await.unwrap().remove(0);
        assert_eq!(payment.stage, Stage::Finished);
        assert!(payment.paid_by_method);
        assert_eq!(next.record(&record).is_none(), moved);
        assert_eq!(executions(&w), 1);
        let again = pay(&mut wallet, &request, PayOptions::default()).await;
        // Without a record the wallet has no request to pay.
        let expected = if moved {
            Refusal::NotFound
        } else {
            Refusal::AlreadyPaid
        };
        assert_eq!(again.unwrap_err().refusal(), Some(&expected));
    }
}
