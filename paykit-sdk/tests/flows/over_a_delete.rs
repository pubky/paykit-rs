//! A record that another own app deleted, as one that moved it to the Homeserver does (Paykit
//! spec 6.1). A message for it is kept, and nothing written, since the record's file may hold
//! more than the app's copy ("Joining").

use paykit_lib::bodies::PaymentReceipt;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{Notice, NoticeKind, PayOptions, PayOutcome, Paykit};
use pubky_dispatch_client::app::{
    Collection as DispatchCollection, RecordContent, RecordTarget, SharedRecord,
};
use pubky_dispatch_client::testing::{AppSpec, TestSigner};
use pubky_dispatch_core::claims::{ClaimStatus, ClaimView, Outcome};
use pubky_dispatch_core::ops::{IdInputs, OpKind, RecordPut};
use pubky_dispatch_core::sealed::SealedValue;

use crate::common::{endpoint, list_version, reconcile_listed, FinishRestore, World};
use crate::not_here::moved_some;
use crate::paid_after_failure::{self, handed_off_with};
use crate::protected_records::inject_proved_delete;
use crate::provider_loss::executions;
use crate::stored::kept;

fn target(collection: Collection, natural: &[u8]) -> RecordTarget {
    RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.fixed_policy()),
        natural,
    )
}

async fn held(app: &Paykit, target: &RecordTarget) -> SharedRecord {
    let key = app.app().record_key(target).unwrap();
    app.app().shared_record(&key).await.unwrap().unwrap()
}

/// Another own app of `signer`'s deletes the record `app` holds at `natural`, and `app` reads
/// the delete.
pub(crate) async fn moved_away(
    signer: &TestSigner,
    app: &mut Paykit,
    collection: Collection,
    natural: &[u8],
) -> RecordTarget {
    moved_away_by("mover", signer, app, collection, natural).await
}

/// [`moved_away`], by the own app named `mover`, which the identity doesn't have yet.
pub(crate) async fn moved_away_by(
    mover: &str,
    signer: &TestSigner,
    app: &mut Paykit,
    collection: Collection,
    natural: &[u8],
) -> RecordTarget {
    let target = target(collection, natural);
    inject_proved_delete(signer, app, &target, natural, mover).await;
    app.receive(None).await.unwrap();
    let copy = held(app, &target).await;
    assert!(copy.deleted && copy.content.value().is_some(), "{copy:?}");
    assert!(!copy.flagged && !copy.not_taken, "{copy:?}");
    assert_eq!(app.app().alarm(), None);
    target
}

/// How the record of a payment went before its receipt comes, and what the app has of it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Went {
    /// The app keeps its copy over the delete.
    CopyKept,
    /// The app keeps its copy over a delete it can't open yet.
    Unopened,
    /// The app read the delete with no copy of its own.
    NoCopy,
    /// The Dispatch forgot the delete, and the app has nothing but the history record.
    Forgotten,
}

/// What a receipt whose record isn't here leaves as it was: the claim, the app's own entry of
/// the payment, the notices, the record, and the money.
#[derive(Debug, PartialEq)]
struct Unsettled {
    claim: ClaimView,
    entry: serde_json::Value,
    notices: Vec<Notice>,
    record: Option<RecordContent>,
    executions: u64,
}

impl Unsettled {
    /// As `wallet` has it for its payment `attempt`, whose record is at `target`: the method
    /// made it, and its claim still says `failed`.
    async fn of(
        w: &World,
        wallet: &mut Paykit,
        attempt: &AttemptId,
        target: &RecordTarget,
    ) -> Self {
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
        let claim = claim.unwrap().view;
        assert_eq!(claim.status, ClaimStatus::Free);
        let outcome = claim.attempt(&attempt.to_bytes()).unwrap().outcome;
        assert_eq!(outcome, Outcome::Failed);
        let entry = crate::local_state::journal(attempt);
        let entry = crate::local_state::held_json(wallet, &entry).await;
        assert_eq!(entry["d"]["failed_on_claim"], true);
        let notices = wallet.notices().await.unwrap();
        assert!(notices
            .iter()
            .all(|n| n.kind != NoticeKind::PaidAfterFailed));
        let key = wallet.app().record_key(target).unwrap();
        let record = wallet.app().shared_record(&key).await.unwrap();
        assert!(record
            .as_ref()
            .is_none_or(|held| over(held) || held.content == RecordContent::Deleted));
        Self {
            claim,
            entry,
            notices,
            record: record.map(|held| held.content),
            executions: executions(w),
        }
    }
}

