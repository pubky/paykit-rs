//! What an app shows of a payment stays as it was when its record moves: every list, status,
//! receipt and detail, on both sides (Paykit spec 6.1, "A move changes nothing that an app
//! shows").

use std::sync::Arc;

use paykit_lib::bodies::{Body, PaymentDeadline, PaymentReceipt};
use paykit_lib::derive::natural_key;
use paykit_lib::records::{ActivityRecord, ActivitySide, StoredMessage};
use paykit_lib::{AttemptId, Label, PaymentEndpointPayload, PaymentReference};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    ActivityList, PayOptions, PayOutcome, PayeeActivity, PayeeStatus, Paykit, PaykitConfig,
    PaymentView, Rail, ReceiptsOf, ReceivedReceipt, Refusal, RequestDestination, RequestDraft,
    RequestRef, RequestStatus, RequestView, ShownProof, UnrequestedPayment,
};
use pubky_dispatch_client::app::RecordContent;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};
use pubky_dispatch_client::testing::TestSigner;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::DAY_MS;
use serde_json::{json, Value};

use super::format::{self, Kind, Side};
use super::losses::paying;
use super::mover::{Mover, MOVES_AFTER_MS};
use super::payee::{comes_to, credits, shown, Sale};
use super::payer::{renew_shop, restored};
use super::periods::{moves, proof_of, record};
use super::{
    by_hand, by_hand_over, day_0, idle, idle_at, payments, read, Folder, NoFolder, Sent, MONTH_MS,
};
use crate::allowance_executor::first_grant;
use crate::common::{
    asked, btc, draft, endpoint, finish_listing, inject_value_sealed_at, list_version,
    request_from, restore_with_unknown_cursor, store, FailingRecordReads, World,
};
use crate::credit_once::{paid_request, refused_as_credited_elsewhere, selling};
use crate::hold_confirmation::reload;
use crate::period_payments::{by_policy, january, monthly, period_natural, subscribed_to};
use crate::periods::period_proof_for_attempt;
use crate::provider_loss::{declare_loss, follow_loss};
use crate::restore::pauses_once_listed;

const ON: &str = "btc-lightning-bolt11";
const REUSABLE: &str = "btc-lightning-bolt12";

/// What the lists of an app show, and its details of some requests.
pub(crate) struct Shown {
    pub(super) requests: ActivityList<RequestView>,
    pub(super) payee_activity: ActivityList<PayeeActivity>,
    pub(super) receipts: ActivityList<ReceivedReceipt>,
    pub(super) payments: Vec<PaymentView>,
    /// The payee's own receipts, each by its record and its hash.
    pub(super) own_receipts: Vec<([u8; 32], [u8; 32])>,
    pub(super) details: Vec<Option<RequestView>>,
}

pub(crate) async fn all(app: &Paykit, requests: &[RequestRef]) -> Shown {
    let own = app.retained_payee_receipts().await.unwrap();
    let payments = app.payments().await.unwrap();
    // One payment on its own is shown as the list shows it.
    for payment in &payments {
        let found = app.payment(&payment.attempt_id).await.unwrap();
        assert_eq!(found.as_ref(), Some(payment));
    }
    let mut details = Vec::new();
    for request in requests {
        details.push(app.request(request).await.ok());
    }
    Shown {
        requests: app.requests().await.unwrap(),
        payee_activity: app.payee_activity().await.unwrap(),
        receipts: app.receipts(ReceiptsOf::All).await.unwrap(),
        payments,
        own_receipts: own.iter().map(|r| (r.record, r.receipt.hash())).collect(),
        details,
    }
}

impl Shown {
    /// Take the payments of a restored app as it showed them in `before`, but for the mark that
    /// a restore brought them back.
    pub(crate) fn payments_as_before(&mut self, before: &Self) {
        for (now, before) in self.payments.iter_mut().zip(&before.payments) {
            now.restored = before.restored;
        }
    }
}

/// The names of the members in which `$a` and `$b` differ, of those named.
macro_rules! differing {
    ($a:expr, $b:expr; $($member:ident)*) => {{
        let (a, b) = ($a, $b);
        let members = [$((stringify!($member), a.$member != b.$member)),*];
        let names = members.into_iter().filter(|(_, differs)| *differs);
        names.map(|(name, _)| name).collect::<Vec<_>>().join(", ")
    }};
}

/// The first entry of a list that `now` shows in another way than `before`, or in another place:
/// `list`, its place and the members `differs` names, and never a value.
fn entry<T: PartialEq>(
    list: &str,
    before: &[T],
    now: &[T],
    differs: impl Fn(&T, &T) -> String,
) -> Option<String> {
    let entries = || before.iter().zip(now).enumerate();
    if let Some((at, (a, b))) = entries().find(|(_, (a, b))| a != b) {
        return Some(format!("{list}, entry {at}: {}", differs(a, b)));
    }
    let (had, has) = (before.len(), now.len());
    (had != has).then(|| format!("{list}: {had} entries before, {has} now"))
}

fn of_a_request(a: &RequestView, b: &RequestView) -> String {
    differing!(a, b; request record amount payment_reference label proposal_expires_at_ms
        created_at_ms recurring recurrence destination per_period_endpoints
        acceptance_created_at_ms stop_reason stopped_by payment_deadline
        accepted_endpoint_identifiers conversion metadata status held divergent receipt allowance
        proof manual_only periods)
}

/// Where `now` shows anything else than `before`, if it does.
pub(crate) fn difference(before: &Shown, now: &Shown) -> Option<String> {
    let counts = |of: &Shown| {
        let (requests, activity) = (&of.requests, &of.payee_activity);
        let left_out = (requests.left_out, activity.left_out);
        (left_out, (requests.not_loaded, activity.not_loaded))
    };
    let (had, has) = (counts(before), counts(now));
    let counted = (had != has).then(|| format!("left out and not loaded: {had:?}, now {has:?}"));
    entry("requests", &before.requests, &now.requests, of_a_request)
        .or_else(|| {
            let (before, now) = (&before.payee_activity, &now.payee_activity);
            entry("payee_activity", before, now, |a, b| {
                differing!(a, b; record payer request_hash payment_reference destination amount
                    label attempt_id status divergent recurring recurrence per_period_endpoints
                    created_at_ms acceptance_created_at_ms stop_reason stopped_by
                    proposal_expires_at_ms payment_deadline accepted_endpoint_identifiers
                    conversion metadata periods)
            })
        })
        .or_else(|| {
            entry("receipts", &before.receipts, &now.receipts, |a, b| {
                differing!(a, b; record payee request_hash billing_period attempt_id msg_id
                    accepted_at_ms metadata payment_reference)
            })
        })
        .or_else(|| {
            entry("payments", &before.payments, &now.payments, |a, b| {
                differing!(a, b; attempt_id obligation payee request_hash billing_period allowance
                    amount endpoint_id stage commit_pending restored paid_by_method proof
                    never_started record_held paid receipt)
            })
        })
        .or_else(|| {
            let (before, now) = (&before.own_receipts, &now.own_receipts);
            entry("own receipts", before, now, |_, _| "record or hash".into())
        })
        .or_else(|| {
            entry("details", &before.details, &now.details, |a, b| {
                let both = a.as_ref().zip(b.as_ref());
                both.map_or("not found".into(), |(a, b)| of_a_request(a, b))
            })
        })
        .or(counted)
}

/// A request with `reference` and `metadata`, payable until tomorrow.
fn until_tomorrow(w: &World, reference: &str, metadata: Value) -> RequestDraft {
    let payload = PaymentEndpointPayload::new("lnbc1invoice").unwrap();
    let destination = RequestDestination::Endpoints([(endpoint(ON), payload)].into());
    let reference = PaymentReference::new(reference).unwrap();
    RequestDraft::new(btc("1"), reference, destination)
        .with_metadata(metadata.as_object().unwrap().clone())
        .with_proposal_expires_at_ms(w.clock.now_ms() + DAY_MS)
}

