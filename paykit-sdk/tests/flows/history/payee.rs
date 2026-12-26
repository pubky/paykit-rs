//! The payee's side: what bob's shop does with a payer's proof whose request isn't here any
//! more, or is a copy whose record is deleted (Paykit spec 6.1, 8.1).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use paykit_lib::bodies::PaymentProof;
use paykit_lib::derive::natural_key;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_lib::{AttemptId, Body, Label, PaymentEndpointPayload, SettlementId};
use paykit_sdk::rail::RailOutcome;
use paykit_sdk::{
    Notice, NoticeKind, PayOptions, PayeeStatus, Paykit, PaykitConfig, ReceiptDetails, Refusal,
    RequestRef, SettlementSubject,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::DAY_MS;

use super::format::{Kind, Side};
use super::mover::{Dated, Mover};
use super::payer::restored;
use super::{day_0, idle, idle_at, read, NoFolder, MONTH_MS};
use crate::common::{
    btc, draft, endpoint, list_version, request_from, store, FinishRestore, World,
};

/// A request of bob's to alice, or, in [`super::losses`], of alice's to bob, payable for a day.
pub(super) struct Sale {
    pub(super) request: RequestRef,
    at_ms: u64,
}

impl Sale {
    pub(super) async fn new(w: &World, shop: &mut Paykit) -> Self {
        // Each has a hash and a date of its own.
        w.clock.advance_ms(1_000);
        let at_ms = w.clock.now_ms();
        let buyer = match shop.identity() == w.bob_id() {
            true => w.alice_id(),
            false => w.bob_id(),
        };
        let request = request_from(shop, buyer, draft("1", at_ms)).await;
        Self { request, at_ms }
    }

    /// The payee's record of it, and when it was over: the millisecond after its day (Paykit wire
    /// 4.5).
    pub(super) fn record(&self, mover: &Mover) -> Dated {
        let natural = natural_key::request_record(&self.request.payee, &self.request.request_hash);
        (mover.key(&natural), self.at_ms + DAY_MS + 1)
    }

    /// The buyer pays it now, as attempt `attempt`. Returns the proof for `shop`, which gets it
    /// when a test delivers it.
    pub(super) async fn paid(&self, w: &World, shop: &Paykit, attempt: u8) -> MessagePlaintext {
        self.paid_under(w, shop, attempt, None).await
    }

    /// [`Sale::paid`], for a request bob sent under `label`.
    async fn paid_under(
        &self,
        w: &World,
        shop: &Paykit,
        attempt: u8,
        label: Option<&Label>,
    ) -> MessagePlaintext {
        let attempt = AttemptId::from_bytes([attempt; 16]);
        let on = endpoint("btc-lightning-bolt11");
        let invoice = PaymentEndpointPayload::new("lnbc1invoice").unwrap();
        let paid = w.rail.pay_outside(on.clone(), invoice, btc("1"), attempt);
        let RailOutcome::Paid(paid) = paid.await.unwrap() else {
            panic!("the payment failed");
        };
        let body = PaymentProof {
            attempt_id: attempt,
            billing_period: None,
            payment_endpoint_identifier: on,
            payment_app_id: shop.app_id(),
            list_version: None,
            amount: None,
            allowance_id: None,
            label: label.cloned(),
            payment_reference: None,
            proof: paid.proof,
        };
        let refs = vec![self.request.request_hash];
        let body = body.to_body(1).unwrap();
        let (buyer, seller) = match shop.identity() == w.bob_id() {
            true => (&w.alice, &w.bob),
            false => (&w.bob, &w.alice),
        };
        let kind = "paykit.payment_proof";
        w.sign_as(buyer, "wallet", seller, kind, refs, body)
    }
}

/// `proof` comes to bob's `app` now, the first time or again, and the app reads it.
async fn comes_to(w: &World, app: &mut Paykit, proof: &MessagePlaintext) {
    w.deliver(&w.alice, "wallet", &w.bob, &[app.app_id()], proof);
    read(app).await;
    idle(w, app).await;
}

/// The payer's proof in bob's record `value`.
fn payee_proof(w: &World, value: &[u8]) -> PaymentProof {
    let record = ActivityRecord::read(value, &w.bob_id(), ActivitySide::Payee).unwrap();
    match record.proof.unwrap().body() {
        Body::PaymentProof(proof) => proof.clone(),
        other => panic!("{other:?}"),
    }
}

/// `app` credits the payment of `record`: its receipt.
pub(super) async fn credits(app: &mut Paykit, record: &[u8; 32]) -> String {
    app.confirm_payment(record).await.unwrap().unwrap()
}

/// `app` doesn't credit the payment of `record` again, which has `receipt`: it names that one or
/// none.
pub(super) async fn credits_no_more(app: &mut Paykit, record: &[u8; 32], receipt: &str) {
    match app.confirm_payment(record).await {
        Ok(named) => assert!(named.is_none_or(|named| named == receipt)),
        Err(error) => assert!(error.refusal().is_some(), "{error:?}"),
    }
}

/// How `app` shows each of its sales.
pub(super) async fn shown(app: &Paykit) -> BTreeMap<[u8; 32], PayeeStatus> {
    let sales = app.payee_activity().await.unwrap();
    sales
        .iter()
        .map(|sale| (sale.record, sale.status.clone()))
        .collect()
}

/// A payment that came in time and was read late: the request moved unpaid a month on, and the
/// proof is delivered then.
struct Late {
    w: World,
    shop: Paykit,
    mover: Mover,
    record: [u8; 32],
    proof: MessagePlaintext,
}

async fn late() -> Late {
    late_after(|_| ()).await
}

/// [`late`], where an own app wrote the unpaid record again as `changed` leaves it.
async fn late_after(changed: impl FnOnce(&mut ActivityRecord)) -> Late {
    let (w, mut shop, _wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    let proof = sale.paid(&w, &shop, 1).await;
    let natural = natural_key::request_record(&sale.request.payee, &sale.request.request_hash);
    let held = mover.value(&mover.key(&natural)).unwrap();
    let mut record = ActivityRecord::read(&held, &w.bob_id(), ActivitySide::Payee).unwrap();
    changed(&mut record);
    let target = Side::Payee(None).record(&natural);
    mover.overwrite(&target, &record.to_json().unwrap());
    w.clock.advance_ms(MONTH_MS);
    let record = sale.record(&mover);
    mover.run(&[record]);
    Late {
        w,
        shop,
        mover,
        record: record.0,
        proof,
    }
}

/// A shop that holds nothing of the request looks it up, puts it back with the proof, and
/// credits the payment once.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_late_proof_brings_its_moved_request_back() {
    let Late {
        w,
        shop: _shop,
        mover,
        record,
        proof,
    } = late().await;
    let mut till = w.join(&w.bob, "till", crate::credit_once::selling()).await;
    comes_to(&w, &mut till, &proof).await;
    assert!(mover.holds(&record));
    assert_eq!(shown(&till).await[&record], PayeeStatus::ProofReceived);
    let receipt = credits(&mut till, &record).await;
    assert_eq!(shown(&till).await[&record], PayeeStatus::Receipted);
    credits_no_more(&mut till, &record, &receipt).await;
}

/// A shop restored from a backup of before the credit has the request unpaid, whose record moved
/// since. The proof it reads again credits nothing, and the user sees the payment as credited.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_restore_from_before_the_credit_credits_nothing_again() {
    let (w, mut shop, _wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    let backup = shop.backup().await.unwrap();
    let proof = sale.paid(&w, &shop, 1).await;
    comes_to(&w, &mut shop, &proof).await;
    let record = sale.record(&mover);
    let receipt = credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    drop(shop);
    let mut shop = restored(&w, &w.bob, &backup).await;
    read(&mut shop).await;
    shop.finish_restore().await.unwrap();
    comes_to(&w, &mut shop, &proof).await;
    credits_no_more(&mut shop, &record.0, &receipt).await;
    assert_eq!(shown(&shop).await[&record.0], PayeeStatus::Receipted);
}

/// A record that opens but doesn't read is counted among those in doubt while the till has it.
/// Once it moved and a file accounts for the copy, nothing of it is left to count.
#[tokio::test]
async fn test_history_moved_record_that_doesnt_read_is_in_doubt_no_more() {
    let (w, mut shop, _wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    let natural = natural_key::request_record(&sale.request.payee, &sale.request.request_hash);
    let target = Side::Payee(None).record(&natural);
    mover.overwrite(&target, crate::outcome_record::INVALID);
    let mut till = w.join(&w.bob, "till", crate::credit_once::selling()).await;
    read(&mut till).await;
    let unread = till.app().protocol_scan("paykit", b"ur").await.unwrap();
    assert_eq!(unread.len(), 2, "the number and the record");

    w.clock.advance_ms(MONTH_MS);
    mover.run(&[sale.record(&mover)]);
    idle(&w, &mut till).await;
    let record = sale.record(&mover).0;
    assert_eq!(till.app().shared_record(&record).await.unwrap(), None);
    let unread = till.app().protocol_scan("paykit", b"ur").await.unwrap();
    assert!(unread.is_empty(), "{unread:?}");
}

/// The shop that kept its copy over the delete keeps the proof with it. While its Homeserver is
/// away the payment may be credited already, and the shop writes nothing: its user credits it by
/// hand, having seen that.
#[tokio::test]
#[ignore = "needs the credit by hand of a proof kept with a copy"]
async fn test_history_late_proof_of_a_deleted_record_is_credited_only_by_hand() {
    let mut late = proof_kept().await;
    let shop = &mut late.shop;
    assert!(!late.mover.holds(&late.record));
    let plain = shop.confirm_payment(&late.record).await;
    let refused = plain.as_ref().err().and_then(|error| error.refusal());
    assert_eq!(refused, Some(&Refusal::MaybeCredited), "{plain:?}");
    let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let credit = shop.confirm_payment_with(&late.record, seen).await.unwrap();
    assert!(credit.is_some());
    assert_eq!(shown(shop).await[&late.record], PayeeStatus::Receipted);
}

/// Once the file can be read the record comes back with the proof, and is credited as any other.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_late_proof_kept_with_a_copy_comes_back_with_its_record() {
    let mut late = proof_kept().await;
    let shop = &mut late.shop;
    late.w.homeserver.set_down(false);
    idle(&late.w, shop).await;
    assert!(late.mover.holds(&late.record));
    credits(shop, &late.record).await;
    assert_eq!(shown(shop).await[&late.record], PayeeStatus::Receipted);
}

/// The late proof came to the shop, which knows of the delete and has a copy, while its
/// Homeserver is away.
async fn proof_kept() -> Late {
    let mut late = late().await;
    let shop = &mut late.shop;
    read(shop).await;
    // Its record isn't unpaid business any more, and nobody is warned of the delete.
    assert_ne!(
        shown(shop).await.get(&late.record),
        Some(&PayeeStatus::Requested)
    );
    assert!(shop.app().flagged_writes().await.unwrap().is_empty());
    late.w.homeserver.set_down(true);
    comes_to(&late.w, shop, &late.proof).await;
    late
}

/// A request moved unpaid, came back with its proof, and moved again once it was credited. It is
/// in two files, and the one with the receipt counts, though the other comes first: no app
/// credits the payment again.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_record_in_two_files_counts_with_all_they_hold() {
    let Late {
        w,
        shop: _shop,
        mover,
        record,
        proof,
    } = late().await;
    let mut till = w.join(&w.bob, "till", crate::credit_once::selling()).await;
    comes_to(&w, &mut till, &proof).await;
    let receipt = credits(&mut till, &record).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, 0)]);
    assert_eq!(mover.moved(&record).len(), 2);
    let mut later = w.join(&w.bob, "later", crate::credit_once::selling()).await;
    for app in [&mut till, &mut later] {
        comes_to(&w, app, &proof).await;
        assert!(!mover.holds(&record));
        credits_no_more(app, &record, &receipt).await;
    }
}