/// The hash of the last message `wallet` sent bob: the proof of its payment.
async fn proof_sent(w: &World, wallet: &Paykit) -> [u8; 32] {
    let sent = wallet.app().sent_to(&w.bob_id(), 0, u64::MAX).await;
    sent.unwrap().pop().unwrap().plaintext.hash()
}

/// The method said that a payment failed, and made it after its record had moved. The payee's
/// receipt is kept for the record and settles nothing, since nothing here checks that it
/// confirms the proof that was sent (Paykit spec 7.3).
#[tokio::test]
async fn test_over_a_delete_receipt_of_a_payment_marked_failed_is_only_kept() {
    for went in [
        Went::CopyKept,
        Went::Unopened,
        Went::NoCopy,
        Went::Forgotten,
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let draft = paid_after_failure::undated();
        let (request, attempt) = handed_off_with(&w, &mut wallet, &mut shop, draft).await;
        w.rail.settle(&attempt, false);
        let told = wallet.resume_payments().await.unwrap();
        assert!(matches!(told[..], [PayOutcome::Failed { .. }]), "{told:?}");
        let backup = wallet.backup().await.unwrap();
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        let activity = Collection::PayerActivity;
        let target = match went {
            Went::Unopened => deleted_unopened(&w.alice, &mut wallet, activity, &natural).await,
            _ => moved_away(&w.alice, &mut wallet, activity, &natural).await,
        };
        if matches!(went, Went::NoCopy | Went::Forgotten) {
            if went == Went::Forgotten {
                w.clock.advance_ms(MOVED_AFTER_MS);
                moved_some(&mut wallet, Collection::PayerHistory).await;
                let key = wallet.app().record_key(&target).unwrap();
                w.alice.dispatch().drop_record(&key).unwrap();
            }
            drop(wallet);
            wallet = crate::provider_loss::restored(&w, &backup).await;
            reconcile_listed(&mut wallet).await;
            wallet.finish_restore().await.unwrap();
        }
        w.rail.complete_after_failure(&attempt);
        let paid = wallet.resume_payments().await.unwrap();
        assert!(matches!(paid[..], [PayOutcome::Paid { .. }]), "{paid:?}");
        shop.receive(None).await.unwrap();
        wallet.receive(None).await.unwrap();
        let before = Unsettled::of(&w, &mut wallet, &attempt, &target).await;
        // One for another request.
        receipt_naming(&w, &w.bob, &wallet, attempt, vec![[8; 32], [9; 32]]);
        wallet.receive(None).await.unwrap();
        let after = Unsettled::of(&w, &mut wallet, &attempt, &target).await;
        assert_eq!(after, before, "{went:?}");
        let waiting = kept(&wallet, "pr/").await.len();
        // One for another proof than the one sent.
        let refs = vec![[8; 32], request.request_hash];
        receipt_naming(&w, &w.bob, &wallet, attempt, refs);
        wallet.receive(None).await.unwrap();
        let after = Unsettled::of(&w, &mut wallet, &attempt, &target).await;
        assert_eq!(after, before, "{went:?}");
        assert_eq!(kept(&wallet, "pr/").await.len(), waiting + 1, "{went:?}");
        // The shop's own, which names the proof that was sent.
        let sale = shop.payee_activity().await.unwrap()[0].record;
        assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
        for _ in 0..2 {
            wallet.receive(None).await.unwrap();
            let after = Unsettled::of(&w, &mut wallet, &attempt, &target).await;
            assert_eq!(after, before, "{went:?}");
            let kept = kept(&wallet, "pr/").await.len();
            assert_eq!(kept, waiting + 2, "{went:?}");
        }
    }
}

/// The `shop` of `payee` sends `wallet` a receipt with `refs` that names `attempt`.
fn receipt_naming(
    w: &World,
    payee: &TestSigner,
    wallet: &Paykit,
    attempt: AttemptId,
    refs: Vec<[u8; 32]>,
) {
    let body = PaymentReceipt {
        attempt_id: attempt,
        billing_period: None,
        metadata: None,
        payment_reference: None,
    };
    let body = body.to_body(refs.len()).unwrap();
    let to = [wallet.app_id()];
    w.inject(
        payee,
        "shop",
        &w.alice,
        &to,
        "paykit.payment_receipt",
        refs,
        body,
    );
}