/// `shop` asks alice for a payment with `reference` and `metadata` until tomorrow, `wallet` pays
/// it, and the shop takes the proof.
async fn ordered(
    w: &World,
    shop: &mut Paykit,
    wallet: &mut Paykit,
    (reference, metadata, settlement): (&str, Value, [u8; 32]),
) -> RequestRef {
    let draft = until_tomorrow(w, reference, metadata);
    let request = request_from(shop, w.alice_id(), draft).await;
    read(wallet).await;
    w.rail.next(Behaviour::InSettlement(settlement));
    let paid = wallet.pay_request(&request, PayOptions::default()).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    read(shop).await;
    request
}

/// Two paid requests, a payment without a request and a paid Billing Period move, on the payer's
/// side and on the payee's. The app that has read the deletes, the same one once it let its copies
/// go and opened again, and each of them while the Homeserver doesn't answer show what they showed
/// before. An app on a new device, and one restored from the newest backup, say how much is missing,
/// show none of it as unpaid, and show it all once they were idle, the till's receipts included:
/// its backup has none of them.
#[tokio::test]
async fn test_history_shown_payments_stay_as_they_were() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    let kept = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&kept)).await;
    let mut phone = w.wallet("phone").await;
    let (monthly, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let paid = by_policy(&mut wallet, &monthly, january()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    let over_ms = w.clock.now_ms() + DAY_MS;
    // Of the same length, and each with metadata of its own.
    let first = ("order-1", json!({ "table": "4" }), [0x61; 32]);
    let once = ordered(&w, &mut shop, &mut wallet, first).await;
    let second = ("order-2", json!({ "table": "7" }), [0x62; 32]);
    let again = ordered(&w, &mut shop, &mut wallet, second).await;
    let apps = [wallet.app_id(), phone.app_id()];
    w.list_to_alice(&mut shop, &apps, list_version(1, 1)).await;
    read(&mut wallet).await;
    let gift = UnrequestedPayment::new(w.bob_id(), btc("0.0015"))
        .with_options(PayOptions::default().with_endpoint(endpoint(REUSABLE)));
    let gift = wallet.pay_without_request(gift).await.outcome.unwrap();
    read(&mut shop).await;

    let payer = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let payee = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let of_gift = natural_key::payer_payment_record(&w.alice_id(), &gift.attempt_id());
    let of =
        |request: &RequestRef| natural_key::request_record(&request.payee, &request.request_hash);
    let of_january = period_natural(&monthly, january());
    let mut paid = [
        (payer.key(&of(&once)), over_ms),
        (payer.key(&of(&again)), over_ms),
        (payer.key(&of_gift), 0),
        record(&payer, &monthly, january()),
    ];
    let subscription = payee.key(&of(&monthly));
    let mut credited = Vec::new();
    for sale in shop.payee_activity().await.unwrap().iter() {
        if sale.record != subscription {
            credited.push((sale.record, over_ms));
        }
    }
    assert_eq!(credited.len(), 3);
    // The first to move is one that the lists have before another.
    for listed in [&mut paid[..2], &mut credited[..]] {
        listed.sort_by_key(|(record, _)| pubky_dispatch_core::enc::b64(record));
    }
    credited.push((payee.key(&of_january), january().ends_at));
    for (record, _) in &credited {
        credits(&mut shop, record).await;
    }

    // The receipts come now, so that no later write dates the payer's records.
    for app in [&mut wallet, &mut phone, &mut shop, &mut till] {
        read(app).await;
    }
    w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
    let requests = [once, again, monthly];
    let mut before = Vec::new();
    for app in [&mut wallet, &mut phone, &mut shop, &mut till] {
        read(app).await;
        before.push(all(app, &requests).await);
    }
    for mover in [&payer, &payee] {
        mover.note(&of(&monthly), &[january()]);
    }
    // The first records to move. Until an app has read which they are, some may be missing.
    payer.run(&paid[..1]);
    payee.run(&credited[..1]);
    for (n, app) in [&mut wallet, &mut phone, &mut shop, &mut till]
        .into_iter()
        .enumerate()
    {
        read(app).await;
        let mut now = all(app, &requests).await;
        assert!(now.requests.not_loaded + now.payee_activity.not_loaded <= 1);
        now.requests.not_loaded = 0;
        now.payee_activity.not_loaded = 0;
        let changed = difference(&before[n], &now);
        assert!(changed.is_none(), "app {n}: {}", changed.unwrap());
        idle(&w, app).await;
        let changed = difference(&before[n], &all(app, &requests).await);
        assert!(changed.is_none(), "app {n}: {}", changed.unwrap());
    }
    payer.run(&paid[1..]);
    payee.run(&credited[1..]);
    let away = NoFolder::of(&w);
    away.says(Folder::Away);
    for round in ["copies over the deletes", "files not read", "copies gone"] {
        let apps = [&mut wallet, &mut phone, &mut shop, &mut till];
        for (n, app) in apps.into_iter().enumerate() {
            read(app).await;
            match round {
                "files not read" => idle_at(&*away, app).await,
                "copies gone" => {
                    idle(&w, app).await;
                    for (record, _) in paid.iter().chain(&credited) {
                        let held = app.app().shared_record(record).await.unwrap();
                        assert!(held.is_none(), "{round}, app {n}");
                    }
                }
                _ => {}
            }
            if round == "copies over the deletes" {
                let records = if n < 2 { &paid[1..] } else { &credited[1..] };
                for (record, _) in records {
                    let held = app.app().shared_record(record).await.unwrap().unwrap();
                    assert!(held.deleted && held.content.value().is_some(), "app {n}");
                }
            }
            let changed = difference(&before[n], &all(app, &requests).await);
            assert!(changed.is_none(), "{round}, app {n}: {}", changed.unwrap());
        }
    }
    let mut wallet = reload(&w, wallet, kept).await;
    let changed = difference(&before[0], &all(&wallet, &requests).await);
    assert!(changed.is_none(), "opened again: {}", changed.unwrap());

    let backups = [
        (&w.alice, wallet.backup().await.unwrap()),
        (&w.bob, shop.backup().await.unwrap()),
    ];
    let mut later = vec![
        (0, "a new wallet", w.wallet("later").await),
        (2, "a new till", w.join(&w.bob, "later", selling()).await),
    ];
    for (n, (signer, backup)) in [0, 2].into_iter().zip(&backups) {
        later.push((n, "a restored app", restored(&w, signer, backup).await));
    }
    for (n, which, mut app) in later {
        read(&mut app).await;
        let now = all(&app, &requests).await;
        let (requested, sold) = (&now.requests, &now.payee_activity);
        assert_eq!((requested.left_out, sold.left_out), (0, 0), "{which}");
        assert!(requested.not_loaded + sold.not_loaded > 0, "{which}");
        assert!(
            requested.iter().all(|one| one.request == monthly),
            "{which}"
        );
        assert!(sold.iter().all(|one| one.record == subscription), "{which}");
        let is_restored = which == "a restored app";
        assert!(now.own_receipts.is_empty(), "{which}");
        idle(&w, &mut app).await;
        let mut now = all(&app, &requests).await;
        // The payments made are those of the app that made them, and of its backup.
        if is_restored {
            now.payments_as_before(&before[n]);
        } else {
            assert!(now.payments.is_empty(), "{which}");
            now.payments.clone_from(&before[n].payments);
        }
        let changed = difference(&before[n], &now);
        assert!(changed.is_none(), "{which}: {}", changed.unwrap());
    }
}

/// An app paid a request under an Allowance, so not by hand, and shows it so too while it has read
/// that the record moved and the Homeserver doesn't answer.
#[tokio::test]
async fn test_history_shown_payment_of_an_allowance_stays_as_it_was() {
    let (w, mut wallet, mut shop, allowance) = Box::pin(first_grant()).await;
    let sent = draft("1", w.clock.now_ms());
    let request = request_from(&mut shop, wallet.identity(), sent).await;
    read(&mut wallet).await;
    let paid = Box::pin(wallet.pay_under_allowance(&request, &allowance)).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let record = mover.key(&natural);
    w.clock.advance_ms(MONTH_MS);
    read(&mut wallet).await;
    let before = all(&wallet, &[request]).await;
    assert!(!before.requests.iter().any(|one| one.manual_only));
    let away = NoFolder::of(&w);
    away.says(Folder::Away);
    mover.run(&[(record, 0)]);
    read(&mut wallet).await;
    let held = wallet.app().shared_record(&record).await.unwrap().unwrap();
    assert!(held.deleted && held.content.value().is_some());
    let mut now = all(&wallet, &[request]).await;
    // The first record to move: the app doesn't know yet which others did.
    now.requests.not_loaded = 0;
    let changed = difference(&before, &now);
    assert!(changed.is_none(), "{}", changed.unwrap());
}

/// A paid request comes again after its record moved, and opens a new record without the payment.
/// It is shown paid all the same, as before.
#[tokio::test]
async fn test_history_shown_paid_request_stays_paid_when_it_comes_again() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    read(&mut wallet).await;
    let before = all(&wallet, &[sent.request]).await;
    let record = sent.payer_record(&mover);
    mover.run(&[record]);
    idle(&w, &mut wallet).await;
    sent.comes_to(&w, &mut wallet).await;
    assert!(mover.holds(&record.0));
    assert!(!mover.has_proof(&record.0));
    let changed = difference(&before, &all(&wallet, &[sent.request]).await);
    assert!(changed.is_none(), "{}", changed.unwrap());
}

