//! What the payer is shown of a one-time request, or of a Billing Period, that this app paid,
//! or tried to pay and failed, before and after a restore: the list and the preview of a
//! payment agree, and neither waits for the claim, which no backup holds (Paykit spec 7.1, No
//! new attempt once paid; 7.2, "What a restore loses").

use std::sync::Arc;

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AttemptId, HeldForUserReason, PayOptions, PayOutcome, Paykit, PaymentDoubt, Rail, Refusal,
    RequestRef, RequestStatus, ShownDestination, UserConfirmed,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_core::claims::ClaimStatus;

use crate::allowance_executor::ForgetfulStore;
use crate::common::{draft, request_from, store, World};
use crate::finish_reconcile::{finish_after_refusals, restore_on};
use crate::hold_confirmation::reload;
use crate::local_state::held_json;
use crate::period_payments::{
    by_policy, by_user, january, monthly, natural_target, pays_february, period_natural,
    period_record, request_record, subscribed_to,
};

/// What is paid: a one-time request, or the first Billing Period of a subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Asked {
    Once,
    Period,
    /// The Billing Period, paid automatically (Paykit spec 8.2).
    PeriodByPolicy,
}

const BOTH: [Asked; 2] = [Asked::Once, Asked::Period];

impl Asked {
    /// The request `wallet` received, and accepted for a subscription.
    pub(crate) async fn request(
        self,
        w: &World,
        shop: &mut Paykit,
        wallet: &mut Paykit,
    ) -> RequestRef {
        if self != Self::Once {
            return subscribed_to(w, shop, wallet, monthly()).await.0;
        }
        let request = request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        request
    }

    pub(crate) async fn pay(
        self,
        app: &mut Paykit,
        request: &RequestRef,
        options: PayOptions,
    ) -> paykit_sdk::Result<PayOutcome> {
        match self {
            Self::Once => app.pay_request(request, options).await.outcome,
            Self::Period => by_user(app, request, january(), options).await,
            Self::PeriodByPolicy => by_policy(app, request, january()).await,
        }
    }

    pub(crate) async fn preview(
        self,
        app: &mut Paykit,
        request: &RequestRef,
        options: PayOptions,
    ) -> paykit_sdk::Result<Vec<ShownDestination>> {
        match self {
            Self::Once => app.request_destination_preview(request, options).await,
            Self::Period | Self::PeriodByPolicy => {
                app.period_destination_preview(request, &january(), options)
                    .await
            }
        }
    }

    /// The request's status in the list; for the Billing Period, the one its view stands for,
    /// `Open` also where the list has none.
    pub(crate) async fn listed(self, app: &Paykit, request: &RequestRef) -> RequestStatus {
        let list = app.requests().await.unwrap();
        let view = list.iter().find(|view| view.request == *request).unwrap();
        if self == Self::Once {
            return view.status.clone();
        }
        let mut periods = view.periods.iter();
        match periods.find(|period| period.billing_period == january()) {
            Some(period) if period.being_paid_here => {
                assert!(period.may_be_paid && !period.paid, "{period:?}");
                RequestStatus::BeingPaidHere
            }
            Some(period) if period.paid => {
                assert!(!period.may_be_paid, "{period:?}");
                RequestStatus::Paid
            }
            Some(period) if period.may_be_paid => RequestStatus::MayBePaid,
            _ => RequestStatus::Open,
        }
    }
}

fn already_paid<T: std::fmt::Debug>(outcome: paykit_sdk::Result<T>) {
    let refused = outcome.unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
}

/// The doubt `outcome` is refused with, which the user can confirm.
fn doubt<T: std::fmt::Debug>(outcome: paykit_sdk::Result<T>) -> PaymentDoubt {
    let refused = outcome.unwrap_err();
    match refused.refusal() {
        Some(Refusal::MayBePaid {
            doubt: Some(doubt), ..
        }) => (**doubt).clone(),
        other => panic!("{other:?}"),
    }
}

/// The method's history doesn't survive a restore of the paying device.
pub(crate) fn history_lost_with_the_device(w: &World) {
    let mut declaration = Rail::declaration(&*w.rail);
    declaration.history_survives_restore = false;
    w.rail.set_declaration(declaration);
}

/// `asked` paid by a call that gave no answer, whose attempt the feed has shown.
async fn handed_off(
    w: &World,
    asked: Asked,
    storage: Arc<dyn StateStore>,
) -> (Paykit, RequestRef, AttemptId) {
    let mut wallet = w.wallet_on("wallet", storage).await;
    let mut shop = w.shop().await;
    let request = asked.request(w, &mut shop, &mut wallet).await;
    w.rail.next(Behaviour::Hang);
    let first = asked.pay(&mut wallet, &request, PayOptions::default());
    let first = first.await.unwrap().attempt_id();
    wallet.receive(None).await.unwrap();
    (wallet, request, first)
}