/// A receipt of a payment without a request names the attempt alone. Without the record it is
/// kept and settles nothing, whoever it is from and whatever proof it names (Paykit spec 7.3).
#[tokio::test]
async fn test_over_a_delete_receipt_from_someone_else_settles_nothing() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let sells = paykit_sdk::AppScopes::new().request().build().unwrap();
    let _carol = w.join(&w.carol, "shop", sells).await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let on = PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12"));
    let payment = paykit_sdk::UnrequestedPayment::new(w.bob_id(), crate::common::btc("0.0015"));
    let started = Box::pin(wallet.pay_without_request(payment.with_options(on))).await;
    let attempt = started.outcome.unwrap().attempt_id();
    w.rail.settle(&attempt, false);
    wallet.resume_payments().await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let natural = natural_key::payer_payment_record(&w.alice_id(), &attempt);
    let target = moved_away(&w.alice, &mut wallet, Collection::PayerActivity, &natural).await;
    drop(wallet);
    let mut wallet = crate::provider_loss::restored(&w, &backup).await;
    reconcile_listed(&mut wallet).await;
    wallet.finish_restore().await.unwrap();
    w.rail.complete_after_failure(&attempt);
    let paid = wallet.resume_payments().await.unwrap();
    assert!(matches!(paid[..], [PayOutcome::Paid { .. }]), "{paid:?}");
    wallet.receive(None).await.unwrap();
    let before = Unsettled::of(&w, &mut wallet, &attempt, &target).await;
    let sent = proof_sent(&w, &wallet).await;
    for (at, (payee, proof)) in [(&w.carol, sent), (&w.bob, [8; 32]), (&w.bob, sent)]
        .into_iter()
        .enumerate()
    {
        receipt_naming(&w, payee, &wallet, attempt, vec![proof]);
        wallet.receive(None).await.unwrap();
        let after = Unsettled::of(&w, &mut wallet, &attempt, &target).await;
        assert_eq!(after, before);
        assert_eq!(kept(&wallet, "pr/").await.len(), at + 1);
    }
}

/// Whether `held` is a copy over a delete, one the app can't open yet too.
fn over(held: &SharedRecord) -> bool {
    held.deleted || held.may_be_deleted
}

/// Another own app of `signer`'s deletes the record `app` holds at `natural`, sealed at a data
/// epoch whose key `app` doesn't get: it can't open what has the size of a delete.
async fn deleted_unopened(
    signer: &TestSigner,
    app: &mut Paykit,
    collection: Collection,
    natural: &[u8],
) -> RecordTarget {
    let target = target(collection, natural);
    let before = held(app, &target).await;
    signer.next_doc(|body| body.data_epoch += 1).unwrap();
    let epoch = signer.dispatch().identity_doc().unwrap().data_epoch();
    let read_scope = target.collection.policy.read_scope.as_str();
    let collection = app.app().collection_id(&target.collection.name);
    let blinded_key = app.app().naming_key().record_blind(&collection, natural);
    let key = signer.identity().key().scope_key(epoch, read_scope);
    let own = app.identity();
    let sealed = SealedValue::seal(&key, &own, epoch, read_scope, &before.key, &[]);
    let mover = signer.identity().app_keys("mover");
    signer
        .register_app(&mover, &AppSpec::new(&[read_scope]))
        .unwrap();
    let delete = OpKind::RecordPut(RecordPut {
        key: before.key,
        collection,
        policy: target.collection.policy.clone(),
        expected_version: before.version,
        value_sealed: sealed.unwrap(),
        id_inputs: IdInputs { blinded_key },
    });
    signer.dispatch().app_op(&mover, delete).unwrap();
    // The app gets the keys of the next epoch alone: it can write, but not open the delete.
    signer.next_doc(|body| body.data_epoch += 1).unwrap();
    keys_from(signer, app, epoch + 1);
    app.receive(None).await.unwrap();
    let copy = held(app, &target).await;
    assert!(copy.may_be_deleted && !copy.deleted && copy.content.value().is_some());
    target
}

/// `signer` gives `app` the keys of its data epochs from `first` on.
fn keys_from(signer: &TestSigner, app: &Paykit, first: u64) {
    let cert = app.app().cert().clone();
    crate::unrequested::store_bundle_at(signer, signer.dispatch(), app.app_id(), &cert, first);
}