/// `plaintext` as a record of alice's stores it, sent by the app `app` of `by`, herself or bob.
fn stored(w: &World, by: &TestSigner, app: &str, plaintext: MessagePlaintext) -> StoredMessage {
    let keys = by.identity().app_keys(app);
    let cert = by.dispatch().app(&keys.app_id_bytes()).cert.unwrap();
    let from = by.identity().public();
    let received = from != w.alice_id();
    let to = if received { w.alice_id() } else { w.bob_id() };
    let accepted_ms = received.then(|| w.clock.now_ms());
    StoredMessage::new(from, cert.signed(), plaintext, accepted_ms, &to).unwrap()
}

/// The file of a moved payment has its proof and no receipt. The request's record comes back with
/// the receipt of another payment, whose proof no own app has: the request is shown with that
/// receipt, and not with the proof of the payment it isn't for. With the receipt of its own payment
/// it is.
#[tokio::test]
async fn test_history_shown_proof_is_the_one_its_receipt_is_for() {
    for its_own in [false, true] {
        let (w, _shop, mut wallet) = day_0().await;
        let sent = Sent::new(&w, "paid", None);
        sent.comes_to(&w, &mut wallet).await;
        by_hand(&w, &mut wallet, &sent.request).await.unwrap();
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let record = sent.payer_record(&mover);
        let paid = mover.value(&record.0).unwrap();
        let paid = ActivityRecord::read(&paid, &w.alice_id(), ActivitySide::Payer).unwrap();
        let signed = paid.proof.as_ref().unwrap();
        let Body::PaymentProof(proof) = signed.body() else {
            panic!("{signed:?}");
        };
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[record]);
        idle(&w, &mut wallet).await;
        let shown = wallet.request(&sent.request).await.unwrap();
        assert_eq!(shown.proof.unwrap().members(), &proof.proof);

        let (attempt_id, hash) = match its_own {
            true => (proof.attempt_id, signed.hash()),
            false => (AttemptId::from_bytes([7; 16]), [7; 32]),
        };
        let receipt = PaymentReceipt {
            attempt_id,
            billing_period: None,
            metadata: None,
            payment_reference: None,
        };
        let (kind, body) = ("paykit.payment_receipt", receipt.to_body(2).unwrap());
        let refs = vec![hash, sent.request.request_hash];
        let receipt = w.sign_as(&w.bob, "shop", &w.alice, kind, refs, body);
        let mut now = ActivityRecord::new(ActivitySide::Payer, w.bob_id());
        now.request.clone_from(&paid.request);
        now.receipt = Some(stored(&w, &w.bob, "shop", receipt));
        let target = Side::Payer.record(&sent.natural_key());
        mover.overwrite(&target, &now.to_json().unwrap());
        read(&mut wallet).await;
        let shown = wallet.request(&sent.request).await.unwrap();
        assert_eq!(shown.receipt.unwrap().attempt_id, attempt_id);
        let members = shown.proof.as_ref().map(ShownProof::members);
        assert_eq!(members, its_own.then_some(&proof.proof));
    }
}

/// An own app writes a proof that names no Billing Period into a subscription's record. The
/// subscription is shown without it: its payments are those of its periods.
#[tokio::test]
async fn test_history_shown_subscription_has_no_proof_of_its_own() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let subscribed = subscribed_to(&w, &mut shop, &mut wallet, monthly());
    let (monthly, _) = Box::pin(subscribed).await;
    let mut body = Box::pin(period_proof_for_attempt(
        &w,
        shop.app_id(),
        january(),
        AttemptId::from_bytes([9; 16]),
    ))
    .await;
    body.remove("billing_period").unwrap();
    let kind = "paykit.payment_proof";
    let refs = vec![monthly.request_hash];
    let proof = w.sign_as(&w.alice, "wallet", &w.bob, kind, refs, body);
    let other = Mover::join(&w, &w.alice, "other", Side::Payer, &wallet);
    let natural = natural_key::request_record(&monthly.payee, &monthly.request_hash);
    let value = other.value(&other.key(&natural)).unwrap();
    let mut value = ActivityRecord::read(&value, &w.alice_id(), ActivitySide::Payer).unwrap();
    value.proof = Some(stored(&w, &w.alice, "wallet", proof));
    other.overwrite(&Side::Payer.record(&natural), &value.to_json().unwrap());
    read(&mut wallet).await;
    let held = wallet.app().shared_record(&other.key(&natural)).await;
    let held = held.unwrap().unwrap();
    assert!(!held.not_taken && !held.flagged);
    assert!(other.has_proof(&held.key));
    let shown = wallet.request(&monthly).await.unwrap();
    assert!(shown.recurring && shown.proof.is_none(), "{shown:?}");
}

/// A wallet has read the file of a payment. The request comes again more than a year on, when the
/// service has forgotten the claim too, and the Homeserver doesn't answer: what the device keeps of
/// the file has the proof, so nobody pays it again.
#[tokio::test]
async fn test_history_payment_the_device_shows_is_not_made_again() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[sent.payer_record(&mover)]);
    w.clock.advance_ms(400 * DAY_MS);
    renew_shop(&w);
    let kept = store();
    let mut later = w.wallet_on("later", Arc::clone(&kept)).await;
    idle(&w, &mut later).await;
    let mut later = reload(&w, later, kept).await;
    let away = NoFolder::of(&w);
    away.says(Folder::Away);
    sent.comes_to(&w, &mut later).await;
    let options = PayOptions::default();
    let again = by_hand_over(&*away, &mut later, &sent.request, options).await;
    assert_eq!(again, Err(Refusal::AlreadyPaid));
}

/// The payer's proof and one of a second payment come after the record of a credited payment moved.
/// The payment is shown credited as before, not as one to credit by hand.
#[tokio::test]
async fn test_history_shown_credited_payment_stays_credited_with_a_late_proof() {
    let (w, mut shop, _wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    let record = sale.record(&mover);
    let proofs = [sale.paid(&w, &shop, 1).await, sale.paid(&w, &shop, 2).await];
    comes_to(&w, &mut shop, &proofs[0]).await;
    credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    read(&mut shop).await;
    let before = all(&shop, &[]).await;
    assert_eq!(shown(&shop).await[&record.0], PayeeStatus::Receipted);
    mover.run(&[record]);
    idle(&w, &mut shop).await;
    for proof in &proofs {
        comes_to(&w, &mut shop, proof).await;
        let changed = difference(&before, &all(&shop, &[]).await);
        assert!(changed.is_none(), "{}", changed.unwrap());
    }
}

/// So is a Billing Period, whose request the shop still has, also before the shop has looked the
/// late proof up, and where the request's record doesn't note the period.
#[tokio::test]
async fn test_history_shown_credited_period_stays_credited_with_a_late_proof() {
    for is_noted in [true, false] {
        credited_period_stays(is_noted).await;
    }
}

async fn credited_period_stays(is_noted: bool) {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let proof = proof_of(&w, &mut shop, &request, &sale, january()).await;
    comes_to(&w, &mut shop, &proof).await;
    let moving = record(&mover, &request, january());
    credits(&mut shop, &moving.0).await;
    w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
    read(&mut shop).await;
    let before = all(&shop, &[]).await;
    assert!(before.payee_activity[0].periods[0].credited);
    if is_noted {
        moves(&mover, &request, january());
    } else {
        mover.run(&[moving]);
    }
    idle(&w, &mut shop).await;
    let attempt = AttemptId::from_bytes([9; 16]);
    let body = period_proof_for_attempt(&w, shop.app_id(), january(), attempt).await;
    let refs = vec![request.request_hash];
    let kind = "paykit.payment_proof";
    let late = w.sign_as(&w.alice, "wallet", &w.bob, kind, refs, body);
    for proof in [&proof, &late] {
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], proof);
        read(&mut shop).await;
        let changed = difference(&before, &all(&shop, &[]).await);
        assert!(changed.is_none(), "{}", changed.unwrap());
        idle(&w, &mut shop).await;
        let changed = difference(&before, &all(&shop, &[]).await);
        assert!(changed.is_none(), "once idle: {}", changed.unwrap());
    }
}