/// The method's history shows `first` running, and then ended as failed.
async fn runs_and_fails(w: &World, wallet: &mut Paykit, first: AttemptId) {
    let running = wallet.resume_payments().await.unwrap().remove(0);
    assert!(matches!(running, PayOutcome::Pending { .. }), "{running:?}");
    w.rail.settle(&first, false);
    let ended = wallet.resume_payments().await.unwrap().remove(0);
    assert!(
        matches!(&ended, PayOutcome::Failed { attempt_id, .. } if *attempt_id == first),
        "{ended:?}"
    );
    let facts = held_json(wallet, &format!("jf/{}", first.to_text())).await;
    assert!(!facts["d"]["running_seen"].is_null(), "{facts}");
}

#[tokio::test]
async fn test_status_after_restore_payment_with_its_proof_listed_paid() {
    // The payment was made and journaled with its proof, and its outcome couldn't be written.
    // The restored store holds no view of the claim, whose open attempt came before the
    // backup's place in the feed, and the record holds no proof: the journal alone shows it.
    for asked in [Asked::Once, Asked::Period, Asked::PeriodByPolicy] {
        for in_place in [true, false] {
            let w = World::new();
            let storage: Arc<dyn StateStore> = store();
            let (mut wallet, request, first) = handed_off(&w, asked, Arc::clone(&storage)).await;
            let obligation = wallet.payments().await.unwrap()[0].obligation;
            w.rail.settle(&first, true);
            w.router.remove(w.alice.origin());
            let made = wallet.resume_payments().await.unwrap().remove(0);
            assert!(
                matches!(made, PayOutcome::PaidOutcomeUnwritten { .. }),
                "{made:?}"
            );
            w.router.add_dispatch(w.alice.origin(), w.alice.dispatch());
            let backup = wallet.backup().await.unwrap();
            drop(wallet);

            let storage = if in_place { storage } else { store() };
            let mut wallet = restore_on(&w, &backup, storage).await;
            wallet.receive(None).await.unwrap();
            assert!(wallet
                .app()
                .claim_evidence(&obligation)
                .await
                .unwrap()
                .is_none());
            let case = format!("{asked:?} in place {in_place}");
            assert_eq!(
                asked.listed(&wallet, &request).await,
                RequestStatus::Paid,
                "{case}"
            );
            finish_after_refusals(&w, &mut wallet).await;
            already_paid(
                asked
                    .preview(&mut wallet, &request, PayOptions::default())
                    .await,
            );
            already_paid(
                asked
                    .pay(&mut wallet, &request, PayOptions::default())
                    .await,
            );
            assert_eq!(w.rail.all_pay_calls().len(), 1, "{case}");
        }
    }
}

#[tokio::test]
async fn test_status_after_restore_payment_with_its_proof_paid_though_cancelled_since() {
    // The payee cancels the request while the outcome isn't written: the payment made counts,
    // as over a claim shown SETTLED (Paykit spec 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = Asked::Once.request(&w, &mut shop, &mut wallet).await;
    w.rail.next(Behaviour::Hang);
    let first = Asked::Once.pay(&mut wallet, &request, PayOptions::default());
    let first = first.await.unwrap().attempt_id();
    w.rail.settle(&first, true);
    w.router.remove(w.alice.origin());
    let made = wallet.resume_payments().await.unwrap().remove(0);
    assert!(
        matches!(made, PayOutcome::PaidOutcomeUnwritten { .. }),
        "{made:?}"
    );
    w.router.add_dispatch(w.alice.origin(), w.alice.dispatch());
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let sent = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&sent, None).await.unwrap();

    let mut wallet = restore_on(&w, &backup, store()).await;
    wallet.receive(None).await.unwrap();
    let record = wallet.request(&request).await.unwrap().record;
    let held = wallet.app().shared_record(&record).await.unwrap().unwrap();
    let held: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(!held["cancellation"].is_null(), "{held}");
    assert_eq!(
        Asked::Once.listed(&wallet, &request).await,
        RequestStatus::Paid
    );
}

#[tokio::test]
async fn test_status_after_restore_payment_in_doubt_not_listed_paid() {
    // The same payment before the method said anything of it: no proof, so it may be paid.
    for asked in BOTH {
        let w = World::new();
        history_lost_with_the_device(&w);
        let (mut wallet, request, _) = handed_off(&w, asked, store()).await;
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        let mut wallet = restore_on(&w, &backup, store()).await;
        wallet.receive(None).await.unwrap();
        assert_eq!(
            asked.listed(&wallet, &request).await,
            RequestStatus::MayBePaid
        );
    }
}

