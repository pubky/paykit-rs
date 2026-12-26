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
    HistoryWork, Notice, NoticeKind, PayOptions, PayeeStatus, Paykit, PaykitConfig, ReceiptDetails,
    Refusal, RequestRef, SettlementSubject,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::Transport;
use pubky_dispatch_core::message::{Message, MessagePlaintext};
use pubky_dispatch_core::records::DAY_MS;

use super::format::{Kind, Side};
use super::move_order::refused;
use super::mover::{Dated, Mover};
use super::payer::{renew_shop, restored};
use super::{day_0, idle, idle_at, read, works, NoFolder, MONTH_MS};
use crate::common::{
    btc, draft, endpoint, list_version, refuse_writes, request_from, store, FinishRestore,
    ReadHook, World,
};
use crate::credit_once::selling;
use crate::over_a_delete::keys_from;
use crate::paid_twice::told;
use crate::stored::kept;

/// A request of bob's to alice, or, in [`super::losses`], of alice's to bob, payable for a day.
pub(super) struct Sale {
    pub(super) request: RequestRef,
    pub(super) at_ms: u64,
}

impl Sale {
    pub(super) async fn new(w: &World, shop: &mut Paykit) -> Self {
        Self::due(w, shop, None).await
    }

    /// [`Sale::new`], where only a payment made within `within_ms` is credited by itself.
    async fn due(w: &World, shop: &mut Paykit, within_ms: Option<u64>) -> Self {
        // Each has a hash and a date of its own.
        w.clock.advance_ms(1_000);
        let at_ms = w.clock.now_ms();
        let buyer = match shop.identity() == w.bob_id() {
            true => w.alice_id(),
            false => w.bob_id(),
        };
        let mut terms = draft("1", at_ms);
        if let Some(within) = within_ms {
            terms = terms.with_payment_deadline_ms(at_ms + within);
        }
        let request = request_from(shop, buyer, terms).await;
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
pub(super) async fn comes_to(w: &World, app: &mut Paykit, proof: &MessagePlaintext) {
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

/// A request that alice paid and bob credited, and whose record moved a month on. She had paid it
/// twice, and `proof`, that of the second payment, is delivered then.
struct Late {
    w: World,
    shop: Paykit,
    mover: Mover,
    record: [u8; 32],
    proof: MessagePlaintext,
}

async fn late() -> Late {
    let (w, mut shop, _wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    let [first, proof] = [sale.paid(&w, &shop, 1).await, sale.paid(&w, &shop, 2).await];
    comes_to(&w, &mut shop, &first).await;
    let record = sale.record(&mover);
    credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    Late {
        w,
        shop,
        mover,
        record: record.0,
        proof,
    }
}

/// A request that was payable for a day, which alice paid `after_ms` after bob sent it. It is a
/// month later, `proof` wasn't delivered yet, and the record at the Dispatch is an unpaid one.
/// Returns also what a move of it needs.
async fn unpaid(after_ms: u64) -> (Late, Dated) {
    let (w, mut shop, _wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::due(&w, &mut shop, Some(DAY_MS)).await;
    w.clock.advance_ms(after_ms);
    let proof = sale.paid(&w, &shop, 1).await;
    let record = sale.record(&mover);
    w.clock.advance_ms(MONTH_MS);
    let late = Late {
        w,
        shop,
        mover,
        record: record.0,
        proof,
    };
    (late, record)
}

/// [`unpaid`], and its record moved. The shop has its copy.
async fn late_unpaid(after_ms: u64) -> Late {
    let (late, record) = unpaid(after_ms).await;
    late.mover.run(&[record]);
    late
}

/// The proof brings the request's record back, at a shop that has a copy and at a till that has
/// none, and the payment is credited once, as any (Paykit spec 6.1, "A late message or payment").
#[tokio::test]
async fn test_history_late_proof_brings_its_unpaid_request_back() {
    for has_copy in [true, false] {
        let Late {
            w,
            mut shop,
            mover,
            record,
            proof,
        } = late_unpaid(0).await;
        if !has_copy {
            shop = w.join(&w.bob, "till", selling()).await;
        }
        comes_to(&w, &mut shop, &proof).await;
        assert!(mover.has_proof(&record), "has a copy: {has_copy}");
        assert!(kept(&shop, "pr/").await.is_empty());
        assert_eq!(shown(&shop).await[&record], PayeeStatus::ProofReceived);
        let receipt = credits(&mut shop, &record).await;
        assert_eq!(shown(&shop).await[&record], PayeeStatus::Receipted);
        credits_no_more(&mut shop, &record, &receipt).await;
        assert!(shop.notices().await.unwrap().is_empty());
    }
}

/// Alice paid a day after the deadline. The payment isn't credited, as for a request that never
/// moved (Paykit spec 7.1).
#[tokio::test]
async fn test_history_late_proof_of_a_payment_after_the_deadline_is_not_credited() {
    let Late {
        w,
        shop: _shop,
        mover,
        record,
        proof,
    } = late_unpaid(2 * DAY_MS).await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    comes_to(&w, &mut till, &proof).await;
    assert!(mover.has_proof(&record));
    let refused = till.confirm_payment(&record).await;
    let refused = refused.as_ref().err().and_then(|error| error.refusal());
    let outside = matches!(refused, Some(Refusal::PaymentTimeOutside { .. }));
    assert!(outside, "{refused:?}");
    assert_eq!(shown(&till).await[&record], PayeeStatus::ProofReceived);
}

/// Carol sends the proof of a request that bob sent to alice. It is none of hers: the record stays
/// in its file, and alice's own proof brings it back later.
#[tokio::test]
async fn test_history_late_proof_of_a_stranger_brings_nothing_back() {
    let Late {
        w,
        shop: _shop,
        mover,
        record,
        proof,
    } = late_unpaid(0).await;
    let _hers = w.join(&w.carol, "wallet", super::losses::paying()).await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    let message = Message::parse(proof.json(), paykit_lib::kinds::OPAQUE_MEMBERS).unwrap();
    let (kind, refs) = ("paykit.payment_proof", message.refs);
    let hers = w.sign_as(&w.carol, "wallet", &w.bob, kind, refs, message.body);
    w.deliver(&w.carol, "wallet", &w.bob, &[till.app_id()], &hers);
    idle(&w, &mut till).await;
    assert!(!mover.holds(&record));
    comes_to(&w, &mut till, &proof).await;
    assert!(mover.has_proof(&record));
}

/// What held the proof up in the shop before the request's record was deleted.
#[derive(Clone, Copy, Debug, PartialEq)]
enum HeldUp {
    /// The answer to its write, which wasn't applied.
    Unanswered,
    /// The refusal of its write, and of the next one.
    Refused,
}

/// The shop read the proof while the record was still here, and couldn't write it there. The
/// record is deleted then, and the proof, wherever the shop keeps it, brings it back.
#[tokio::test]
async fn test_history_late_proof_that_was_held_up_brings_its_request_back() {
    for by in [HeldUp::Unanswered, HeldUp::Refused] {
        let (late, record) = unpaid(0).await;
        let Late {
            w,
            mut shop,
            mover,
            proof,
            ..
        } = late;
        read(&mut shop).await;
        let begun = mover.begin(&[record]);
        let root = mover.write(&begun);
        let history = mover.point(&begun, &root).unwrap();
        read(&mut shop).await;
        // Its receive key is a month old: the next write is the proof's only with a new one.
        shop.app_mut().rotate().await.unwrap();
        shop.app_mut().flush_cursor().await.unwrap();
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
        let waits = match by {
            HeldUp::Unanswered => {
                let (path, after) = ("/ops".into(), 0);
                let dispatch = w.bob.dispatch();
                dispatch.fail_next(Fault::Unanswered { path, after });
                shop.receive(None).await.unwrap_err();
                "pr/"
            }
            HeldUp::Refused => {
                refuse_writes(&w.bob, 2);
                shop.receive(None).await.unwrap();
                "se/"
            }
        };
        assert!(!mover.has_proof(&record.0), "{by:?}");
        mover.delete(&begun, 0, history).unwrap();
        read(&mut shop).await;
        assert_eq!(kept(&shop, waits).await.len(), 1, "{by:?}");
        idle(&w, &mut shop).await;
        // A message whose write was refused is placed by the next receive, as ever.
        read(&mut shop).await;
        assert!(mover.has_proof(&record.0), "{by:?}");
        for waits in ["pr/", "se/"] {
            assert!(kept(&shop, waits).await.is_empty(), "{by:?}");
        }
        let receipt = credits(&mut shop, &record.0).await;
        credits_no_more(&mut shop, &record.0, &receipt).await;
    }
}

/// The Homeserver is away already when the proof comes, for longer than one call. The shop may not
/// be able to check who sent it then. The proof isn't lost: once the Homeserver is back, the same
/// delivery brings the record back.
#[tokio::test]
async fn test_history_late_proof_that_comes_while_the_homeserver_is_away_is_credited() {
    let Late {
        w,
        mut shop,
        mover,
        record,
        proof,
    } = late_unpaid(0).await;
    w.homeserver.set_down(true);
    w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
    for _ in 0..3 {
        idle(&w, &mut shop).await;
        w.clock.advance_ms(DAY_MS);
    }
    assert!(!mover.holds(&record));
    assert!(shop.notices().await.unwrap().is_empty());
    w.homeserver.set_down(false);
    idle(&w, &mut shop).await;
    assert!(mover.has_proof(&record));
    let receipt = credits(&mut shop, &record).await;
    credits_no_more(&mut shop, &record, &receipt).await;
}

/// While the Homeserver is away, or the file is lost, the shop can't tell what it held. It writes
/// nothing and keeps the proof, and its user credits it only having seen that it may already be
/// credited. Once the file comes, the record comes back.
#[tokio::test]
async fn test_history_late_proof_of_an_unpaid_request_waits_for_its_file() {
    for away in [true, false] {
        let Late {
            w,
            mut shop,
            mover,
            record,
            proof,
        } = late_unpaid(0).await;
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
        read(&mut shop).await;
        match away {
            true => w.homeserver.set_down(true),
            false => {
                let file = mover.files_of(&mover.root().unwrap(), &record)[0];
                mover.lose(Kind::Records, &file);
            }
        }
        idle(&w, &mut shop).await;
        assert!(!mover.holds(&record), "away: {away}");
        assert_eq!(kept(&shop, "pr/").await.len(), 1);
        let plain = shop.confirm_payment(&record).await;
        let refused = plain.as_ref().err().and_then(|error| error.refusal());
        assert_eq!(refused, Some(&Refusal::MaybeCredited), "{plain:?}");
        if away {
            w.homeserver.set_down(false);
            idle(&w, &mut shop).await;
            assert!(mover.has_proof(&record));
            credits(&mut shop, &record).await;
        } else {
            let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
            let credit = shop.confirm_payment_with(&record, seen).await.unwrap();
            assert!(credit.is_some());
        }
        assert_eq!(shown(&shop).await[&record], PayeeStatus::Receipted);
    }
}

/// The till and the shop get the proof at the same time, and each goes by what it read before the
/// other wrote. One of them brings the record back, and the payment has one receipt, also where the
/// shop's user credits it by hand meanwhile.
#[tokio::test]
async fn test_history_late_proof_at_two_apps_is_credited_once() {
    let Late {
        w,
        mut shop,
        mover,
        record,
        proof,
    } = late_unpaid(0).await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    for app in [&mut shop, &mut till] {
        w.deliver(&w.alice, "wallet", &w.bob, &[app.app_id()], &proof);
        read(app).await;
    }
    for app in [&mut till, &mut shop] {
        works(&*w.homeserver, app, HistoryWork::idle()).await;
    }
    assert!(mover.has_proof(&record));
    let mut receipts = BTreeSet::from([credits(&mut till, &record).await]);
    let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let by_hand = shop.confirm_payment_with(&record, seen).await;
    receipts.extend(by_hand.ok().flatten());
    for app in [&mut shop, &mut till] {
        idle(&w, app).await;
        receipts.extend(app.confirm_payment(&record).await.unwrap());
        assert_eq!(shown(app).await[&record], PayeeStatus::Receipted);
        assert!(kept(app, "pr/").await.is_empty());
        assert!(app.notices().await.unwrap().is_empty());
    }
    assert_eq!(receipts.len(), 1);
}

/// Alice paid the request twice. The till has the second proof and has read the first file, where the
/// request is unpaid, when the shop brings it back with the first proof and credits it, and it moves
/// again. The till, which goes by what it read, writes the older record over neither, and the
/// payments have one receipt (Paykit spec 6, "One message per role"; 6.1, "Joining").
#[tokio::test]
async fn test_history_late_proof_brings_nothing_back_over_a_later_credit() {
    let (w, mut shop, _wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::due(&w, &mut shop, Some(DAY_MS)).await;
    let [first, second] = [sale.paid(&w, &shop, 1).await, sale.paid(&w, &shop, 2).await];
    let record = sale.record(&mover);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    let mut till = w.join(&w.bob, "till", selling()).await;
    w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &second);
    read(&mut till).await;
    comes_to(&w, &mut shop, &first).await;
    let receipt = credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    works(&*w.homeserver, &mut till, HistoryWork::idle()).await;
    assert!(!mover.holds(&record.0));
    renew_shop(&w);
    for _ in 0..2 {
        credits_no_more(&mut till, &record.0, &receipt).await;
        idle(&w, &mut till).await;
    }
    assert!(!mover.holds(&record.0));
}

/// The file is written and listed, and the proof comes before the record is deleted. It goes into
/// the record that is still here, so the delete is refused, and the file's older copy changes
/// nothing about the credit, before or after the record moves again.
#[tokio::test]
async fn test_history_proof_before_the_delete_of_its_request_is_credited_once() {
    let (late, record) = unpaid(0).await;
    let Late {
        w,
        mut shop,
        mover,
        proof,
        ..
    } = late;
    let begun = mover.begin(&[record]);
    let root = mover.write(&begun);
    let history = mover.point(&begun, &root).unwrap();
    comes_to(&w, &mut shop, &proof).await;
    assert!(refused(mover.delete(&begun, 0, history)));
    assert!(mover.has_proof(&record.0));
    let receipt = credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    renew_shop(&w);
    let mut till = w.join(&w.bob, "till", selling()).await;
    for app in [&mut shop, &mut till] {
        comes_to(&w, app, &proof).await;
        credits_no_more(app, &record.0, &receipt).await;
        assert!(!mover.holds(&record.0));
        assert!(kept(app, "pr/").await.is_empty());
    }
}

/// The shop has read the proof, and the record is deleted before the shop writes it there. The
/// proof isn't lost with the refused write: it brings the record back.
#[tokio::test]
async fn test_history_proof_read_before_the_delete_of_its_request_is_credited_once() {
    let (late, record) = unpaid(0).await;
    let Late {
        w, mover, proof, ..
    } = late;
    let on = store();
    let config = PaykitConfig::default();
    let till = w.join_with(&w.bob, "till", selling(), config, Arc::clone(&on));
    let till_id = till.await.app_id();
    let reads = Arc::new(ReadHook::new(Arc::clone(&w.router)));
    let through = Arc::clone(&reads) as Arc<dyn Transport>;
    let mut till = w.load_with_transport(&w.bob, on, till_id, through).await;
    read(&mut till).await;
    let mover = Arc::new(mover);
    let begun = mover.begin(&[record]);
    let root = mover.write(&begun);
    let history = mover.point(&begun, &root).unwrap();
    w.deliver(&w.alice, "wallet", &w.bob, &[till_id], &proof);
    let moves = Arc::clone(&mover);
    reads.after_read("/feed", move || moves.delete(&begun, 0, history).unwrap());
    read(&mut till).await;
    assert!(reads.fired());
    assert!(!mover.holds(&record.0));
    idle(&w, &mut till).await;
    assert!(mover.has_proof(&record.0));
    let receipt = credits(&mut till, &record.0).await;
    credits_no_more(&mut till, &record.0, &receipt).await;
}

/// The shop can't write while it waits for the key of a new data epoch. It goes on reading, and brings
/// the request back once the key comes.
#[tokio::test]
async fn test_history_late_proof_waits_for_the_key_its_request_is_sealed_with() {
    let Late {
        w,
        mut shop,
        record,
        proof,
        ..
    } = late_unpaid(0).await;
    w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
    read(&mut shop).await;
    let epoch = shop.app().data_epoch() + 1;
    w.bob.next_doc(|body| body.data_epoch = epoch).unwrap();
    shop.app_mut().refresh_identity().await.unwrap();
    works(&*w.homeserver, &mut shop, HistoryWork::idle()).await;
    shop.receive(None).await.unwrap();
    assert_eq!(kept(&shop, "pr/").await.len(), 1);
    keys_from(&w.bob, &shop, epoch);
    idle(&w, &mut shop).await;
    assert!(kept(&shop, "pr/").await.is_empty());
    credits(&mut shop, &record).await;
}

/// The shop is reading the index, or a file, for another request when this one moves, so what it
/// has read doesn't list it. The proof that comes then waits for the index of now, whichever answer
/// the shop had last.
#[tokio::test]
async fn test_history_late_proof_waits_for_the_index_that_lists_its_request() {
    for answers in 0..3 {
        let (w, mut shop, _wallet) = day_0().await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        let other = Sale::new(&w, &mut shop).await;
        let sale = Sale::new(&w, &mut shop).await;
        let [first, second] = [
            other.paid(&w, &shop, 1).await,
            other.paid(&w, &shop, 2).await,
        ];
        let proof = sale.paid(&w, &shop, 3).await;
        comes_to(&w, &mut shop, &first).await;
        let [other, record] = [other.record(&mover), sale.record(&mover)];
        credits(&mut shop, &other.0).await;
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[other]);
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &second);
        read(&mut shop).await;
        let mut work = HistoryWork::idle();
        for _ in 0..answers {
            let step = shop.next_history_step(&mut work).await.unwrap().unwrap();
            let answer = step.run(&*w.homeserver).await;
            shop.finish_history_step(&mut work, answer).await.unwrap();
        }
        let step = shop.next_history_step(&mut work).await.unwrap().unwrap();
        let answer = step.run(&*w.homeserver).await;
        mover.run(&[record]);
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
        read(&mut shop).await;
        shop.finish_history_step(&mut work, answer).await.unwrap();
        works(&*w.homeserver, &mut shop, work).await;
        idle(&w, &mut shop).await;
        assert!(mover.has_proof(&record.0), "after {answers} answers");
        assert!(kept(&shop, "pr/").await.is_empty());
        let receipt = credits(&mut shop, &record.0).await;
        credits_no_more(&mut shop, &record.0, &receipt).await;
        assert!(!mover.holds(&other.0));
    }
}

/// A shop restored from a backup that has the request unpaid brings it back too, and credits the
/// payment once.
#[tokio::test]
async fn test_history_restore_late_proof_brings_its_unpaid_request_back() {
    let Late {
        w,
        mut shop,
        mover,
        record,
        proof,
    } = late_unpaid(0).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = restored(&w, &w.bob, &backup).await;
    read(&mut shop).await;
    shop.finish_restore().await.unwrap();
    comes_to(&w, &mut shop, &proof).await;
    assert!(mover.has_proof(&record));
    let receipt = credits(&mut shop, &record).await;
    credits_no_more(&mut shop, &record, &receipt).await;
}

/// A shop restored from a backup of before the credit has the request unpaid, whose record moved
/// since. The proof it reads again credits nothing, and the user sees the payment credited, as the
/// file has it.
#[tokio::test]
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

/// The same without its Homeserver: the settlement's mark says that this proof is credited. The
/// tablet, whose copy has the proof, shows the payment credited, and so does a shop restored from a
/// backup made with the proof. One from before has nothing of it and shows nothing to credit.
/// Nobody is told that the proof was given up.
#[tokio::test]
async fn test_history_proof_credited_by_its_mark_is_never_shown_as_open() {
    let (w, mut shop, _wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    let asked = shop.backup().await.unwrap();
    let proof = sale.paid(&w, &shop, 1).await;
    comes_to(&w, &mut shop, &proof).await;
    // Bob credits it by an app of his after this shop read the proof, before its next backup.
    let proven = shop.backup().await.unwrap();
    let mut tablet = w.join(&w.bob, "tablet", selling()).await;
    read(&mut tablet).await;
    let record = sale.record(&mover);
    let receipt = credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    drop(shop);
    // The tablet, off since before the credit, keeps its copy with the proof over the delete.
    let before = shown(&tablet).await;
    assert_eq!(before[&record.0], PayeeStatus::ProofReceived);
    w.homeserver.set_down(true);
    read(&mut tablet).await;
    assert_eq!(shown(&tablet).await[&record.0], PayeeStatus::Receipted);
    let credited = Some(PayeeStatus::Receipted);
    for (backup, shows) in [(&asked, None), (&proven, credited)] {
        w.homeserver.set_down(false);
        let mut shop = restored(&w, &w.bob, backup).await;
        read(&mut shop).await;
        shop.finish_restore().await.unwrap();
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
        read(&mut shop).await;
        w.homeserver.set_down(true);
        idle(&w, &mut shop).await;
        assert!(kept(&shop, "pr/").await.is_empty());
        assert_eq!(shown(&shop).await.remove(&record.0), shows);
        credits_no_more(&mut shop, &record.0, &receipt).await;
        // Nor by hand, over the doubt.
        let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
        let again = shop.confirm_payment_with(&record.0, seen).await;
        assert!(!matches!(again, Ok(Some(_))), "{again:?}");
        w.clock.advance_ms(MONTH_MS);
        read(&mut shop).await;
        assert_eq!(shown(&shop).await.remove(&record.0), shows);
        let told = shop.notices().await.unwrap();
        assert!(told.is_empty(), "{told:?}");
    }
    assert!(!mover.holds(&record.0));
}

/// The tablet, off since before the payment, keeps its unpaid copy over the delete, and the proof
/// while neither the file nor the payment method answers. Once the method names the settlement, its
/// mark refuses the credit by hand, also over the doubt, and the next read gives the proof up.
#[tokio::test]
async fn test_history_proof_credited_by_its_mark_is_never_credited_by_hand() {
    let (w, mut shop, _wallet) = day_0().await;
    let mut tablet = w.join(&w.bob, "tablet", selling()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    read(&mut tablet).await;
    let proof = sale.paid(&w, &shop, 1).await;
    comes_to(&w, &mut shop, &proof).await;
    let record = sale.record(&mover);
    let receipt = credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    w.rail.settlement_not_now(true);
    w.deliver(&w.alice, "wallet", &w.bob, &[tablet.app_id()], &proof);
    read(&mut tablet).await;
    w.homeserver.set_down(true);
    idle(&w, &mut tablet).await;
    let before = shown(&tablet).await;
    assert_eq!(before[&record.0], PayeeStatus::ProofReceived);
    w.rail.settlement_not_now(false);
    assert!(!shown(&tablet).await.contains_key(&record.0));
    credits_no_more(&mut tablet, &record.0, &receipt).await;
    let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let again = tablet.confirm_payment_with(&record.0, seen).await;
    assert!(!matches!(again, Ok(Some(_))), "{again:?}");
    read(&mut tablet).await;
    assert!(!shown(&tablet).await.contains_key(&record.0));
}

/// Alice paid the request twice, and the proof of the second payment comes to the tablet, which has
/// an unpaid copy over the delete, while the Homeserver is away. Before its user credits that by
/// hand, the file is read, which says that the request is credited: she isn't asked to confirm the
/// doubt, and nothing is credited (Paykit spec 6.1, "Here counts").
#[tokio::test]
async fn test_history_kept_proof_is_looked_up_before_a_credit_by_hand() {
    let (w, mut shop, _wallet) = day_0().await;
    let mut tablet = w.join(&w.bob, "tablet", selling()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    read(&mut tablet).await;
    let [first, second] = [sale.paid(&w, &shop, 1).await, sale.paid(&w, &shop, 2).await];
    comes_to(&w, &mut shop, &first).await;
    let record = sale.record(&mover);
    credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    w.deliver(&w.alice, "wallet", &w.bob, &[tablet.app_id()], &second);
    read(&mut tablet).await;
    w.homeserver.set_down(true);
    idle(&w, &mut tablet).await;
    let before = shown(&tablet).await;
    assert_eq!(before[&record.0], PayeeStatus::ProofReceived);
    w.homeserver.set_down(false);
    let work = HistoryWork::before_credit(&record.0);
    works(&*w.homeserver, &mut tablet, work).await;
    let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let again = tablet.confirm_payment_with(&record.0, seen).await;
    assert!(!matches!(again, Ok(Some(_))), "{again:?}");
    assert_eq!(told(&w, &tablet).await, [record.0]);
    // Its list shows what it read, before any idle time.
    assert_eq!(shown(&tablet).await[&record.0], PayeeStatus::Receipted);
    assert!(!mover.holds(&record.0));
}

/// The tablet keeps the proofs of three requests that moved, over its copies of them, when bob
/// credits a payment whose record is here. What it reads before that doesn't grow with them.
#[tokio::test]
async fn test_history_credit_of_a_record_here_reads_no_kept_proof() {
    let (w, mut shop, _wallet) = day_0().await;
    let mut tablet = w.join(&w.bob, "tablet", selling()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let mut sales = Vec::new();
    for attempt in [1, 3, 5] {
        sales.push((attempt, Sale::new(&w, &mut shop).await));
    }
    read(&mut tablet).await;
    let (mut moved, mut late) = (Vec::new(), Vec::new());
    for (attempt, sale) in sales {
        let first = sale.paid(&w, &shop, attempt).await;
        late.push(sale.paid(&w, &shop, attempt + 1).await);
        comes_to(&w, &mut shop, &first).await;
        let record = sale.record(&mover);
        credits(&mut shop, &record.0).await;
        moved.push(record);
    }
    let here = Sale::new(&w, &mut shop).await;
    let proof = here.paid(&w, &shop, 7).await;
    comes_to(&w, &mut shop, &proof).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&moved);
    let here = here.record(&mover).0;
    let mut reads = Vec::new();
    for proofs in [&late[..0], &late[..]] {
        for proof in proofs {
            w.deliver(&w.alice, "wallet", &w.bob, &[tablet.app_id()], proof);
        }
        read(&mut tablet).await;
        assert_eq!(kept(&tablet, "pr/").await.len(), proofs.len());
        let before = tablet.activity_reads();
        let work = HistoryWork::before_credit(&here);
        works(&*w.homeserver, &mut tablet, work).await;
        reads.push(tablet.activity_reads() - before);
    }
    assert_eq!(reads[1], reads[0]);
    credits(&mut tablet, &here).await;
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

/// The tablet's copy is from before any payment, and the proof of a second one comes while bob's
/// Homeserver is away. The payment may be credited already, so the tablet writes nothing: its user
/// credits it by hand, having seen that.
#[tokio::test]
async fn test_history_late_proof_of_a_deleted_record_is_credited_only_by_hand() {
    let (w, mut shop, _wallet) = day_0().await;
    let mut tablet = w.join(&w.bob, "tablet", selling()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    read(&mut tablet).await;
    let [first, second] = [sale.paid(&w, &shop, 1).await, sale.paid(&w, &shop, 2).await];
    comes_to(&w, &mut shop, &first).await;
    let record = sale.record(&mover);
    credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    read(&mut tablet).await;
    // Its record isn't unpaid business any more, and nobody is warned of the delete.
    assert!(!shown(&tablet).await.contains_key(&record.0));
    assert!(tablet.app().flagged_writes().await.unwrap().is_empty());
    w.deliver(&w.alice, "wallet", &w.bob, &[tablet.app_id()], &second);
    read(&mut tablet).await;
    w.homeserver.set_down(true);
    idle(&w, &mut tablet).await;
    assert!(!mover.holds(&record.0));
    let plain = tablet.confirm_payment(&record.0).await;
    let refused = plain.as_ref().err().and_then(|error| error.refusal());
    assert_eq!(refused, Some(&Refusal::MaybeCredited), "{plain:?}");
    let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let credit = tablet.confirm_payment_with(&record.0, seen).await.unwrap();
    assert!(credit.is_some());
    assert_eq!(shown(&tablet).await[&record.0], PayeeStatus::Receipted);
}

/// A till that holds nothing of the request can't tell while the Homeserver is away, or the file is
/// gone: it keeps the proof and says nothing. Once it can read the file it tells bob of the second
/// payment, and is done with the proof.
#[tokio::test]
async fn test_history_late_proof_waits_while_its_file_cant_be_read() {
    for away in [true, false] {
        let Late {
            w,
            shop: _shop,
            mover,
            record,
            proof,
        } = late().await;
        let on = store();
        let config = PaykitConfig::default();
        let till = w.join_with(&w.bob, "till", selling(), config, Arc::clone(&on));
        let mut till = till.await;
        let file = mover.files_of(&mover.root().unwrap(), &record)[0];
        let bytes = mover.stored(Kind::Records, &file);
        w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &proof);
        read(&mut till).await;
        match away {
            true => w.homeserver.set_down(true),
            false => mover.lose(Kind::Records, &file),
        }
        idle(&w, &mut till).await;
        // For less than the 30 days a message is kept.
        w.clock.advance_ms(29 * DAY_MS);
        read(&mut till).await;
        idle(&w, &mut till).await;
        assert_eq!(kept(&till, "pr/").await.len(), 1, "away: {away}");
        assert!(told(&w, &till).await.is_empty());
        if away {
            w.homeserver.set_down(false);
        } else {
            // A lost file is asked for once each time the app is opened.
            mover.keep(Kind::Records, &file, bytes);
            let app_id = till.app_id();
            drop(till);
            let folder = Arc::clone(&w.homeserver);
            till = w.load_with_homeserver(&w.bob, on, app_id, folder).await;
        }
        idle(&w, &mut till).await;
        assert!(kept(&till, "pr/").await.is_empty(), "away: {away}");
        assert_eq!(told(&w, &till).await, [record]);
        assert!(!mover.holds(&record));
    }
}

/// A request moved unpaid, came back with its proof, and moved again once it was credited. It is
/// in two files, and the one with the receipt counts, though the other comes first: no app
/// credits the payment again.
#[tokio::test]
async fn test_history_record_in_two_files_counts_with_all_they_hold() {
    let Late {
        w,
        shop: _shop,
        mover,
        record,
        proof,
    } = late_unpaid(0).await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    comes_to(&w, &mut till, &proof).await;
    let receipt = credits(&mut till, &record).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, 0)]);
    assert_eq!(mover.moved(&record).len(), 2);
    let mut later = w.join(&w.bob, "later", selling()).await;
    for app in [&mut till, &mut later] {
        comes_to(&w, app, &proof).await;
        assert!(!mover.holds(&record));
        credits_no_more(app, &record, &receipt).await;
    }
}

/// A till that joined after an expired request moved knows it from its file alone, and shows it so. A
/// late proof brings the record back, and the till shows the payment with it, once.
#[tokio::test]
async fn test_history_late_proof_of_a_request_known_from_its_file_is_shown_once() {
    let Late {
        w,
        shop: _shop,
        mover,
        record,
        proof,
    } = late_unpaid(0).await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    idle(&w, &mut till).await;
    assert_eq!(shown(&till).await[&record], PayeeStatus::Requested);
    assert_eq!(till.app().shared_record(&record).await.unwrap(), None);
    comes_to(&w, &mut till, &proof).await;
    assert!(mover.has_proof(&record));
    let sales = till.payee_activity().await.unwrap();
    assert_eq!((sales.len(), sales.left_out, sales.not_loaded), (1, 0, 0));
    assert_eq!(sales[0].record, record);
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
    assert!(till.waiting_proofs().await.unwrap().is_empty());
    let receipt = credits(&mut till, &record).await;
    credits_no_more(&mut till, &record, &receipt).await;
    assert_eq!(till.payee_activity().await.unwrap().len(), 1);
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

/// A proof of another payment for the same request shows that it was paid twice. The host is told
/// so, as it is while the record is at the Dispatch (Paykit spec 6, "One message per role").
#[tokio::test]
async fn test_history_proof_of_another_payment_of_a_moved_request_is_told() {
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

/// The tablet's copy has the first payment's proof, and no receipt yet. The second one's tells bob
/// at once, before his Homeserver is read (Paykit spec 6, "One message per role"). The first proof
/// again is no second payment, and neither is one that carol sends for alice's request.
#[tokio::test]
async fn test_history_second_payment_of_a_moved_request_is_told() {
    let (w, mut shop, _wallet) = day_0().await;
    let mut tablet = w.join(&w.bob, "tablet", selling()).await;
    let _hers = w.join(&w.carol, "wallet", super::losses::paying()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    let [first, second] = [sale.paid(&w, &shop, 1).await, sale.paid(&w, &shop, 2).await];
    comes_to(&w, &mut shop, &first).await;
    read(&mut tablet).await;
    let record = sale.record(&mover);
    credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    let message = Message::parse(second.json(), paykit_lib::kinds::OPAQUE_MEMBERS).unwrap();
    let (kind, refs) = ("paykit.payment_proof", message.refs);
    let hers = w.sign_as(&w.carol, "wallet", &w.bob, kind, refs, message.body);
    w.deliver(&w.carol, "wallet", &w.bob, &[tablet.app_id()], &hers);
    w.deliver(&w.alice, "wallet", &w.bob, &[tablet.app_id()], &first);
    read(&mut tablet).await;
    assert!(told(&w, &tablet).await.is_empty());
    w.deliver(&w.alice, "wallet", &w.bob, &[tablet.app_id()], &second);
    read(&mut tablet).await;
    assert_eq!(told(&w, &tablet).await, [record.0]);
    idle(&w, &mut tablet).await;
    assert!(kept(&tablet, "pr/").await.is_empty());
    // An app that joins now learns only from the file who was asked to pay.
    let mut later = w.join(&w.bob, "later", selling()).await;
    w.deliver(&w.carol, "wallet", &w.bob, &[later.app_id()], &hers);
    idle(&w, &mut later).await;
    assert!(told(&w, &later).await.is_empty());
    assert_eq!(kept(&later, "pr/").await.len(), 1);
    assert!(!mover.holds(&record.0));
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
        idle(&w, &mut shop).await;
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

/// An app that sells under one label doesn't find what moved under another: its proof is one for a
/// request it doesn't know.
#[tokio::test]
async fn test_history_proof_is_looked_up_under_its_own_label_alone() {
    let (w, _shop, _wallet) = day_0().await;
    let [ours, theirs] = ["shop1", "shop2"].map(|label| Label::parse(label).unwrap());
    let mut selling = w.labelled_shop("ours", ours.as_str()).await;
    let side = Side::Payee(Some(ours.clone()));
    let mover = Mover::join(&w, &w.bob, "mover", side, &selling);
    let sale = Sale::new(&w, &mut selling).await;
    let record = sale.record(&mover);
    let first = sale.paid_under(&w, &selling, 1, Some(&ours)).await;
    comes_to(&w, &mut selling, &first).await;
    credits(&mut selling, &record.0).await;
    // Of two more, one as the request says, and one that names another label.
    let right = sale.paid_under(&w, &selling, 2, Some(&ours)).await;
    let wrong = sale.paid_under(&w, &selling, 3, Some(&theirs)).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    let mut other = w.labelled_shop("other", theirs.as_str()).await;
    comes_to(&w, &mut other, &wrong).await;
    assert!(told(&w, &other).await.is_empty());
    assert!(shown(&other).await.is_empty());
    let mut till = w.labelled_shop("till", ours.as_str()).await;
    comes_to(&w, &mut till, &right).await;
    assert_eq!(told(&w, &till).await, [record.0]);
}

/// An app whose approval has no Homeserver folder can't tell where the request went: it keeps the
/// proof, and tells its user nothing.
#[tokio::test]
async fn test_history_app_without_the_folder_keeps_the_proof_and_reports_nothing() {
    let Late {
        w,
        shop: _shop,
        mover,
        record,
        proof,
    } = late().await;
    let on = store();
    let scopes = crate::credit_once::selling();
    let config = PaykitConfig::default();
    let till = w.join_with(&w.bob, "till", scopes, config, Arc::clone(&on));
    let app_id = till.await.app_id();
    let folder = NoFolder::of(&w);
    let reader = Arc::clone(&folder);
    let mut till = w
        .load_with_homeserver(&w.bob, Arc::clone(&on), app_id, reader)
        .await;
    w.deliver(&w.alice, "wallet", &w.bob, &[app_id], &proof);
    idle_at(&*folder, &mut till).await;
    assert!(!mover.holds(&record));
    assert!(shown(&till).await.is_empty());
    assert!(till.notices().await.unwrap().is_empty());
    // With the folder the same app finds it: the proof was kept.
    drop(till);
    let whole = Arc::clone(&w.homeserver);
    let mut till = w.load_with_homeserver(&w.bob, on, app_id, whole).await;
    idle(&w, &mut till).await;
    assert_eq!(told(&w, &till).await, [record]);
}