/// While the Homeserver is away, or one of the files, nobody knows the request: the proof waits,
/// and is taken once the file is there again.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_late_proof_waits_while_its_file_cant_be_read() {
    for away in [true, false] {
        let Late {
            w,
            shop: _shop,
            mover,
            record,
            proof,
        } = late().await;
        let mut till = w.join(&w.bob, "till", crate::credit_once::selling()).await;
        let file = mover.files_of(&mover.root().unwrap(), &record)[0];
        let kept = mover.stored(Kind::Records, &file);
        match away {
            true => w.homeserver.set_down(true),
            false => mover.lose(Kind::Records, &file),
        }
        comes_to(&w, &mut till, &proof).await;
        assert!(!mover.holds(&record));
        // For less than the 30 days a message is kept.
        w.clock.advance_ms(29 * DAY_MS);
        read(&mut till).await;
        idle(&w, &mut till).await;
        assert!(!mover.holds(&record));
        match away {
            true => w.homeserver.set_down(false),
            false => mover.keep(Kind::Records, &file, kept),
        }
        read(&mut till).await;
        idle(&w, &mut till).await;
        assert!(mover.holds(&record), "{away}");
        credits(&mut till, &record).await;
    }
}

/// An own app's word that a request is credited is no receipt: the payment that comes then is
/// taken and credited.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_own_word_in_a_file_credits_nothing() {
    let late = late_after(|record| record.status = Some("receipted".into()));
    let Late {
        w,
        shop: _shop,
        mover,
        record,
        proof,
    } = late.await;
    let mut till = w.join(&w.bob, "till", crate::credit_once::selling()).await;
    comes_to(&w, &mut till, &proof).await;
    assert!(mover.holds(&record));
    credits(&mut till, &record).await;
}