/// An app that was off while payments were made and moved reads their deletes alone. It counts each
/// as a payment to load, and as none that it can't show. That is what a delete is which no index
/// explains.
#[tokio::test]
async fn test_history_shown_lists_count_the_deletes_of_moved_payments() {
    let (w, _shop, mut wallet) = day_0().await;
    let fault = Arc::new(FaultStore::new(store(), Fault::None));
    let on = Arc::clone(&fault) as Arc<dyn StateStore>;
    let mut phone = w.wallet_on("phone", on).await;
    read(&mut phone).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let mut records = Vec::new();
    for reference in ["first", "second", "deleted"] {
        let sent = Sent::new(&w, reference, None);
        sent.comes_to(&w, &mut wallet).await;
        by_hand(&w, &mut wallet, &sent.request).await.unwrap();
        records.push(sent.payer_record(&mover));
    }
    w.clock.advance_ms(MONTH_MS);
    mover.run(&records[..2]);
    let (deleted, _) = records[2];
    let version = mover.version(&deleted);
    mover.delete_if(&deleted, version, Vec::new()).unwrap();
    for file in mover.files_of(&mover.root().unwrap(), &records[0].0) {
        mover.lose(Kind::Records, &file);
    }
    idle(&w, &mut phone).await;
    for (record, _) in &records {
        let held = phone.app().shared_record(record).await.unwrap().unwrap();
        assert_eq!(held.content, RecordContent::Deleted);
    }
    let requests = phone.requests().await.unwrap();
    assert!(requests.is_empty());
    assert_eq!((requests.left_out, requests.not_loaded), (1, 2));

    // After a failed save nobody can say which of them moved, and the list still shows.
    let open = Sent::new(&w, "open", None);
    open.comes_to(&w, &mut phone).await;
    fault.fail_put_once(b"");
    assert!(phone.reject_request(&open.request, None).await.is_err());
    let requests = phone.requests().await.unwrap();
    assert_eq!((requests.len(), requests.left_out), (1, 3));
}

/// An app that has none of the moved records says that some are missing, and shows none of them as
/// unpaid. A file that can't be read leaves it so.
#[tokio::test]
async fn test_history_shown_lists_count_what_the_device_hasnt() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().not_loaded, 0);
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    let record = sent.payer_record(&mover);
    mover.run(&[record]);
    let file = mover.files_of(&mover.root().unwrap(), &record.0)[0];
    mover.lose(Kind::Records, &file);
    let mut later = w.wallet("later").await;
    read(&mut later).await;
    // Before it has read the index, and after.
    for _ in 0..2 {
        let requests = later.requests().await.unwrap();
        assert!(requests.is_empty());
        assert_eq!((requests.left_out, requests.not_loaded), (0, 1));
        idle(&w, &mut later).await;
    }
    idle(&w, &mut wallet).await;
    let shown = wallet.requests().await.unwrap();
    assert_eq!(shown.first().unwrap().status, RequestStatus::Paid);
    assert_eq!((shown.left_out, shown.not_loaded), (0, 0));
}

/// A shop's server sells under its label, and the record of the sale moves. An app of the same
/// identity that wasn't open meanwhile, and one that joins only then, never held it. Both say that
/// one is missing until they were idle, and show it then as an app that saw the sale does. So does
/// one that saw only the request: until then it leaves out its copy, which has no payment.
#[tokio::test]
async fn test_history_shown_labelled_payment_reaches_an_app_that_never_held_it() {
    let (w, mut open, mut wallet) = day_0().await;
    let mut closed = w.join(&w.bob, "closed", selling()).await;
    read(&mut closed).await;
    let mut asked_only = w.join(&w.bob, "asked only", selling()).await;
    let mut server = w.labelled_shop("server", "shop1").await;
    let (now_ms, reference) = (w.clock.now_ms(), PaymentReference::new("order-1").unwrap());
    let payload = PaymentEndpointPayload::new("lnbc1invoice").unwrap();
    let destination = RequestDestination::Endpoints([(endpoint(ON), payload)].into());
    let due_ms = now_ms + DAY_MS;
    let draft = RequestDraft::new(btc("1"), reference.clone(), destination.clone())
        .with_payment_deadline_ms(due_ms);
    let request = request_from(&mut server, w.alice_id(), draft).await;
    read(&mut asked_only).await;
    read(&mut wallet).await;
    let paid = wallet.pay_request(&request, PayOptions::default()).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    read(&mut server).await;
    let record = server.payee_activity().await.unwrap()[0].record;
    credits(&mut server, &record).await;
    read(&mut open).await;
    w.clock.set_ms(due_ms + MOVES_AFTER_MS);
    read(&mut open).await;
    let before = all(&open, &[]).await;

    let side = Side::Payee(Some(Label::parse("shop1").unwrap()));
    let mover = Mover::join(&w, &w.bob, "mover", side, &server);
    mover.run(&[(record, due_ms)]);
    let no_file = without_file(&w, &mover, &record);
    let later = w.join(&w.bob, "later", selling()).await;
    for (which, mut app, left_out) in [
        ("closed", closed, 0),
        ("later", later, 0),
        ("asked only", asked_only, 1),
    ] {
        read(&mut app).await;
        let held = app.app().shared_record(&record).await.unwrap();
        let has_a_copy = held.is_some_and(|held| held.content.value().is_some());
        assert_eq!(has_a_copy, left_out == 1, "{which}");
        // Before it has read the index, and after, while the file doesn't come.
        for _ in 0..2 {
            let activity = app.payee_activity().await.unwrap();
            assert!(activity.is_empty(), "{which}");
            let counts = (activity.left_out, activity.not_loaded);
            assert_eq!(counts, (left_out, 1), "{which}");
            idle_at(&*no_file, &mut app).await;
        }
        idle(&w, &mut app).await;
        let now = all(&app, &[]).await;
        let changed = difference(&before, &now);
        assert!(changed.is_none(), "{which}: {}", changed.unwrap());
        let sale = &now.payee_activity[0];
        assert_eq!(sale.payer, w.alice_id());
        assert_eq!(sale.request_hash, Some(request.request_hash));
        assert_eq!(sale.destination.as_ref(), Some(&destination));
        assert_eq!(sale.amount, Some(btc("1")));
        assert_eq!(sale.label.as_deref(), Some("shop1"));
        assert_eq!(sale.payment_reference.as_ref(), Some(&reference));
        assert_eq!(sale.created_at_ms, Some(now_ms));
        assert_eq!(sale.payment_deadline, Some(PaymentDeadline::At(due_ms)));
        assert!(matches!(sale.status, PayeeStatus::Receipted));
    }
}