#[tokio::test]
async fn test_status_payment_outcome_to_write_still_being_paid_here() {
    // On the installation that made it, a payment whose outcome isn't written yet is still its
    // payment in progress: the next resume writes the outcome.
    for asked in BOTH {
        let w = World::new();
        let (mut wallet, request, first) = handed_off(&w, asked, store()).await;
        w.rail.settle(&first, true);
        w.router.remove(w.alice.origin());
        wallet.resume_payments().await.unwrap();
        w.router.add_dispatch(w.alice.origin(), w.alice.dispatch());
        assert_eq!(
            asked.listed(&wallet, &request).await,
            RequestStatus::BeingPaidHere
        );
        wallet.resume_payments().await.unwrap();
        assert_eq!(asked.listed(&wallet, &request).await, RequestStatus::Paid);
    }
}

#[tokio::test]
async fn test_status_running_payment_being_paid_here_until_it_is_paid() {
    // A slow payment is this app's payment in progress, not a doubt: before the method says
    // anything of it, once the app was closed and opened again, and while the method shows it
    // running.
    for asked in [Asked::Once, Asked::Period, Asked::PeriodByPolicy] {
        let w = World::new();
        let storage: Arc<dyn StateStore> = store();
        let (wallet, request, first) = handed_off(&w, asked, Arc::clone(&storage)).await;
        let being_paid = RequestStatus::BeingPaidHere;
        assert_eq!(asked.listed(&wallet, &request).await, being_paid);
        let mut wallet = reload(&w, wallet, storage).await;
        assert_eq!(asked.listed(&wallet, &request).await, being_paid);
        let running = wallet.resume_payments().await.unwrap().remove(0);
        assert!(matches!(running, PayOutcome::Pending { .. }), "{running:?}");
        assert_eq!(asked.listed(&wallet, &request).await, being_paid);
        w.rail.settle(&first, true);
        wallet.resume_payments().await.unwrap();
        assert_eq!(asked.listed(&wallet, &request).await, RequestStatus::Paid);
    }
}

/// The payer's record of the one-time `request`.
fn record_of(request: &RequestRef) -> pubky_dispatch_client::app::RecordTarget {
    use paykit_lib::collections::Collection;
    pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(
            Collection::PayerActivity.name(),
            Collection::PayerActivity.fixed_policy(),
        ),
        &paykit_lib::derive::natural_key::request_record(&request.payee, &request.request_hash),
    )
}

/// The one-time request `wallet` received, with its record as it is before any payment.
async fn unpaid_request(w: &World, wallet: &mut Paykit) -> (RequestRef, Vec<u8>) {
    let mut shop = w.shop().await;
    let request = Asked::Once.request(w, &mut shop, wallet).await;
    let record = wallet.request(&request).await.unwrap().record;
    let held = wallet.app().shared_record(&record).await.unwrap().unwrap();
    (request, held.content.value().unwrap().to_vec())
}