/// Once the service has forgotten the delete, the record comes back as a new one.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_late_proof_comes_back_over_a_forgotten_delete() {
    let Late {
        w,
        shop,
        mover,
        record,
        proof,
    } = late().await;
    w.bob.dispatch().drop_record(&record).unwrap();
    let till = w.join(&w.bob, "till", crate::credit_once::selling()).await;
    // The shop still has its copy, and the till has nothing. The first of them brings it back.
    let mut receipts = BTreeSet::new();
    for mut app in [shop, till] {
        comes_to(&w, &mut app, &proof).await;
        assert!(mover.holds(&record));
        receipts.extend(app.confirm_payment(&record).await.ok().flatten());
        assert!(app.app().alarm().is_none());
    }
    assert_eq!(receipts.len(), 1);
}

/// Two requests moved in two files, and one of the files is gone. The payment of the other is
/// taken as if nothing were wrong.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_unreadable_file_holds_back_no_other_payment() {
    let (w, mut shop, _wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let mut sold = Vec::new();
    for attempt in [1, 2] {
        let sale = Sale::new(&w, &mut shop).await;
        let proof = sale.paid(&w, &shop, attempt).await;
        sold.push((sale.record(&mover), proof));
    }
    w.clock.advance_ms(MONTH_MS);
    for (record, _) in &sold {
        mover.run(&[*record]);
    }
    let lost = mover.files_of(&mover.root().unwrap(), &sold[0].0 .0)[0];
    mover.lose(Kind::Records, &lost);
    let mut till = w.join(&w.bob, "till", crate::credit_once::selling()).await;
    for (_, proof) in &sold {
        comes_to(&w, &mut till, proof).await;
    }
    assert!(!mover.holds(&sold[0].0 .0));
    let good = &sold[1].0 .0;
    credits(&mut till, good).await;
}