/// A shop's server sends a request under its label and credits its payment. The seller's phone reads
/// along, and its recovery backup leaves the request out, as it does each one that another own app
/// sent under a label. Then the request's record moves, and the phone is lost. On a new phone the
/// request counts as one to load, and never as unpaid; once the app was idle, it is shown as
/// before, with its receipt. Its settlement credits no other request.
#[tokio::test]
async fn test_history_shown_payment_a_backup_left_out_comes_back() {
    const OWN: [u8; 32] = [0x71; 32];
    const ORDER: [u8; 32] = [0x72; 32];
    let (w, mut phone, mut wallet) = day_0().await;
    let mut server = w.labelled_shop("server", "shop1").await;
    let (_, own) = paid_request(&w, &mut phone, &mut wallet, ON, OWN).await;
    credits(&mut phone, &own).await;
    let sent_ms = w.clock.now_ms();
    let (_, order) = paid_request(&w, &mut server, &mut wallet, ON, ORDER).await;
    credits(&mut server, &order).await;
    read(&mut phone).await;
    let backup = phone.backup().await.unwrap();

    w.clock.advance_ms(MONTH_MS);
    let side = Side::Payee(Some(Label::parse("shop1").unwrap()));
    let mover = Mover::join(&w, &w.bob, "mover", side, &server);
    mover.run(&[(order, sent_ms + DAY_MS + 1)]);
    idle(&w, &mut phone).await;
    let before = all(&phone, &[]).await;
    assert_eq!(before.payee_activity.len(), 2);
    assert_eq!(before.own_receipts.len(), 2);
    drop(phone);

    let mut phone = restored(&w, &w.bob, &backup).await;
    read(&mut phone).await;
    let now = all(&phone, &[]).await;
    let activity = &now.payee_activity;
    let listed: Vec<_> = activity.iter().map(|one| one.record).collect();
    assert_eq!(listed, [own]);
    assert_eq!((activity.left_out, activity.not_loaded), (0, 1));
    let receipts: Vec<_> = now.own_receipts.iter().map(|(of, _)| *of).collect();
    assert_eq!(receipts, [own]);

    idle(&w, &mut phone).await;
    let changed = difference(&before, &all(&phone, &[]).await);
    assert!(changed.is_none(), "{}", changed.unwrap());
    let (_, again) = paid_request(&w, &mut phone, &mut wallet, ON, ORDER).await;
    refused_as_credited_elsewhere(&mut phone, &again).await;
}

/// Nobody paid three requests in time, and an app of a later version moves them, on both sides. An
/// app that held them shows them as before, once it read the delete and once it read the file: the
/// payer's as expired, and as one that nobody has to pay by hand. So do the app opened again, a new
/// one and a restored one, which read the files alone.
#[tokio::test]
async fn test_history_shown_expired_requests_stay_as_they_were() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    let kept = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&kept)).await;
    let mut phone = w.wallet("phone").await;
    let over_ms = w.clock.now_ms() + DAY_MS;
    let mut requests = Vec::new();
    for (reference, table) in [("order-1", "4"), ("order-2", "7"), ("order-3", "9")] {
        let mut draft = until_tomorrow(&w, reference, json!({ "table": table }));
        if reference == "order-2" {
            draft = draft.with_payment_deadline_ms(over_ms);
            draft.proposal_expires_at_ms = None;
        }
        requests.push(request_from(&mut shop, w.alice_id(), draft).await);
    }
    for app in [&mut wallet, &mut phone, &mut shop, &mut till] {
        read(app).await;
    }
    w.clock.set_ms(over_ms + MOVES_AFTER_MS);
    let mut before = Vec::new();
    for app in [&mut wallet, &mut phone, &mut shop, &mut till] {
        read(app).await;
        before.push(all(app, &requests).await);
    }
    let expired = |one: &RequestView| one.status == RequestStatus::Expired && !one.manual_only;
    assert!(before[0].requests.iter().all(expired));
    let requested = |one: &PayeeActivity| matches!(one.status, PayeeStatus::Requested);
    assert!(before[2].payee_activity.iter().all(requested));

    let payer = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let payee = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    for (moved, request) in requests.iter().enumerate() {
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        for mover in [&payer, &payee] {
            mover.run(&[(mover.key(&natural), over_ms)]);
        }
        for (n, app) in [&mut wallet, &mut phone, &mut shop, &mut till]
            .into_iter()
            .enumerate()
        {
            // Before it was idle it has its copy of this one. Until it has read the new index, it
            // only counts those before it, which it shows by their files.
            read(app).await;
            let record = if n < 2 { &payer } else { &payee }.key(&natural);
            let held = app.app().shared_record(&record).await.unwrap();
            assert!(held.is_some_and(|held| held.deleted), "app {n}");
            let mut now = all(app, &requests).await;
            let left = now.requests.len() + now.payee_activity.len();
            assert_eq!(left, requests.len() - moved, "app {n}");
            assert!(now.requests.iter().all(expired) && now.payee_activity.iter().all(requested));
            let not_loaded = now.requests.not_loaded + now.payee_activity.not_loaded;
            if moved == 0 {
                // It doesn't know yet which records moved, so it may count one too many.
                assert!(not_loaded <= 1);
                now.requests.not_loaded = 0;
                now.payee_activity.not_loaded = 0;
                let changed = difference(&before[n], &now);
                assert!(changed.is_none(), "app {n}: {}", changed.unwrap());
            } else {
                assert_eq!(not_loaded, moved, "app {n}");
            }
            if n < 2 {
                let paid = app.pay_request(request, PayOptions::default()).await;
                let refused = paid.outcome.unwrap_err();
                assert!(refused.refusal().is_some(), "app {n}: {refused:?}");
                assert_eq!(payments(&w), 0, "app {n}");
            }
            idle(&w, app).await;
            let held = app.app().shared_record(&record).await.unwrap();
            assert!(held.is_none(), "app {n}");
            let changed = difference(&before[n], &all(app, &requests).await);
            assert!(changed.is_none(), "app {n}: {}", changed.unwrap());
        }
    }
    let mut wallet = reload(&w, wallet, kept).await;
    let changed = difference(&before[0], &all(&wallet, &requests).await);
    assert!(changed.is_none(), "opened again: {}", changed.unwrap());

    let backups = [wallet.backup().await.unwrap(), shop.backup().await.unwrap()];
    let [of_wallet, of_shop] = &backups;
    for (n, which, mut app) in [
        (0, "a new wallet", w.wallet("later").await),
        (2, "a new till", w.join(&w.bob, "later", selling()).await),
        (
            0,
            "a restored wallet",
            restored(&w, &w.alice, of_wallet).await,
        ),
        (2, "a restored shop", restored(&w, &w.bob, of_shop).await),
    ] {
        read(&mut app).await;
        let now = all(&app, &requests).await;
        assert!(now.requests.is_empty() && now.payee_activity.is_empty());
        assert!(now.requests.not_loaded + now.payee_activity.not_loaded > 0);
        idle(&w, &mut app).await;
        let changed = difference(&before[n], &all(&app, &requests).await);
        assert!(changed.is_none(), "{which}: {}", changed.unwrap());
    }
}

/// A file has a request that nobody paid and that may still be paid: one without a deadline, one
/// before its deadline, or a recurring one. No app of any version moves one, and it can't be told
/// to be over, so it is counted, and not shown.
#[tokio::test]
async fn test_history_shown_lists_count_an_unpaid_request_that_isnt_over() {
    let (w, mut shop, mut wallet) = day_0().await;
    let until_ms = w.clock.now_ms() + 2 * MONTH_MS;
    let [undated, dated] = [("undated", None), ("dated", Some(until_ms))]
        .map(|(reference, until_ms)| Sent::new(&w, reference, until_ms));
    for sent in [&undated, &dated] {
        sent.comes_to(&w, &mut wallet).await;
    }
    let [undated, dated] = [undated, dated].map(|sent| sent.request);
    let recurring = request_from(&mut shop, w.alice_id(), monthly()).await;
    read(&mut wallet).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    let records = [undated, dated, recurring].map(|request| {
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        (mover.key(&natural), 0)
    });
    mover.run(&records);
    // Its copies of the two one-time requests may be paid, for all it knows.
    read(&mut wallet).await;
    let requests = wallet.requests().await.unwrap();
    let in_doubt = requests.iter();
    let in_doubt = in_doubt.filter(|one| one.status == RequestStatus::MayBePaid);
    assert_eq!((requests.len(), in_doubt.count()), (3, 2));
    idle(&w, &mut wallet).await;
    for (record, _) in &records {
        let held = wallet.app().shared_record(record).await.unwrap();
        assert!(held.is_none());
    }
    let requests = wallet.requests().await.unwrap();
    assert!(requests.is_empty());
    assert_eq!((requests.left_out, requests.not_loaded), (0, 3));
    let one = wallet.request(&dated).await;
    assert_eq!(one.unwrap_err().refusal(), Some(&Refusal::NotFound));

    // One can still be paid in the last millisecond before its deadline passes.
    w.clock.set_ms(until_ms);
    read(&mut wallet).await;
    let requests = wallet.requests().await.unwrap();
    assert_eq!((requests.len(), requests.not_loaded), (0, 3));
    w.clock.advance_ms(1);
    read(&mut wallet).await;
    let requests = wallet.requests().await.unwrap();
    assert_eq!((requests.len(), requests.not_loaded), (1, 2));
    assert_eq!(requests[0].request, dated);
    assert_eq!(requests[0].status, RequestStatus::Expired);
    let one = wallet.request(&dated).await.unwrap();
    assert_eq!(one.status, RequestStatus::Expired);
}