#[tokio::test]
async fn test_status_after_restore_claim_seen_settled_listed_paid() {
    // Another own app paid the request, a faulty one wrote the record back without the proof,
    // and this one read the claim SETTLED before it would pay. After a restore no view of the
    // claim is kept, and no journal entry here is of the payment: the mark of the settled
    // claim shows it (Paykit spec 7.2, Kept proofs).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, unpaid) = unpaid_request(&w, &mut wallet).await;
    let mut phone = w.wallet("phone").await;
    phone.receive(None).await.unwrap();
    let paid = Asked::Once.pay(&mut phone, &request, PayOptions::default());
    assert!(matches!(paid.await.unwrap(), PayOutcome::Paid { .. }));
    let obligation = phone.payments().await.unwrap()[0].obligation;
    wallet.receive(None).await.unwrap();
    crate::allowances::write_record(&mut wallet, &record_of(&request), Some(&unpaid)).await;
    let again = Asked::Once.pay(&mut wallet, &request, PayOptions::default());
    already_paid(again.await);
    let mark = format!("so/{}", pubky_dispatch_core::enc::b64(&obligation));
    assert!(crate::paid_after_failure::holds(&wallet, &mark).await);
    let backup = wallet.backup().await.unwrap();
    drop(wallet);

    let mut wallet = restore_on(&w, &backup, store()).await;
    wallet.receive(None).await.unwrap();
    let claim = wallet.app().claim_evidence(&obligation).await.unwrap();
    assert!(claim.is_none());
    assert_eq!(
        Asked::Once.listed(&wallet, &request).await,
        RequestStatus::Paid
    );
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_status_failed_attempt_seen_paid_listed_paid() {
    // Another own app reported its attempt failed, and the method this app asks before a new
    // payment shows it made. No journal entry here is of it and its claim isn't settled: the
    // sighting kept shows the request paid (Paykit spec 7.1, No new attempt once paid).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = unpaid_request(&w, &mut wallet).await;
    let mut phone = w.wallet("phone").await;
    phone.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    let failed = Asked::Once.pay(&mut phone, &request, PayOptions::default());
    let failed = failed.await.unwrap().attempt_id();
    wallet.receive(None).await.unwrap();
    assert_eq!(
        Asked::Once.listed(&wallet, &request).await,
        RequestStatus::MayBePaid
    );
    w.rail.complete_after_failure(&failed);
    already_paid(
        Asked::Once
            .pay(&mut wallet, &request, PayOptions::default())
            .await,
    );
    assert_eq!(
        Asked::Once.listed(&wallet, &request).await,
        RequestStatus::Paid
    );
    already_paid(
        Asked::Once
            .preview(&mut wallet, &request, PayOptions::default())
            .await,
    );
}

/// What the list, the preview and a payment say of a request whose earlier attempt failed.
/// `None` where nothing is in doubt: the preview shows the destination with nothing to
/// confirm, and the payment goes. Otherwise the doubt both refuse with.
async fn agreed(asked: Asked, app: &mut Paykit, request: &RequestRef) -> Option<PaymentDoubt> {
    let listed = asked.listed(app, request).await;
    let shown = asked.preview(app, request, PayOptions::default()).await;
    if listed == RequestStatus::Open {
        let shown = shown.unwrap();
        assert!(shown[0].confirmations.is_empty(), "{shown:?}");
        let paid = asked
            .pay(app, request, PayOptions::default())
            .await
            .unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        return None;
    }
    assert_eq!(listed, RequestStatus::MayBePaid);
    let shown = doubt(shown);
    let refused = doubt(asked.pay(app, request, PayOptions::default()).await);
    assert_eq!(shown, refused);
    Some(shown)
}

/// `wallet`'s backup restored, over its own store or on another device, and reconciled.
async fn restored(
    w: &World,
    mut wallet: Paykit,
    storage: Arc<dyn StateStore>,
    in_place: bool,
) -> Paykit {
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let storage = if in_place { storage } else { store() };
    let mut wallet = restore_on(w, &backup, storage).await;
    finish_after_refusals(w, &mut wallet).await;
    wallet
}

/// Whether a restore comes between the failure and what is shown of it, over the
/// installation's own store or on another device.
const RESTORES: [Option<bool>; 3] = [None, Some(true), Some(false)];

#[tokio::test]
async fn test_status_running_payment_its_history_shows_failed_open_again() {
    // The payment took longer than the call, so the method's history showed it running, and
    // then failed. The history settled it, before a restore as well, which brings nothing new
    // about it: trying again asks the user nothing, whether the history survives the restore
    // or is lost with the device and lists nothing. The payment itself still asks the method.
    for asked in BOTH {
        for restore in RESTORES {
            for lost in [false, true] {
                let w = World::new();
                if lost {
                    history_lost_with_the_device(&w);
                }
                let storage: Arc<dyn StateStore> = store();
                let (mut wallet, request, first) =
                    handed_off(&w, asked, Arc::clone(&storage)).await;
                runs_and_fails(&w, &mut wallet, first).await;
                if let Some(in_place) = restore {
                    wallet = restored(&w, wallet, storage, in_place).await;
                    if lost {
                        w.rail.forget_history(&first);
                    }
                }
                let lookups = w.rail.lookups_asked(&first);
                let doubt = agreed(asked, &mut wallet, &request).await;
                assert_eq!(doubt, None, "{asked:?} {restore:?} lost {lost}");
                assert!(w.rail.lookups_asked(&first) > lookups);
            }
        }
    }
}

#[tokio::test]
async fn test_status_after_restore_of_a_backup_from_before_the_failure_doubted() {
    // The backup was made while the history showed the payment running, and the installation
    // it is of saw it fail afterwards. The restored one can't know that, and its history lists
    // nothing: list, preview and payment hold the doubt.
    for asked in BOTH {
        let w = World::new();
        history_lost_with_the_device(&w);
        let (mut wallet, request, first) = handed_off(&w, asked, store()).await;
        wallet.resume_payments().await.unwrap();
        let backup = wallet.backup().await.unwrap();
        w.rail.settle(&first, false);
        let ended = wallet.resume_payments().await.unwrap().remove(0);
        assert!(matches!(ended, PayOutcome::Failed { .. }), "{ended:?}");
        drop(wallet);
        w.rail.forget_history(&first);
        let mut wallet = restore_on(&w, &backup, store()).await;
        finish_after_refusals(&w, &mut wallet).await;
        let shown = agreed(asked, &mut wallet, &request).await.unwrap();
        assert_eq!(shown.pending_at_method, [first], "{asked:?}");
    }
}

#[tokio::test]
async fn test_status_running_payment_marked_failed_by_the_user_doubted() {
    // Only the user said the payment the method showed running failed, which settles nothing:
    // list, preview and payment hold the same doubt, before and after a restore, with a
    // history that lists nothing after it. No automatic payment goes, and the user can
    // confirm the doubt shown and pay.
    for asked in BOTH {
        for restore in RESTORES {
            let w = World::new();
            history_lost_with_the_device(&w);
            let storage: Arc<dyn StateStore> = store();
            let (mut wallet, request, first) = handed_off(&w, asked, Arc::clone(&storage)).await;
            wallet.resume_payments().await.unwrap();
            crate::paid_after_failure::user_resolved_failed(&mut wallet, first).await;
            if let Some(in_place) = restore {
                wallet = restored(&w, wallet, storage, in_place).await;
                w.rail.forget_history(&first);
            }
            let shown = agreed(asked, &mut wallet, &request).await.unwrap();
            assert_eq!(shown.pending_at_method, [first], "{asked:?} {restore:?}");
            if asked == Asked::Once {
                let options = PayOptions::default();
                let automatic = wallet.pay_request_automatically(&request, options).await;
                doubt(automatic.outcome);
            }
            let confirmed = PayOptions::default().with_may_be_paid_confirmed(shown);
            let shown = asked.preview(&mut wallet, &request, confirmed.clone());
            assert_eq!(shown.await.unwrap().len(), 1);
            let paid = asked.pay(&mut wallet, &request, confirmed).await.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
            assert_eq!(asked.listed(&wallet, &request).await, RequestStatus::Paid);
        }
    }
}

#[tokio::test]
async fn test_status_users_failure_settled_by_the_history_since() {
    // The user marked the running payment failed, and later the history shows it failed too:
    // that settles it, as for a failure the method reported first.
    let w = World::new();
    let (mut wallet, request, first) = handed_off(&w, Asked::Once, store()).await;
    wallet.resume_payments().await.unwrap();
    crate::paid_after_failure::user_resolved_failed(&mut wallet, first).await;
    w.rail.settle(&first, false);
    wallet.resume_payments().await.unwrap();
    assert_eq!(agreed(Asked::Once, &mut wallet, &request).await, None);
}

#[tokio::test]
async fn test_status_failure_the_method_takes_back_doubted_again() {
    // The history shows the payment running again after it showed it failed, or after the
    // method's own answer failed it: that failure isn't the last word, before and after a
    // restore, with a history that lists nothing after it.
    for hung in [true, false] {
        for restore in RESTORES {
            let w = World::new();
            history_lost_with_the_device(&w);
            let storage: Arc<dyn StateStore> = store();
            let (mut wallet, request, first) = if hung {
                let (mut wallet, request, first) =
                    handed_off(&w, Asked::Once, Arc::clone(&storage)).await;
                runs_and_fails(&w, &mut wallet, first).await;
                (wallet, request, first)
            } else {
                let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
                let (request, _) = unpaid_request(&w, &mut wallet).await;
                w.rail.next(Behaviour::Fail);
                let failed = Asked::Once.pay(&mut wallet, &request, PayOptions::default());
                let failed = failed.await.unwrap().attempt_id();
                (wallet, request, failed)
            };
            assert_eq!(
                Asked::Once.listed(&wallet, &request).await,
                RequestStatus::Open
            );
            w.rail.report_lookup_pending(&first);
            wallet.resume_payments().await.unwrap();
            if let Some(in_place) = restore {
                wallet = restored(&w, wallet, storage, in_place).await;
                w.rail.forget_history(&first);
            }
            let shown = agreed(Asked::Once, &mut wallet, &request).await.unwrap();
            assert_eq!(shown.pending_at_method, [first], "{hung} {restore:?}");
        }
    }
}

#[tokio::test]
async fn test_status_after_restore_settled_failure_the_method_shows_running_or_paid() {
    // The payment asks the method about the settled failure all the same: one it shows running,
    // or paid on a record that can't vouch for it after the restore, stops the payment, and
    // list and preview hold that doubt from then on.
    for paid in [false, true] {
        let w = World::new();
        history_lost_with_the_device(&w);
        let (mut wallet, request, first) = handed_off(&w, Asked::Once, store()).await;
        runs_and_fails(&w, &mut wallet, first).await;
        let mut wallet = restored(&w, wallet, store(), false).await;
        if paid {
            w.rail.complete_after_failure(&first);
        } else {
            w.rail.report_lookup_pending(&first);
        }
        let refused = Asked::Once.pay(&mut wallet, &request, PayOptions::default());
        assert_eq!(doubt(refused.await).pending_at_method, [first]);
        let shown = agreed(Asked::Once, &mut wallet, &request).await.unwrap();
        assert_eq!(shown.pending_at_method, [first]);
        assert_eq!(w.rail.all_pay_calls().len(), 1);
    }
}

#[tokio::test]
async fn test_status_plain_failure_open_again() {
    // A payment the method failed and never showed running leaves no doubt, before and after
    // a restore.
    for restore in RESTORES {
        let w = World::new();
        history_lost_with_the_device(&w);
        let storage: Arc<dyn StateStore> = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
        let (request, _) = unpaid_request(&w, &mut wallet).await;
        w.rail.next(Behaviour::Fail);
        let failed = Asked::Once.pay(&mut wallet, &request, PayOptions::default());
        let failed = failed.await.unwrap();
        assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
        if let Some(in_place) = restore {
            wallet = restored(&w, wallet, storage, in_place).await;
        }
        assert_eq!(agreed(Asked::Once, &mut wallet, &request).await, None);
    }
}

#[tokio::test]
async fn test_status_another_apps_failure_doubted_after_a_restore() {
    // Only the app that made a failed attempt answers for it, whatever this one's history says.
    for restore in RESTORES {
        let w = World::new();
        let storage: Arc<dyn StateStore> = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
        let (request, _) = unpaid_request(&w, &mut wallet).await;
        let mut phone = w.wallet("phone").await;
        phone.receive(None).await.unwrap();
        w.rail.next(Behaviour::Fail);
        let failed = Asked::Once.pay(&mut phone, &request, PayOptions::default());
        let failed = failed.await.unwrap().attempt_id();
        wallet.receive(None).await.unwrap();
        if let Some(in_place) = restore {
            wallet = restored(&w, wallet, storage, in_place).await;
        }
        let shown = agreed(Asked::Once, &mut wallet, &request).await.unwrap();
        assert_eq!(shown.other_app_failed, [failed], "{restore:?}");
    }
}

#[tokio::test]
async fn test_status_running_doubt_of_an_attempt_no_claim_lists() {
    // The doubt is of a finished attempt whose claim this app keeps no view of, as once the
    // claim is gone: list and preview hold it all the same.
    let w = World::new();
    let storage = Arc::new(ForgetfulStore::default());
    let (mut wallet, request, first) =
        handed_off(&w, Asked::Once, Arc::clone(&storage) as Arc<dyn StateStore>).await;
    wallet.resume_payments().await.unwrap();
    crate::paid_after_failure::user_resolved_failed(&mut wallet, first).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let claim = wallet.app().claim_evidence(&obligation).await.unwrap();
    assert_eq!(claim.unwrap().view.status, ClaimStatus::Free);
    storage.forget_claim(&obligation);
    let claim = wallet.app().claim_evidence(&obligation).await.unwrap();
    assert!(claim.is_none());
    assert_eq!(
        Asked::Once.listed(&wallet, &request).await,
        RequestStatus::MayBePaid
    );
    let options = PayOptions::default();
    let shown = Asked::Once.preview(&mut wallet, &request, options).await;
    assert_eq!(doubt(shown).pending_at_method, [first]);
}

#[tokio::test]
async fn test_status_running_doubt_of_an_attempt_no_entry_holds() {
    // The attempt came after the backup, and the method's history doesn't survive a restore, so
    // no entry holds it: the reconciliation found its payment running, and the user then ended
    // it as failed. It is in doubt while its claim lists it, and nothing reads the doubt once
    // it doesn't.
    let w = World::new();
    let declared = w.rail.declaration();
    w.rail
        .set_declaration(declared.with_history_survives_restore(false));
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = Asked::Once.request(&w, &mut shop, &mut wallet).await;
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let first = Asked::Once.pay(&mut wallet, &request, PayOptions::default());
    let first = first.await.unwrap().attempt_id();
    drop(wallet);

    let storage = Arc::new(ForgetfulStore::default());
    let mut wallet = restore_on(&w, &backup, Arc::clone(&storage) as Arc<dyn StateStore>).await;
    wallet.receive(None).await.unwrap();
    let report = crate::finish_reconcile::finished(&mut wallet).await;
    let obligation = report.doubtful[0].obligation;
    wallet
        .resolve_attempt(
            &obligation,
            first,
            paykit_sdk::Resolution::Failed,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    assert!(wallet.payments().await.unwrap().is_empty());
    let shown = agreed(Asked::Once, &mut wallet, &request).await.unwrap();
    assert_eq!(shown.pending_at_method, [first]);

    storage.forget_claim(&obligation);
    assert_eq!(
        Asked::Once.listed(&wallet, &request).await,
        RequestStatus::Open
    );
    // The preview asks the user nothing.
    let options = PayOptions::default();
    let shown = Asked::Once.preview(&mut wallet, &request, options).await;
    assert!(shown.unwrap()[0].confirmations.is_empty());
}

/// A wallet restored from a backup that holds an automatic payment whose batch never reached
/// the Dispatch, so no record lists its period and no claim shows it. The method shows it
/// running.
async fn period_no_record_lists(w: &World) -> (Paykit, RequestRef, paykit_sdk::PaymentView) {
    let asked = Asked::PeriodByPolicy;
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = asked.request(w, &mut shop, &mut wallet).await;
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        });
    let _ = asked
        .pay(&mut wallet, &request, PayOptions::default())
        .await;
    let payment = wallet.payments().await.unwrap().remove(0);
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    w.rail.report_lookup_pending(&payment.attempt_id);

    let mut wallet = restore_on(w, &backup, store()).await;
    finish_after_refusals(w, &mut wallet).await;
    let listed = asked.listed(&wallet, &request).await;
    assert_eq!(listed, RequestStatus::MayBePaid);
    (wallet, request, payment)
}