/// What moved under a label says nothing of a payment that names none: a shop that can't read
/// the folder credits it as ever.
#[tokio::test]
async fn test_history_of_a_label_holds_back_no_payment_without_one() {
    let (w, shop, mut wallet) = day_0().await;
    drop(shop);
    let folder = NoFolder::of(&w);
    let kept = store();
    let till = w.join_with(
        &w.bob,
        "till",
        crate::credit_once::selling(),
        PaykitConfig::default(),
        Arc::clone(&kept),
    );
    let app_id = till.await.app_id();
    let reader = Arc::clone(&folder);
    let mut shop = w.load_with_homeserver(&w.bob, kept, app_id, reader).await;
    let label = Label::parse("shop1").unwrap();
    let mut labelled = w.labelled_shop("labelled", label.as_str()).await;
    let mover = Mover::join(
        &w,
        &w.bob,
        "mover",
        Side::Payee(Some(label.clone())),
        &labelled,
    );
    let sale = Sale::new(&w, &mut labelled).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[sale.record(&mover)]);
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    read(&mut wallet).await;
    let paid = wallet.pay_request(&request, PayOptions::default()).await;
    assert!(paid.outcome.is_ok(), "{:?}", paid.outcome);
    read(&mut shop).await;
    let sales = shop.payee_activity().await.unwrap();
    let record = sales.first().unwrap().record;
    credits(&mut shop, &record).await;
    assert!(!folder.asked());
}