/// Two files list an expired request, and the first has it unpaid. While the second can't be read,
/// or has nothing there that reads, nobody can say that the request wasn't paid. Once it is read,
/// the request is shown as it says.
#[tokio::test]
async fn test_history_shown_expired_request_waits_for_each_of_its_files() {
    for reads in [true, false] {
        let (w, _shop, mut wallet) = day_0().await;
        let sent = Sent::new(&w, "twice", Some(w.clock.now_ms() + DAY_MS));
        sent.comes_to(&w, &mut wallet).await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let record = sent.payer_record(&mover);
        let unpaid = mover.begin(&[record]);
        let first = mover.write(&unpaid);
        let [without] = mover.files_of(&first, &record.0)[..] else {
            panic!("one file lists it");
        };
        by_hand(&w, &mut wallet, &sent.request).await.unwrap();
        w.clock.advance_ms(MONTH_MS);
        if reads {
            mover.run_joining(&[record], Some(first));
        } else {
            let doesnt_read = format::records(&Side::Payer, &[(record.0, json!({ "v": 1 }))]);
            let mut begun = mover.begin(&[record]);
            begun.roots.push(first);
            let file = mover.put(Kind::Records, &doesnt_read);
            let root = mover.write_index(&begun, &file);
            let history = mover.point(&begun, &root).unwrap();
            mover.delete(&begun, 0, history).unwrap();
        }
        let files = mover.files_of(&mover.root().unwrap(), &record.0);
        assert_eq!(files.len(), 2);
        let with = files.into_iter().find(|file| *file != without).unwrap();
        let bytes = mover.stored(Kind::Records, &with);
        if reads {
            mover.lose(Kind::Records, &with);
        }
        let mut later = w.wallet("later").await;
        idle(&w, &mut later).await;
        let requests = later.requests().await.unwrap();
        assert!(requests.is_empty(), "reads: {reads}");
        assert_eq!((requests.left_out, requests.not_loaded), (0, 1));
        let one = later.request(&sent.request).await;
        assert_eq!(one.unwrap_err().refusal(), Some(&Refusal::NotFound));
        if reads {
            mover.keep(Kind::Records, &with, bytes);
            // An app that found the file missing asks for it again once it is opened again.
            let mut later = w.wallet("last").await;
            idle(&w, &mut later).await;
            let requests = later.requests().await.unwrap();
            assert_eq!((requests.len(), requests.not_loaded), (1, 0));
            assert_eq!(requests[0].status, RequestStatus::Paid);
        }
    }
}

/// The file of an expired request says that nobody paid it, but the delete the wallet reads
/// replaced a later write, which no file has and which may show a payment. That doubt counts: the
/// request may be paid, for all the wallet can say. Without such a write it has expired as before.
#[tokio::test]
async fn test_history_shown_expired_request_is_in_doubt_over_a_later_write() {
    for written in [false, true] {
        let (w, _shop, mut wallet) = day_0().await;
        let sent = Sent::new(&w, "expired", Some(w.clock.now_ms() + DAY_MS));
        sent.comes_to(&w, &mut wallet).await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        w.clock.advance_ms(MONTH_MS);
        let (record, _) = sent.payer_record(&mover);
        let begun = mover.begin(&[(record, 0)]);
        let root = mover.write(&begun);
        mover.point(&begun, &root).unwrap();
        idle(&w, &mut wallet).await;
        if written {
            mover.write_again(&record);
        }
        let version = mover.version(&record);
        mover.delete_if(&record, version, Vec::new()).unwrap();
        read(&mut wallet).await;
        let held = wallet.app().shared_record(&record).await.unwrap().unwrap();
        assert!(held.deleted && held.deleted_as_held != written);
        let status = if written {
            RequestStatus::MayBePaid
        } else {
            RequestStatus::Expired
        };
        let requests = wallet.requests().await.unwrap();
        assert_eq!((requests.len(), requests.not_loaded), (1, 0));
        assert_eq!(requests[0].status, status, "written: {written}");
        let one = wallet.request(&sent.request).await.unwrap();
        assert_eq!(one.status, status, "written: {written}");
    }
}

/// The same at the payee: with such a write its list counts the request as one it can't show, and
/// not as one that waits for its payment.
#[tokio::test]
async fn test_history_shown_expired_request_of_a_payee_is_in_doubt_over_a_later_write() {
    for written in [false, true] {
        let (w, mut shop, _wallet) = day_0().await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        let sale = Sale::new(&w, &mut shop).await;
        w.clock.advance_ms(MONTH_MS);
        let (record, date_ms) = sale.record(&mover);
        let begun = mover.begin(&[(record, date_ms)]);
        let root = mover.write(&begun);
        mover.point(&begun, &root).unwrap();
        idle(&w, &mut shop).await;
        assert_eq!(shown(&shop).await[&record], PayeeStatus::Requested);
        if written {
            mover.write_again(&record);
        }
        let version = mover.version(&record);
        mover.delete_if(&record, version, Vec::new()).unwrap();
        read(&mut shop).await;
        let held = shop.app().shared_record(&record).await.unwrap().unwrap();
        assert!(held.deleted && held.deleted_as_held != written);
        let requested = shop.payee_activity().await.unwrap();
        let counted = (requested.len(), requested.left_out, requested.not_loaded);
        assert_eq!(counted, if written { (0, 1, 0) } else { (1, 0, 0) });
    }
}

/// How many requests of `side` the list of `app` shows, how many it leaves out, and how many it
/// counts as not loaded.
async fn counted(app: &Paykit, side: &Side) -> (usize, usize, usize) {
    match side {
        Side::Payer => {
            let requests = app.requests().await.unwrap();
            (requests.len(), requests.left_out, requests.not_loaded)
        }
        Side::Payee(_) => {
            let sales = app.payee_activity().await.unwrap();
            (sales.len(), sales.left_out, sales.not_loaded)
        }
    }
}

/// The user's Homeserver, but for the file with `record`, which `mover` moved: no answer comes for
/// it.
fn without_file(w: &World, mover: &Mover, record: &[u8; 32]) -> Arc<NoFolder> {
    let homeserver = NoFolder::of(w);
    homeserver.says(Folder::There);
    let file = mover.files_of(&mover.root().unwrap(), record)[0];
    homeserver.holds_back(mover.side().path(Kind::Records, &file));
    homeserver
}