#[tokio::test]
async fn test_status_period_in_doubt_shown_though_no_record_listed_it() {
    // The user ends the payment as failed: only the finished journal entry then names the
    // period in doubt (Paykit spec 7.2, "What a restore loses").
    let w = World::new();
    let (mut wallet, request, payment) = period_no_record_lists(&w).await;
    crate::paid_after_failure::user_resolved_failed(&mut wallet, payment.attempt_id).await;
    let record = request_record(&w, &wallet, &request).await;
    assert!(record.attempted_periods.is_empty(), "{record:?}");
    let shown = agreed(Asked::PeriodByPolicy, &mut wallet, &request)
        .await
        .unwrap();
    assert_eq!(shown.pending_at_method, [payment.attempt_id]);
}

#[tokio::test]
async fn test_status_period_the_user_said_was_paid_shown_so_without_a_claim() {
    // The user says instead that it was paid: with no claim to settle, the finished journal
    // entry alone shows the period paid, and stops another payment of it (Paykit spec 7.2,
    // 7.3).
    let w = World::new();
    let asked = Asked::PeriodByPolicy;
    let (mut wallet, request, payment) = period_no_record_lists(&w).await;
    wallet
        .resolve_attempt(
            &payment.obligation,
            payment.attempt_id,
            paykit_sdk::Resolution::Done,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    let listed = asked.listed(&wallet, &request).await;
    assert_eq!(listed, RequestStatus::Paid);
    let options = PayOptions::default();
    already_paid(asked.pay(&mut wallet, &request, options.clone()).await);
    already_paid(Asked::Period.pay(&mut wallet, &request, options).await);
    assert_eq!(w.rail.all_pay_calls().len(), 0);
}

#[tokio::test]
async fn test_status_period_in_doubt_whose_record_does_not_read_shown() {
    // The user ended the period's payment as failed while the method still ran it, and the
    // next period's attempt dropped it from the subscription's record. Another own app then
    // wrote the period's record with a value that doesn't read, the only one a restore on
    // another device reads: this app's own state still shows it in doubt (Paykit spec 7.1,
    // 7.2, 8.2).
    let w = World::new();
    let asked = Asked::PeriodByPolicy;
    let (mut wallet, request, first) = handed_off(&w, asked, store()).await;
    wallet.resume_payments().await.unwrap();
    crate::paid_after_failure::user_resolved_failed(&mut wallet, first).await;
    pays_february(&w, &mut wallet, &request).await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut phone = w.wallet("phone").await;
    phone.receive(None).await.unwrap();
    let target = natural_target(&period_natural(&request, january()));
    let unread = serde_json::to_vec(&serde_json::json!({ "v": 99 })).unwrap();
    phone.app_mut().read_record(&target).await.unwrap();
    crate::periods::writes_value(&mut phone, &target, &unread).await;

    let mut wallet = restore_on(&w, &backup, store()).await;
    finish_after_refusals(&w, &mut wallet).await;
    let record = period_record(&w, &wallet, &request, january()).await;
    assert!(record.is_none(), "{record:?}");
    assert_eq!(
        asked.listed(&wallet, &request).await,
        RequestStatus::MayBePaid
    );
    // The record that doesn't read holds both (Paykit wire 5.3).
    let options = PayOptions::default;
    let preview = asked.preview(&mut wallet, &request, options()).await;
    let again = asked.pay(&mut wallet, &request, options()).await;
    for refused in [preview.unwrap_err(), again.unwrap_err()] {
        assert!(
            matches!(
                refused.refusal(),
                Some(Refusal::HeldForUser(HeldForUserReason::RecordUnreadable(_)))
            ),
            "{refused:?}"
        );
    }
    assert_eq!(w.rail.all_pay_calls().len(), 2);
}

/// The list shows the payment made, and the preview and the payment refuse another.
async fn says_paid(asked: Asked, wallet: &mut Paykit, request: &RequestRef) {
    let listed = asked.listed(wallet, request).await;
    let options = PayOptions::default;
    let shown = asked.preview(wallet, request, options()).await;
    let again = asked.pay(wallet, request, options()).await;
    let refused = |refusal: Option<&Refusal>| refusal == Some(&Refusal::AlreadyPaid);
    assert!(
        listed == RequestStatus::Paid
            && refused(shown.as_ref().err().and_then(|e| e.refusal()))
            && refused(again.as_ref().err().and_then(|e| e.refusal())),
        "{asked:?}: listed {listed:?}, preview {shown:?}, payment {again:?}"
    );
}

#[tokio::test]
async fn test_status_finished_payment_of_a_lost_claim_paid() {
    // The payment outlived a provider loss, and its record lost the proof to another write
    // since. Where the wallet still held its claim, the recovery took it to the new service
    // and the outcome settled it there. Where it held none, no mark of a settled claim is
    // kept, and only the journal entry, finished with the method's proof, shows the payment:
    // it isn't made again, also where the method had shown it running before (Paykit spec 7.1,
    // No new attempt once paid).
    use crate::provider_loss::{declare_loss, follow_loss, kept_loss};
    for asked in [Asked::Once, Asked::Period, Asked::PeriodByPolicy] {
        for (claim_held, running_first) in [(true, true), (false, false), (false, true)] {
            let w = World::new();
            let storage = Arc::new(ForgetfulStore::default());
            let kept = Arc::clone(&storage) as Arc<dyn StateStore>;
            let (mut wallet, request, first) = handed_off(&w, asked, kept).await;
            if running_first {
                wallet.resume_payments().await.unwrap();
            }
            // The record as it is before the payment is made.
            let record = match asked {
                Asked::Once => record_of(&request),
                _ => natural_target(&period_natural(&request, january())),
            };
            let key = wallet.app().record_key(&record).unwrap();
            let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
            let unpaid = held.content.value().unwrap().to_vec();
            let obligation = wallet.payments().await.unwrap()[0].obligation;
            if !claim_held {
                storage.forget_claim(&obligation);
            }
            w.clock.advance_ms(60_000);
            declare_loss(&w);
            w.rail.settle(&first, true);
            follow_loss(&mut wallet).await;
            let payment = wallet.payments().await.unwrap().remove(0);
            assert_eq!(payment.stage, paykit_sdk::Stage::Finished);
            assert!(payment.paid_by_method && !payment.restored);
            let mark = format!("so/{}", pubky_dispatch_core::enc::b64(&obligation));
            let marked = crate::paid_after_failure::holds(&wallet, &mark).await;
            assert_eq!(marked, claim_held, "{asked:?}");
            crate::allowances::write_record(&mut wallet, &record, Some(&unpaid)).await;
            let loss = kept_loss(&wallet).await;
            wallet
                .confirm_not_paid_before_loss(&obligation, &loss, UserConfirmed::new())
                .await
                .unwrap();
            says_paid(asked, &mut wallet, &request).await;
            assert_eq!(w.rail.all_executions().len(), 1, "{asked:?}");
        }
    }
}

#[tokio::test]
async fn test_status_facts_of_another_obligation_are_a_corrupt_store() {
    // What is kept beside an attempt is of its journal entry's obligation. The list refuses
    // a store where it names another, rather than show that one paid or in doubt.
    let w = World::new();
    let (mut wallet, _, first) = handed_off(&w, Asked::Once, store()).await;
    wallet.resume_payments().await.unwrap();
    let key = format!("jf/{}", first.to_text());
    let mut facts = held_json(&wallet, &key).await;
    let another = pubky_dispatch_core::enc::b64(&[7; 32]);
    facts["d"]["running_seen"]["obligation"] = another.into();
    crate::local_state::put(&mut wallet, &key, &facts).await;
    let refused = wallet.requests().await.unwrap_err();
    assert!(crate::common::is_corrupt(&refused), "{refused:?}");
}