/// Bob credited the payment before its record moved. Then its proof comes `again`, or one of
/// another payment, to his shop and to a till that joined since: nothing comes back, and nothing
/// is credited. Returns what each tells its host, and the record.
async fn comes_after_the_credit(again: bool) -> (Vec<Vec<Notice>>, [u8; 32]) {
    let (w, mut shop, _wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    let record = sale.record(&mover);
    let proofs = [sale.paid(&w, &shop, 1).await, sale.paid(&w, &shop, 2).await];
    comes_to(&w, &mut shop, &proofs[0]).await;
    let receipt = credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    let mut till = w.join(&w.bob, "till", crate::credit_once::selling()).await;
    let writes = w.record_writes(&w.bob, &record.0);
    let mut told = Vec::new();
    for app in [&mut shop, &mut till] {
        comes_to(&w, app, &proofs[usize::from(!again)]).await;
        assert_eq!(w.record_writes(&w.bob, &record.0), writes);
        credits_no_more(app, &record.0, &receipt).await;
        told.push(app.notices().await.unwrap());
    }
    (told, record.0)
}

/// The proof of a payment credited before its record moved changes nothing when it comes again.
#[tokio::test]
async fn test_history_proof_for_a_moved_credited_payment_changes_nothing() {
    let (told, _) = comes_after_the_credit(true).await;
    assert!(told.iter().all(Vec::is_empty), "{told:?}");
}

/// Nor does the proof of another payment for the same request: it neither brings the record back
/// nor is credited.
#[tokio::test]
async fn test_history_second_payment_of_a_moved_request_is_not_credited() {
    comes_after_the_credit(false).await;
}

/// Such a proof shows that the request was paid twice. The host is told so, as it is while the
/// record is at the Dispatch (Paykit spec 6, "One message per role").
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_second_payment_of_a_moved_request_is_told() {
    let (told, record) = comes_after_the_credit(false).await;
    for told in told {
        let [notice] = &told[..] else {
            panic!("{told:?}");
        };
        assert_eq!(notice.kind, NoticeKind::DuplicatePaymentProof);
        let twice = SettlementSubject::DuplicateProof { record };
        assert_eq!(notice.settlement, Some(twice));
    }
}

/// A proof for a request nobody of bob's ever sent is handled as it always was, whether or not
/// anything of his moved.
#[tokio::test]
async fn test_history_proof_for_an_unknown_request_is_as_before() {
    let mut seen = Vec::new();
    for moved in [false, true] {
        let Late {
            w, mut shop, mover, ..
        } = late().await;
        if !moved {
            // The same, where the history record is all that is missing.
            w.bob.dispatch().drop_record(&mover.history_key()).unwrap();
        }
        let unknown = Sale {
            request: RequestRef {
                payee: w.bob_id(),
                request_hash: [7; 32],
            },
            at_ms: w.clock.now_ms(),
        };
        let proof = unknown.paid(&w, &shop, 3).await;
        read(&mut shop).await;
        let before = shown(&shop).await;
        comes_to(&w, &mut shop, &proof).await;
        assert_eq!(shown(&shop).await, before);
        let waiting = shop.waiting_proofs().await.unwrap().len();
        seen.push((waiting, shop.notices().await.unwrap().len()));
    }
    assert_eq!(seen[0], seen[1]);
}

/// A payment without a request credits by its settlement: once its record moved, the mark still
/// says that it is credited, and no proof of it opens another record.
#[tokio::test]
async fn test_history_moved_payment_without_a_request_is_credited_once() {
    const REUSABLE: &str = "btc-lightning-bolt12";
    let (w, mut shop, mut wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    read(&mut wallet).await;
    let payment = paykit_sdk::UnrequestedPayment::new(w.bob_id(), btc("0.0015"))
        .with_options(PayOptions::default().with_endpoint(endpoint(REUSABLE)));
    let paid = wallet.pay_without_request(payment).await.outcome.unwrap();
    read(&mut shop).await;
    let sales = shop.payee_activity().await.unwrap();
    let record = sales.first().unwrap().record;
    let receipt = credits(&mut shop, &record).await;
    let proof = payee_proof(&w, &mover.value(&record).unwrap());
    let id = paykit_sdk::rail::fake_settlement_id(&proof.proof).unwrap();
    let id = SettlementId::new(id).unwrap();
    let natural = natural_key::payee_payment_record(&endpoint(REUSABLE), id.as_bytes());
    assert_eq!(mover.key(&natural), record);
    assert_eq!(proof.attempt_id, paid.attempt_id());
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, 0)]);
    let mut till = w.join(&w.bob, "till", crate::credit_once::selling()).await;
    for (name, app) in [("shop", &mut shop), ("till", &mut till)] {
        read(app).await;
        w.inject(
            &w.alice,
            "wallet",
            &w.bob,
            &[app.app_id()],
            "paykit.payment_proof",
            vec![],
            proof.clone().to_body(0).unwrap(),
        );
        read(app).await;
        idle(&w, app).await;
        assert!(!mover.holds(&record), "{name}");
        assert!(app.waiting_proofs().await.unwrap().is_empty());
        credits_no_more(app, &record, &receipt).await;
    }
}