/// The Dispatch has a write over a moved record that nobody can read, and the file with the record
/// doesn't come. An app of either side leaves the record out and counts it as one to load, also
/// once it has read the index. With the file it is only left out: the write may show a payment.
#[tokio::test]
async fn test_history_shown_lists_count_a_missing_file_beside_a_write_that_doesnt_read() {
    let (w, mut shop, mut wallet) = day_0().await;
    let sale = Sale::new(&w, &mut shop).await;
    read(&mut wallet).await;
    let payer = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let payee = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    w.clock.advance_ms(MONTH_MS);
    let natural = natural_key::request_record(&sale.request.payee, &sale.request.request_hash);
    for mover in [&payer, &payee] {
        let side = mover.side();
        let record = mover.key(&natural);
        mover.run(&[(record, sale.at_ms + DAY_MS + 1)]);
        mover.overwrite(&side.record(&natural), br#"{"v":1}"#);
        let mut later = match side {
            Side::Payer => w.wallet("later").await,
            Side::Payee(_) => w.join(&w.bob, "later", selling()).await,
        };
        read(&mut later).await;
        let held = later.app().shared_record(&record).await.unwrap().unwrap();
        assert!(!held.deleted, "{held:?}");
        let no_file = without_file(&w, mover, &record);
        for _ in 0..2 {
            assert_eq!(counted(&later, side).await, (0, 1, 1));
            idle_at(&*no_file, &mut later).await;
        }
        idle(&w, &mut later).await;
        assert_eq!(counted(&later, side).await, (0, 1, 0));
    }
}

/// The file of an expired request says that nobody paid it, but the Dispatch has a newer write of
/// its record, which the app can't read and which may show a payment. Both sides leave the request
/// out then, as without the file.
#[tokio::test]
async fn test_history_shown_expired_request_is_left_out_beside_a_write_that_doesnt_read() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut tablet = w.wallet("tablet").await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    let sale = Sale::new(&w, &mut shop).await;
    read(&mut wallet).await;
    let payer = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let payee = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let natural = natural_key::request_record(&sale.request.payee, &sale.request.request_hash);
    w.clock.advance_ms(MONTH_MS);
    for (side, mover, app) in [
        (Side::Payer, &payer, &mut wallet),
        (Side::Payee(None), &payee, &mut shop),
    ] {
        let (record, over_ms) = (mover.key(&natural), sale.at_ms + DAY_MS + 1);
        let value = mover.value(&record).unwrap();
        mover.run(&[(record, over_ms)]);
        idle(&w, app).await;
        assert_eq!(counted(app, &side).await, (1, 0, 0));
        let at = side.record(&natural);
        let (signer, name, writer) = match side {
            Side::Payer => (&w.alice, "tablet", &mut tablet),
            Side::Payee(_) => (&w.bob, "till", &mut till),
        };
        inject_value_sealed_at(signer, name, writer, &at, &value, &[7; 32]).await;
        read(app).await;
        let held = app.app().shared_record(&record).await.unwrap().unwrap();
        assert!(!held.deleted && held.content.value().is_none());
        assert_eq!(counted(app, &side).await, (0, 1, 0));
    }
    let one = wallet.request(&sale.request).await.unwrap_err();
    assert_eq!(one.refusal(), Some(&Refusal::NotFound));
}

/// The wallet's attempt on a request is open when the request expires, and an app of a later
/// version moves the record, which holds no payment. The wallet goes on showing the request as one
/// it pays, and another own app as one that may be paid, by a copy and by the file.
#[tokio::test]
async fn test_history_shown_expired_request_with_an_open_attempt_stays_as_it_was() {
    let (w, _shop, mut wallet) = day_0().await;
    let mut phone = w.wallet("phone").await;
    let sent = Sent::new(&w, "expired", Some(w.clock.now_ms() + DAY_MS));
    sent.comes_to(&w, &mut wallet).await;
    w.rail.next(Behaviour::Hang);
    let options = PayOptions::default();
    let attempt = wallet.pay_request(&sent.request, options).await.outcome;
    assert!(
        matches!(attempt, Ok(PayOutcome::Pending { .. })),
        "{attempt:?}"
    );
    read(&mut phone).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    read(&mut wallet).await;
    read(&mut phone).await;
    let paying = [RequestStatus::BeingPaidHere, RequestStatus::MayBePaid];
    let record = sent.payer_record(&mover);
    for step in 0..3 {
        if step == 1 {
            mover.run(&[record]);
        }
        for (app, status) in [&mut wallet, &mut phone].into_iter().zip(&paying) {
            match step {
                2 => idle(&w, app).await,
                _ => read(app).await,
            }
            let held = app.app().shared_record(&record.0).await.unwrap();
            assert_eq!(held.is_none(), step == 2);
            let requests = app.requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].status, *status, "{step}");
            let one = app.request(&sent.request).await.unwrap();
            assert_eq!(one.status, *status, "{step}");
        }
    }
}

/// The wallet shows an expired request by its file alone, or by its copy over the delete made of it.
/// Then it is restored elsewhere, and pauses after a `missed` item: it goes on showing what it
/// held, but its records may lack some for good, and with them what happened to the request since.
/// So the request may be paid by its copy, and is only counted by its file.
#[tokio::test]
async fn test_history_shown_expired_request_is_in_doubt_while_records_are_unlisted() {
    for by_its_file in [true, false] {
        let (w, _shop, mut wallet) = day_0().await;
        let sent = Sent::new(&w, "expired", Some(w.clock.now_ms() + DAY_MS));
        sent.comes_to(&w, &mut wallet).await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        w.clock.advance_ms(MONTH_MS);
        let record = sent.payer_record(&mover);
        mover.run(&[record]);
        renew_shop(&w);
        reads_the_move(&w, &mut wallet, &record.0, by_its_file).await;
        let one = wallet.request(&sent.request).await.unwrap();
        assert_eq!(one.status, RequestStatus::Expired);

        let mut elsewhere = goes_on_elsewhere(&w, &mut wallet).await;
        let later = Sent::new(&w, "later", None);
        later.comes_to(&w, &mut elsewhere).await;
        pauses_unlisted(&mut wallet).await;
        is_in_doubt(&wallet, &sent.request, by_its_file).await;
    }
}

/// The request that `wallet` showed as expired may be paid by its copy, and is only counted by its
/// file.
async fn is_in_doubt(wallet: &Paykit, request: &RequestRef, by_its_file: bool) {
    let requests = wallet.requests().await.unwrap();
    let shown = requests.iter().find(|one| one.request == *request);
    let one = wallet.request(request).await;
    if by_its_file {
        assert!(shown.is_none() && requests.not_loaded > 0);
        assert_eq!(one.unwrap_err().refusal(), Some(&Refusal::NotFound));
    } else {
        assert_eq!(shown.unwrap().status, RequestStatus::MayBePaid);
        assert_eq!(one.unwrap().status, RequestStatus::MayBePaid);
    }
}

/// The same once an alarm stopped the wallet: the Dispatch may lack what happened to the request.
#[tokio::test]
async fn test_history_shown_expired_request_is_in_doubt_under_an_alarm() {
    for by_its_file in [true, false] {
        let (w, _shop, mut wallet) = day_0().await;
        let sent = Sent::new(&w, "expired", Some(w.clock.now_ms() + DAY_MS));
        sent.comes_to(&w, &mut wallet).await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        w.clock.advance_ms(MONTH_MS);
        let record = sent.payer_record(&mover);
        mover.run(&[record]);
        reads_the_move(&w, &mut wallet, &record.0, by_its_file).await;
        let one = wallet.request(&sent.request).await.unwrap();
        assert_eq!(one.status, RequestStatus::Expired);

        let app = wallet.app_mut();
        app.raise_rollback("paykit", "test rollback").await.unwrap();
        is_in_doubt(&wallet, &sent.request, by_its_file).await;
    }
}

/// The same at the payee: its list counts the request then, and doesn't show it as one that waits
/// for its payment.
#[tokio::test]
async fn test_history_shown_expired_request_of_a_payee_is_in_doubt_while_records_are_unlisted() {
    for by_its_file in [true, false] {
        let w = World::new();
        let mut shop = w.join(&w.alice, "shop", selling()).await;
        let _wallet = w.join(&w.bob, "wallet", paying()).await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payee(None), &shop);
        let sale = Sale::new(&w, &mut shop).await;
        w.clock.advance_ms(MONTH_MS);
        let record = sale.record(&mover);
        mover.run(&[record]);
        reads_the_move(&w, &mut shop, &record.0, by_its_file).await;
        assert_eq!(shown(&shop).await[&record.0], PayeeStatus::Requested);

        let mut elsewhere = goes_on_elsewhere(&w, &mut shop).await;
        Sale::new(&w, &mut elsewhere).await;
        read(&mut elsewhere).await;
        pauses_unlisted(&mut shop).await;
        let requested = shop.payee_activity().await.unwrap();
        assert!(requested.iter().all(|one| one.record != record.0));
        assert!(requested.left_out + requested.not_loaded > 0);
    }
}

/// `app` reads that the record at `key` moved: it has the record from the file then, or its own
/// copy over the delete.
async fn reads_the_move(w: &World, app: &mut Paykit, key: &[u8; 32], from_the_file: bool) {
    match from_the_file {
        true => idle(w, app).await,
        false => read(app).await,
    }
    let held = app.app().shared_record(key).await.unwrap();
    let is_copy = held.is_some_and(|held| held.deleted_as_held && held.content.value().is_some());
    assert_eq!(is_copy, !from_the_file);
}

/// Alice's `app` is restored on another device.
async fn goes_on_elsewhere(w: &World, app: &mut Paykit) -> Paykit {
    let backup = app.backup().await.unwrap();
    assert!(app.app_mut().rotate().await.unwrap());
    crate::restore::restored(w, &backup).await
}

/// The old copy `app` pauses after a `missed` item, and lists nothing any more.
async fn pauses_unlisted(app: &mut Paykit) {
    pauses_once_listed(app).await;
    let missed = app.app().protocol_get("paykit", b"ml").await.unwrap();
    assert!(missed.is_some());
}

/// The provider is lost after an expired request moved, and with it what an app may have written
/// about the request since. An app that read the file counts the request then, and one that has its
/// copy yet says that it may be paid: neither shows it as one that nobody paid.
#[tokio::test]
async fn test_history_shown_expired_request_is_in_doubt_after_a_loss() {
    let (w, _shop, mut wallet) = day_0().await;
    let mut phone = w.wallet("phone").await;
    let sent = Sent::new(&w, "expired", Some(w.clock.now_ms() + DAY_MS));
    sent.comes_to(&w, &mut wallet).await;
    read(&mut phone).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[sent.payer_record(&mover)]);
    idle(&w, &mut wallet).await;
    let requests = wallet.requests().await.unwrap();
    assert_eq!((requests.len(), requests.not_loaded), (1, 0));
    assert_eq!(requests[0].status, RequestStatus::Expired);
    read(&mut phone).await;
    let requests = phone.requests().await.unwrap();
    assert_eq!(requests[0].status, RequestStatus::Expired);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    // Until the indexes are joined it says that one is missing besides.
    for not_loaded in [2, 1] {
        let requests = wallet.requests().await.unwrap();
        assert!(requests.is_empty());
        assert_eq!((requests.left_out, requests.not_loaded), (0, not_loaded));
        idle(&w, &mut wallet).await;
    }
    follow_loss(&mut phone).await;
    let requests = phone.requests().await.unwrap();
    assert_eq!(requests[0].status, RequestStatus::MayBePaid);
}

/// The same on the payee's side: the copy a till has over the delete isn't shown as unpaid once the
/// provider was lost.
#[tokio::test]
async fn test_history_shown_expired_request_of_a_payee_is_in_doubt_after_a_loss() {
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let mut till = w.join(&w.alice, "till", selling()).await;
    let _wallet = w.join(&w.bob, "wallet", paying()).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    read(&mut till).await;
    w.clock.advance_ms(MONTH_MS);
    let record = sale.record(&mover);
    mover.run(&[record]);
    read(&mut till).await;
    assert_eq!(shown(&till).await[&record.0], PayeeStatus::Requested);
    declare_loss(&w);
    follow_loss(&mut till).await;
    let held = till.app().shared_record(&record.0).await.unwrap().unwrap();
    assert!(held.deleted && held.content.value().is_some());
    assert!(shown(&till).await.is_empty());
}

/// A shop has read the file of a request that nobody paid, and then its delete. It is an expired
/// one, or one that was cancelled or rejected, as an app of a later version may move it. A late
/// proof makes that a payment to credit by hand, which is shown once: the file has the request
/// without the proof.
#[tokio::test]
async fn test_history_shown_late_proof_counts_over_a_file_without_it() {
    for was in [
        PayeeStatus::Requested,
        PayeeStatus::Cancelled,
        PayeeStatus::Rejected,
    ] {
        let (w, mut shop, mut wallet) = day_0().await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        let sale = Sale::new(&w, &mut shop).await;
        let proof = sale.paid(&w, &shop, 1).await;
        let record = sale.record(&mover);
        if was == PayeeStatus::Cancelled {
            shop.cancel_sent_request(&record.0, None).await.unwrap();
        } else if was == PayeeStatus::Rejected {
            read(&mut wallet).await;
            wallet.reject_request(&sale.request, None).await.unwrap();
            read(&mut shop).await;
        }
        w.clock.advance_ms(MONTH_MS);
        let begun = mover.begin(&[record]);
        let root = mover.write(&begun);
        let history = mover.point(&begun, &root).unwrap();
        read(&mut shop).await;
        idle(&w, &mut shop).await;
        mover.delete(&begun, 0, history).unwrap();
        read(&mut shop).await;
        assert_eq!(shown(&shop).await[&record.0], was);
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
        read(&mut shop).await;
        let sales = shop.payee_activity().await.unwrap();
        let counts = (sales.len(), sales.left_out, sales.not_loaded);
        assert_eq!(counts, (1, 0, 0), "{was:?}");
        assert_eq!(sales[0].record, record.0);
        assert_eq!(sales[0].status, PayeeStatus::ProofReceived, "{was:?}");
    }
}

/// After a `missed` item, and after a restore, the wallet asks for the messages of its open
/// requests again. None of the payments that moved is among those, so it reads none of them.
#[tokio::test]
async fn test_history_shown_payments_are_not_read_to_ask_again() {
    for restores in [false, true] {
        let w = World::new();
        let mut shop = w.shop().await;
        let kept = Arc::new(FailingRecordReads::default());
        let mut wallet = w.wallet("wallet").await;
        // With a list for her, bob's Dispatch takes alice's messages.
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
            .await;
        let sent = Sent::new(&w, "paid", None);
        sent.comes_to(&w, &mut wallet).await;
        by_hand(&w, &mut wallet, &sent.request).await.unwrap();
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[sent.payer_record(&mover)]);
        // Only an app whose certificate is current asks, and is asked.
        renew_shop(&w);
        let mut wallet = w.wallet_on("later", Arc::clone(&kept) as _).await;
        read(&mut wallet).await;
        idle(&w, &mut wallet).await;
        let own = Sent::new(&w, "own", None);
        own.comes_to(&w, &mut wallet).await;
        by_hand(&w, &mut wallet, &own.request).await.unwrap();
        let open = Sent::new(&w, "open", None);
        open.comes_to(&w, &mut wallet).await;
        assert_eq!(wallet.requests().await.unwrap().len(), 3);
        assert!(asked(&wallet, &w.bob_id()).await.is_empty());

        kept.fail_filed(true);
        assert!(wallet.requests().await.is_err());
        if restores {
            // The restore itself reads each row of the moved records that stays on the device.
            kept.fail_filed(false);
            let backup = wallet.backup().await.unwrap();
            drop(wallet);
            let env = w.env(&w.alice, Arc::clone(&kept) as _);
            let rail = Arc::clone(&w.rail) as Arc<dyn Rail>;
            let config = PaykitConfig::default();
            wallet = Paykit::restore(env, config, &backup, rail, w.timer())
                .await
                .unwrap();
            kept.fail_filed(true);
            restore_with_unknown_cursor(&mut wallet).await;
            read(&mut wallet).await;
            wallet.reconcile().await.unwrap();
        } else {
            let now = w.clock.now_ms();
            w.alice.dispatch().push_missed(1, now - 1_000, now);
            finish_listing(&mut wallet).await;
        }
        read(&mut wallet).await;
        let asks = asked(&wallet, &w.bob_id()).await;
        assert!(!asks.is_empty(), "restores: {restores}");
        assert!(wallet.requests().await.is_err());
        kept.fail_filed(false);
        assert_eq!(wallet.requests().await.unwrap().len(), 3);
    }
}