/// An app that sells under one label neither finds nor brings back what moved under another: its
/// proof is one for a request it doesn't know.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_proof_is_looked_up_under_its_own_label_alone() {
    let (w, _shop, _wallet) = day_0().await;
    let [ours, theirs] = ["shop1", "shop2"].map(|label| Label::parse(label).unwrap());
    let mut selling = w.labelled_shop("ours", ours.as_str()).await;
    let side = Side::Payee(Some(ours.clone()));
    let mover = Mover::join(&w, &w.bob, "mover", side, &selling);
    let sale = Sale::new(&w, &mut selling).await;
    let record = sale.record(&mover);
    // One proof as the request says, and one that names another label.
    let right = sale.paid_under(&w, &selling, 1, Some(&ours)).await;
    let wrong = sale.paid_under(&w, &selling, 2, Some(&theirs)).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    let mut other = w.labelled_shop("other", theirs.as_str()).await;
    comes_to(&w, &mut other, &wrong).await;
    assert!(!mover.holds(&record.0));
    assert!(shown(&other).await.is_empty());
    let mut till = w.labelled_shop("till", ours.as_str()).await;
    comes_to(&w, &mut till, &right).await;
    assert!(mover.holds(&record.0));
    credits(&mut till, &record.0).await;
}

/// An app whose approval has no Homeserver folder can't tell where the request went: it keeps the
/// proof, puts nothing back, and tells its user no error.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_app_without_the_folder_keeps_the_proof_and_reports_nothing() {
    let Late {
        w,
        shop: _shop,
        mover,
        record,
        proof,
    } = late().await;
    let kept = store();
    let scopes = crate::credit_once::selling();
    let config = PaykitConfig::default();
    let till = w.join_with(&w.bob, "till", scopes, config, Arc::clone(&kept));
    let app_id = till.await.app_id();
    let folder = NoFolder::of(&w);
    let reader = Arc::clone(&folder);
    let mut till = w
        .load_with_homeserver(&w.bob, Arc::clone(&kept), app_id, reader)
        .await;
    w.deliver(&w.alice, "wallet", &w.bob, &[app_id], &proof);
    idle_at(&*folder, &mut till).await;
    assert!(!mover.holds(&record));
    assert!(shown(&till).await.is_empty());
    assert!(till.notices().await.unwrap().is_empty());
    // With the folder the same app finds it: the proof was kept.
    drop(till);
    let whole = Arc::clone(&w.homeserver);
    let mut till = w.load_with_homeserver(&w.bob, kept, app_id, whole).await;
    read(&mut till).await;
    idle(&w, &mut till).await;
    assert!(mover.holds(&record));
}
