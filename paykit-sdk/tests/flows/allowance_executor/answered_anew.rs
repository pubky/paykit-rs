//! An answer to a proposal whose first try didn't get through (Paykit spec 8.3.1): the same
//! signed answer is prepared again beside the earlier writes, which stay until the Dispatch
//! shows what applied. Every one of them deletes the proposal at the version it answers, so
//! the Dispatch applies one at most, and whichever it is, its message goes out and the user
//! sees it. After the user said no, nothing is paid by itself, whichever answer applied.

use std::sync::Arc;

use paykit_lib::records::PendingAllowanceRecord;
use paykit_lib::Collection;
use paykit_sdk::{
    AllowanceRole, AllowanceStatus, AppScopes, NoticeKind, PayOutcome, Paykit, PaykitBackup,
    PaykitError, Refusal,
};
use pubky_dispatch_client::app::{AppError, Delivery, HeldCursor, RecordTarget, UserConfirmed};
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::records::AppCert;

use super::{
    finish_restored_reconciliation, next_data_epoch, pays_under, restore_funded_wallet, terms,
};
use crate::common::{kept_keys, share_keys, store, FailNextKeep, World};

/// What the user does with a proposal.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    Accept,
    Reject,
}

impl Answer {
    async fn give(self, payer: &mut Paykit, key: &[u8; 32]) -> paykit_sdk::Result<String> {
        match self {
            Self::Accept => {
                Box::pin(payer.accept_executable_allowance(key, UserConfirmed::new())).await
            }
            Self::Reject => Box::pin(payer.reject_allowance(key)).await,
        }
    }
}

/// Alice's wallet on `storage` holds a proposal of bob's shop: both, and the Allowance's key.
async fn proposed_to_alice(
    world: &World,
    storage: Arc<dyn StateStore>,
) -> (Paykit, Paykit, [u8; 32]) {
    let (mut payer, mut shop) = Box::pin(introduced(world, storage)).await;
    let to = payer.identity();
    Box::pin(shop.propose_allowance(to, AllowanceRole::Allowee, terms()))
        .await
        .unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let key = payer.allowances().await.unwrap().entries[0].record;
    (payer, shop, key)
}

/// Alice's wallet on `storage` and bob's shop, each a contact of the other.
async fn introduced(world: &World, storage: Arc<dyn StateStore>) -> (Paykit, Paykit) {
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let config = Default::default();
    let mut payer =
        Box::pin(world.join_with(&world.alice, "wallet", scopes, config, storage)).await;
    let sells = AppScopes::new().allowance().request().build().unwrap();
    let mut shop = Box::pin(world.join(&world.bob, "shop", sells)).await;
    payer.app_mut().invite(&shop.identity()).await.unwrap();
    shop.app_mut().invite(&payer.identity()).await.unwrap();
    world.rail.set_history_payer(payer.identity());
    (payer, shop)
}

/// The Dispatch refuses the next batch for good.
fn refuse_next_batch(world: &World) {
    refuse_next_batch_with(world, ErrorCode::BadRequest);
}

/// The Dispatch refuses the next batch with `code`.
fn refuse_next_batch_with(world: &World, code: ErrorCode) {
    let current = match code {
        ErrorCode::QuotaExceeded => serde_json::json!({ "limit": "storage" }),
        _ => serde_json::Value::Null,
    };
    world.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code,
        current,
    });
}

/// The Dispatch doesn't answer the next batch, which it didn't apply: the client keeps it.
fn leave_next_batch_unanswered(world: &World) {
    world.alice.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
}

/// Alice's wallet, which held `cert`, restored from `backup` onto `storage`, its reconciliation
/// finished. Its signer gives it the key of a data epoch newer than the backup's.
async fn restored_on(
    world: &World,
    storage: Arc<dyn StateStore>,
    backup: &PaykitBackup,
    cert: &AppCert,
) -> Paykit {
    if world.alice.dispatch().identity_doc().unwrap().data_epoch() > 1 {
        crate::unrequested::store_bundle(world, cert.app_id(), cert);
    }
    let mut wallet = Box::pin(restore_funded_wallet(world, storage, backup)).await;
    Box::pin(finish_restored_reconciliation(&mut wallet)).await;
    wallet
}

/// Let the clock pass the time before which a restored wallet pays no request by itself (Paykit
/// spec 7.2).
fn past_the_floor(world: &World) {
    let tolerance = pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    world.clock.advance_ms(tolerance);
}

/// The rows the wallet keeps of its prepared answers and openings.
async fn kept(payer: &Paykit, prefix: &str) -> usize {
    kept_keys(payer, prefix).await.len()
}

/// How often the proposal of the Allowance `id` names was written or deleted.
fn proposal_writes(world: &World, payer: &Paykit, id: &paykit_lib::AllowanceId) -> usize {
    let key = payer.app().record_key(&pending_target(world, id)).unwrap();
    world.record_writes(&world.alice, &key)
}

fn pending_target(world: &World, id: &paykit_lib::AllowanceId) -> RecordTarget {
    let family = Collection::AllowanceProposals;
    RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(family.name(), family.fixed_policy()),
        &paykit_lib::derive::natural_key::allowance(&world.bob_id(), id),
    )
}

/// The one status `shop` shows, `None` once it holds no Allowance.
async fn shown_at(shop: &mut Paykit) -> Option<AllowanceStatus> {
    Box::pin(shop.receive(None)).await.unwrap();
    let held = shop.allowances().await.unwrap().entries;
    assert!(held.len() <= 1, "{held:?}");
    held.first().map(|allowance| allowance.status)
}

/// The accepted Allowance at `key` is granted on the approval given with the answer, and pays.
async fn grants_and_pays(world: &World, shop: &mut Paykit, payer: &mut Paykit, key: &[u8; 32]) {
    Box::pin(payer.resume_allowance_executor(key))
        .await
        .unwrap();
    let paid = Box::pin(pays_under(world, shop, payer, key, "1")).await;
    assert!(
        matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
        "{paid:?}"
    );
}

/// The Allowance at `key` is accepted and pays nothing by itself; its user can end it.
async fn accepted_but_not_paid_by_itself(
    world: &World,
    shop: &mut Paykit,
    payer: &mut Paykit,
    key: &[u8; 32],
) {
    let shown = payer.allowance(key).await.unwrap();
    assert_eq!(shown.status, AllowanceStatus::Accepted);
    assert!(!shown.consented);
    assert!(shown.confirmation_needed);
    let refused = Box::pin(payer.resume_allowance_executor(key))
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::AllowanceConfirmationNeeded { .. })
        ),
        "{refused}"
    );
    let before = world.rail.all_executions();
    past_the_floor(world);
    let paid = Box::pin(pays_under(world, shop, payer, key, "1")).await;
    assert!(
        matches!(
            paid.outcome.as_ref().map_err(|error| error.refusal()),
            Err(Some(Refusal::AllowanceConfirmationNeeded { .. }))
        ),
        "{paid:?}"
    );
    assert_eq!(world.rail.all_executions(), before);
    Box::pin(payer.end_allowance(key)).await.unwrap();
    assert_eq!(
        payer.allowance(key).await.unwrap().status,
        AllowanceStatus::Ended
    );
    assert_eq!(shown_at(shop).await, Some(AllowanceStatus::Ended));
}

#[tokio::test]
async fn test_payer_answers_anew_once_a_refused_acceptance_cannot_be_sent_again() {
    // The Dispatch refuses the batch of the payer's acceptance for good, so it isn't sent
    // again, whether or not the data epoch moves on since. Nothing of it applied: the user
    // accepts again, which sends the same signed acceptance and goes on to the first grant and
    // a payment, or rejects the proposal instead (Paykit spec 8.3.1, Paykit wire 5.9).
    for (answer, epoch_moves) in [
        (Answer::Accept, true),
        (Answer::Reject, true),
        (Answer::Accept, false),
        (Answer::Reject, false),
    ] {
        let world = World::new();
        let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, store())).await;
        refuse_next_batch(&world);
        Answer::Accept.give(&mut payer, &key).await.unwrap_err();
        assert_eq!(
            (kept(&payer, "ap/").await, kept(&payer, "ao/").await),
            (1, 1)
        );
        if epoch_moves {
            Box::pin(next_data_epoch(&world, &mut payer)).await;
        }

        answer.give(&mut payer, &key).await.unwrap();
        if answer == Answer::Accept {
            assert_eq!(shown_at(&mut shop).await, Some(AllowanceStatus::Accepted));
            Box::pin(grants_and_pays(&world, &mut shop, &mut payer, &key)).await;
        } else {
            assert_eq!(shown_at(&mut shop).await, None);
            assert!(payer.allowances().await.unwrap().is_empty());
            assert_eq!(kept(&payer, "ao/").await, 0);
        }
        assert_eq!(kept(&payer, "ap/").await, 0);
    }
}

#[tokio::test]
async fn test_payer_rejects_a_proposal_whose_acceptance_was_never_kept() {
    // The batch of the payer's answer to another proposal is kept, and gets no answer again.
    // So the acceptance of this one fails with nothing of it kept or sent, and nothing sends
    // it later: the user can reject the proposal instead. That fails in the same way until the
    // earlier batch goes (Paykit spec 8.3.1; Pubky Dispatch spec, Section 6.4).
    let world = World::new();
    let (mut payer, mut shop, other) = Box::pin(proposed_to_alice(&world, store())).await;
    let to = payer.identity();
    Box::pin(shop.propose_allowance(to, AllowanceRole::Allowee, terms()))
        .await
        .unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let held = payer.allowances().await.unwrap().entries;
    let mut asked = held.iter().map(|allowance| allowance.record);
    let key = asked.find(|record| *record != other).unwrap();
    leave_next_batch_unanswered(&world);
    Answer::Reject.give(&mut payer, &other).await.unwrap();

    for answer in [Answer::Accept, Answer::Reject] {
        leave_next_batch_unanswered(&world);
        let error = answer.give(&mut payer, &key).await.unwrap_err();
        assert!(
            matches!(&error, PaykitError::Client(AppError::Ahead { ahead, .. }) if ahead.kept == 1),
            "{answer:?}: {error:?}"
        );
    }
    Box::pin(payer.receive(None)).await.unwrap();
    assert_eq!(
        payer.allowance(&key).await.unwrap().status,
        AllowanceStatus::Proposed
    );
    assert_eq!(shown_at(&mut shop).await, Some(AllowanceStatus::Proposed));

    Answer::Reject.give(&mut payer, &key).await.unwrap();
    assert_eq!(shown_at(&mut shop).await, None);
    assert!(payer.allowances().await.unwrap().is_empty());
    assert_eq!(
        (kept(&payer, "ap/").await, kept(&payer, "ao/").await),
        (0, 0)
    );
}

#[tokio::test]
async fn test_payer_opens_its_accepted_proposal_after_the_first_try_cannot_be_sent_again() {
    // The seller accepts the payer's proposal, and the payer's wallet prepares the writes that
    // open the Allowance but can't keep them. The data epoch then moves on, so they can't be
    // sent as they were. The next read opens the Allowance for the approval the user gave with
    // the proposal, and it is granted and pays (Paykit spec 8.3, 8.3.1).
    let world = World::new();
    let disk = Arc::new(FaultStore::new(store(), StoreFault::None));
    let (mut payer, mut shop, key) = Box::pin(opening_not_kept(&world, disk)).await;
    Box::pin(next_data_epoch(&world, &mut payer)).await;
    assert_eq!(
        payer.allowance(&key).await.unwrap().status,
        AllowanceStatus::Accepted
    );
    Box::pin(grants_and_pays(&world, &mut shop, &mut payer, &key)).await;
}

/// Bob's shop accepted alice's proposal, and her wallet prepared the writes that open the
/// Allowance, which its store then couldn't keep to be sent.
async fn opening_not_kept(world: &World, disk: Arc<FaultStore>) -> (Paykit, Paykit, [u8; 32]) {
    let (mut payer, mut shop) = Box::pin(introduced(world, disk.clone())).await;
    let to = shop.identity();
    let offer = Box::pin(payer.propose_executable_allowance(to, terms(), UserConfirmed::new()))
        .await
        .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let theirs = shop.allowances().await.unwrap().entries[0].record;
    Box::pin(shop.accept_allowance(&theirs)).await.unwrap();
    disk.refuse_puts_as_too_large(Some(b"opq/"));
    let _ = Box::pin(payer.receive(None)).await;
    disk.refuse_puts_as_too_large(None);
    assert_eq!(kept(&payer, "ao/").await, 1);
    let opened = payer.app().shared_record(&offer.record).await.unwrap();
    assert!(opened.is_none());
    (payer, shop, offer.record)
}

/// `answer`, prepared but never kept to be sent, is given again. The Dispatch doesn't answer
/// this try, so the client keeps its batch, and names no message with it.
async fn kept_at_the_second_try(
    world: &World,
    storage: &FailNextKeep,
    payer: &mut Paykit,
    key: &[u8; 32],
    answer: Answer,
) -> String {
    storage.fail_before_keep();
    answer.give(payer, key).await.unwrap_err();
    leave_next_batch_unanswered(world);
    let id = answer.give(payer, key).await.unwrap();
    assert!(payer.app().delivery(&id).await.unwrap().is_none());
    id
}

#[tokio::test]
async fn test_kept_acceptance_applies_after_the_payer_rejects() {
    // The batch of the acceptance is kept when the user rejects instead, and applies after
    // all: the acceptance goes out, both sides show the Allowance as accepted, and since the
    // user said no, nothing is paid by itself; they can end it (Paykit spec 8.3.1).
    let world = World::new();
    let storage = Arc::new(FailNextKeep::default());
    let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, storage.clone())).await;
    Box::pin(kept_at_the_second_try(
        &world,
        &storage,
        &mut payer,
        &key,
        Answer::Accept,
    ))
    .await;

    let rejected = Answer::Reject.give(&mut payer, &key).await;
    Box::pin(payer.receive(None)).await.unwrap();
    assert_eq!(shown_at(&mut shop).await, Some(AllowanceStatus::Accepted));
    assert!(
        matches!(
            rejected.as_ref().map_err(|error| error.refusal()),
            Err(Some(Refusal::HeldForUser(_)))
        ),
        "{rejected:?}"
    );
    assert_eq!(kept(&payer, "ap/").await, 0);
    Box::pin(accepted_but_not_paid_by_itself(
        &world, &mut shop, &mut payer, &key,
    ))
    .await;
}

#[tokio::test]
async fn test_kept_rejection_applies_after_the_payer_accepts() {
    // The other way round: the rejection's batch is kept, and applies after the user tried to
    // accept. The seller learns of the rejection, and no Allowance is open.
    let world = World::new();
    let storage = Arc::new(FailNextKeep::default());
    let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, storage.clone())).await;
    Box::pin(kept_at_the_second_try(
        &world,
        &storage,
        &mut payer,
        &key,
        Answer::Reject,
    ))
    .await;

    let accepted = Answer::Accept.give(&mut payer, &key).await;
    Box::pin(payer.receive(None)).await.unwrap();
    assert_eq!(shown_at(&mut shop).await, None);
    assert!(accepted.is_err(), "{accepted:?}");
    assert!(payer.allowances().await.unwrap().is_empty());
    assert_eq!(
        (kept(&payer, "ap/").await, kept(&payer, "ao/").await),
        (0, 0)
    );
}

#[tokio::test]
async fn test_kept_acceptance_is_sealed_anew_after_the_data_epoch_moves() {
    // The batch of the acceptance is kept, sealed at a data epoch that then moves on, so the
    // Dispatch refuses it when it is sent again. The user accepts once more: it is the same
    // acceptance, sealed anew, which goes out, is granted on the approval given with it, and
    // pays.
    let world = World::new();
    let storage = Arc::new(FailNextKeep::default());
    let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, storage.clone())).await;
    let first = Box::pin(kept_at_the_second_try(
        &world,
        &storage,
        &mut payer,
        &key,
        Answer::Accept,
    ))
    .await;
    world.alice.next_doc(|doc| doc.data_epoch += 1).unwrap();
    let cert = payer.app().cert().clone();
    crate::unrequested::store_bundle(&world, payer.app_id(), &cert);
    payer.app_mut().refresh_identity().await.unwrap();
    payer.app_mut().fetch_key_bundle().await.unwrap();

    assert_eq!(Answer::Accept.give(&mut payer, &key).await.unwrap(), first);
    Box::pin(payer.receive(None)).await.unwrap();
    assert_eq!(shown_at(&mut shop).await, Some(AllowanceStatus::Proposed));
    assert_eq!(Answer::Accept.give(&mut payer, &key).await.unwrap(), first);
    assert_eq!(shown_at(&mut shop).await, Some(AllowanceStatus::Accepted));
    assert_eq!(kept(&payer, "ap/").await, 0);
    Box::pin(grants_and_pays(&world, &mut shop, &mut payer, &key)).await;
}

#[tokio::test]
async fn test_kept_acceptance_pays_after_the_payer_rejects_and_accepts_again() {
    // The user's last word counts: rejecting takes back the approval for automatic payments,
    // and accepting again, while the first acceptance is still kept, gives it back.
    let world = World::new();
    let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, store())).await;
    leave_next_batch_unanswered(&world);
    let first = Answer::Accept.give(&mut payer, &key).await.unwrap();
    Answer::Reject.give(&mut payer, &key).await.unwrap_err();
    assert_eq!(Answer::Accept.give(&mut payer, &key).await.unwrap(), first);
    Box::pin(payer.receive(None)).await.unwrap();
    assert_eq!(shown_at(&mut shop).await, Some(AllowanceStatus::Accepted));
    Box::pin(grants_and_pays(&world, &mut shop, &mut payer, &key)).await;
}

#[tokio::test]
async fn test_two_answers_sent_apply_one() {
    // The wallet's acceptance is kept unanswered, and a copy of the wallet restored from a
    // backup rejects the same proposal. Both batches go out, the acceptance's first or last:
    // each deletes the proposal at the one version both answer, so the Dispatch applies the
    // one it gets first and refuses the other. Only the applied one is sent and shown.
    for rejection_first in [true, false] {
        let world = World::new();
        let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, store())).await;
        let id = payer.allowance(&key).await.unwrap().allowance_id;
        leave_next_batch_unanswered(&world);
        let accepted = Answer::Accept.give(&mut payer, &key).await.unwrap();
        assert!(on_its_way(&payer, &accepted).await);
        let backup = payer.backup().await.unwrap();
        let mut copy = Box::pin(restored_on(&world, store(), &backup, payer.app().cert())).await;
        share_keys(&mut payer, &copy).await;
        assert_eq!(proposal_writes(&world, &payer, &id), 1);

        if rejection_first {
            Answer::Reject.give(&mut copy, &key).await.unwrap();
            assert_eq!(proposal_writes(&world, &payer, &id), 2);
            // The acceptance goes out now, too late.
            let _ = Box::pin(payer.receive(None)).await;
            assert!(refused_for_good(&payer, &accepted).await);
        } else {
            leave_next_batch_unanswered(&world);
            let rejected = Answer::Reject.give(&mut copy, &key).await.unwrap();
            assert!(on_its_way(&copy, &rejected).await);
            Box::pin(payer.receive(None)).await.unwrap();
            assert_eq!(proposal_writes(&world, &payer, &id), 2);
            let _ = Box::pin(copy.receive(None)).await;
            assert!(refused_for_good(&copy, &rejected).await);
        }
        assert_eq!(proposal_writes(&world, &payer, &id), 2);
        for own in [&mut payer, &mut copy] {
            Box::pin(own.receive(None)).await.unwrap();
        }
        if rejection_first {
            assert_eq!(shown_at(&mut shop).await, None);
            for own in [&payer, &copy] {
                assert!(own.allowances().await.unwrap().is_empty());
                assert!(own.app().shared_record(&key).await.unwrap().is_none());
            }
        } else {
            assert_eq!(shown_at(&mut shop).await, Some(AllowanceStatus::Accepted));
            assert_eq!(kept(&payer, "ap/").await, 0);
            Box::pin(accepted_but_not_paid_by_itself(
                &world, &mut shop, &mut copy, &key,
            ))
            .await;
        }
    }
}

async fn on_its_way(app: &Paykit, msg_id: &str) -> bool {
    let delivery = app.app().delivery(msg_id).await.unwrap();
    matches!(delivery, Some(Delivery::Kept { .. }))
}

async fn refused_for_good(app: &Paykit, msg_id: &str) -> bool {
    let delivery = app.app().delivery(msg_id).await.unwrap();
    matches!(delivery, Some(Delivery::Failed { .. }))
}

/// When the backup is made, against the first try of the acceptance and the second answer.
#[derive(Clone, Copy, Debug, PartialEq)]
enum BackedUp {
    Before,
    Between,
}

/// The payer's acceptance is refused for good, and `second` is given once the data epoch moved
/// on. The wallet is then restored from a backup made before or between the two, over its own
/// store or as a new one. It ends as it would have without the restore, but for the
/// confirmation every restore asks for before it pays automatically.
async fn restores_across_two_answers(second: Answer, backed_up: BackedUp, in_place: bool) {
    let case = format!("{second:?}, {backed_up:?}, in place: {in_place}");
    let world = World::new();
    let storage = store();
    let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, storage.clone())).await;
    let before = payer.backup().await.unwrap();
    refuse_next_batch(&world);
    Answer::Accept.give(&mut payer, &key).await.unwrap_err();
    let between = payer.backup().await.unwrap();
    Box::pin(next_data_epoch(&world, &mut payer)).await;
    second.give(&mut payer, &key).await.unwrap();
    let cert = payer.app().cert().clone();
    drop(payer);

    let backup = match backed_up {
        BackedUp::Before => &before,
        BackedUp::Between => &between,
    };
    let onto = if in_place { storage } else { store() };
    let mut payer = Box::pin(restored_on(&world, onto, backup, &cert)).await;
    Box::pin(payer.receive(None)).await.unwrap();
    if second == Answer::Reject {
        assert_eq!(shown_at(&mut shop).await, None, "{case}");
        assert!(payer.allowances().await.unwrap().is_empty(), "{case}");
        if in_place {
            assert_eq!(kept(&payer, "ap/").await, 0, "{case}");
            assert_eq!(kept(&payer, "ao/").await, 0, "{case}");
        }
        return;
    }
    assert_eq!(
        shown_at(&mut shop).await,
        Some(AllowanceStatus::Accepted),
        "{case}"
    );
    let shown = payer.allowance(&key).await.unwrap();
    assert_eq!(shown.status, AllowanceStatus::Accepted, "{case}");
    assert_eq!(kept(&payer, "ap/").await, 0, "{case}");
    let confirmed = payer.confirm_allowance_executor(&shown.hold, UserConfirmed::new());
    let confirmed = Box::pin(confirmed).await;
    if !in_place && backed_up == BackedUp::Before {
        // The new phone never held the user's acceptance: nothing confirms, resumes or pays,
        // and the user ends the Allowance here, or pays by hand.
        assert!(confirmed.is_err(), "{case}");
        let resumed = Box::pin(payer.resume_allowance_executor(&key)).await;
        assert!(resumed.is_err(), "{case}");
        past_the_floor(&world);
        let paid = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
        assert!(paid.outcome.is_err(), "{case}: {paid:?}");
        assert!(world.rail.all_executions().is_empty(), "{case}");
        Box::pin(payer.end_allowance(&key)).await.unwrap();
        let ended = payer.allowance(&key).await.unwrap();
        assert_eq!(ended.status, AllowanceStatus::Ended, "{case}");
        return;
    }
    confirmed.unwrap();
    past_the_floor(&world);
    let paid = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
    assert!(
        matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
        "{case}: {paid:?}"
    );
}

#[tokio::test]
async fn test_restore_in_place_between_two_tries_of_an_acceptance() {
    Box::pin(restores_across_two_answers(
        Answer::Accept,
        BackedUp::Between,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_restore_in_place_from_before_two_tries_of_an_acceptance() {
    Box::pin(restores_across_two_answers(
        Answer::Accept,
        BackedUp::Before,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_restore_in_place_between_an_acceptance_and_the_rejection_after_it() {
    Box::pin(restores_across_two_answers(
        Answer::Reject,
        BackedUp::Between,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_restore_in_place_from_before_an_acceptance_and_the_rejection_after_it() {
    Box::pin(restores_across_two_answers(
        Answer::Reject,
        BackedUp::Before,
        true,
    ))
    .await;
}

#[tokio::test]
async fn test_restore_on_a_new_phone_across_two_answers() {
    for second in [Answer::Accept, Answer::Reject] {
        for backed_up in [BackedUp::Before, BackedUp::Between] {
            Box::pin(restores_across_two_answers(second, backed_up, false)).await;
        }
    }
}

#[tokio::test]
async fn test_restore_in_place_between_two_tries_of_an_opening() {
    // The payer's proposal is accepted. The first writes that open the Allowance aren't kept,
    // a backup is made, and the ones prepared anew at the next data epoch apply. The backup is
    // then restored over the wallet's own store, which holds the applied opening beside the
    // first, or onto a new phone, which holds the first alone: both show the Allowance
    // accepted, and it pays once confirmed.
    for in_place in [true, false] {
        let world = World::new();
        let storage = store();
        let disk = Arc::new(FaultStore::new(storage.clone(), StoreFault::None));
        let (mut payer, mut shop, key) = Box::pin(opening_not_kept(&world, disk)).await;
        let backup = payer.backup().await.unwrap();
        Box::pin(next_data_epoch(&world, &mut payer)).await;
        let shown = payer.allowance(&key).await.unwrap();
        assert_eq!(shown.status, AllowanceStatus::Accepted);
        let cert = payer.app().cert().clone();
        drop(payer);

        let onto = if in_place { storage } else { store() };
        let mut payer = Box::pin(restored_on(&world, onto, &backup, &cert)).await;
        let shown = payer.allowance(&key).await.unwrap();
        assert_eq!(shown.status, AllowanceStatus::Accepted);
        Box::pin(payer.confirm_allowance_executor(&shown.hold, UserConfirmed::new()))
            .await
            .unwrap();
        past_the_floor(&world);
        let paid = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
        assert!(
            matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
            "in place: {in_place}: {paid:?}"
        );
    }
}

#[tokio::test]
async fn test_restore_in_place_that_keeps_a_hold_lets_the_proposal_be_answered_anew() {
    // The wallet missed messages, which holds back its open requests, and the Dispatch then
    // refused its acceptance. It is restored in place from a backup made before both, clean or
    // not: the hold stays (Paykit spec 7.2), but it is no hold of the user's answer. The user
    // accepts anew, and the Allowance pays by itself on that word, or rejects.
    for answer in [Answer::Accept, Answer::Reject] {
        for clean in [true, false] {
            Box::pin(answered_anew_under_a_kept_hold(answer, clean)).await;
        }
    }
}

async fn answered_anew_under_a_kept_hold(answer: Answer, clean: bool) {
    let case = format!("{answer:?}, clean: {clean}");
    let world = World::new();
    let storage = store();
    let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, storage.clone())).await;
    let before = payer.backup().await.unwrap();
    crate::restore_hold::missed(&world);
    Box::pin(crate::common::finish_listing(&mut payer)).await;
    assert_eq!(kept(&payer, "mh").await, 1, "{case}");
    refuse_next_batch(&world);
    Answer::Accept.give(&mut payer, &key).await.unwrap_err();
    let backup = if clean {
        crate::common::read_as_far(&before, &payer.backup().await.unwrap())
    } else {
        // The service knows how far the wallet read, which is past this backup.
        payer.app_mut().flush_cursor().await.unwrap();
        before
    };
    let cert = payer.app().cert().clone();
    drop(payer);

    let mut payer = Box::pin(restored_on(&world, storage, &backup, &cert)).await;
    Box::pin(payer.receive(None)).await.unwrap();
    let verdict = crate::restore_hold::restore_verdict(&payer).await;
    assert_eq!(verdict == "clean", clean, "{case}: {verdict}");
    assert_eq!(kept(&payer, "mh").await, 1, "{case}");
    answer.give(&mut payer, &key).await.unwrap();
    if answer == Answer::Reject {
        assert_eq!(shown_at(&mut shop).await, None, "{case}");
        assert!(payer.allowances().await.unwrap().is_empty(), "{case}");
        return;
    }
    assert_eq!(
        shown_at(&mut shop).await,
        Some(AllowanceStatus::Accepted),
        "{case}"
    );
    past_the_floor(&world);
    Box::pin(grants_and_pays(&world, &mut shop, &mut payer, &key)).await;
}

#[tokio::test]
async fn test_rejection_outlasts_a_clean_restore_in_place_from_before_it() {
    // The acceptance applied and its answer was lost, so the client keeps the batch. A backup
    // is made, the user rejects, and the backup is restored over the wallet's own store. The
    // wallet read nothing between, so the restore is clean and keeps the approvals its backup
    // holds, but not the one the user took back since.
    let world = World::new();
    let storage = store();
    let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, storage.clone())).await;
    world.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    Answer::Accept.give(&mut payer, &key).await.unwrap();
    let backup = payer.backup().await.unwrap();
    Answer::Reject.give(&mut payer, &key).await.unwrap_err();
    drop(payer);
    let mut payer = Box::pin(restore_funded_wallet(&world, storage, &backup)).await;
    assert_eq!(
        payer.app().restore_held_cursor(),
        Some(HeldCursor::Clean),
        "the approvals of a clean restore count"
    );
    Box::pin(finish_restored_reconciliation(&mut payer)).await;
    assert_eq!(shown_at(&mut shop).await, Some(AllowanceStatus::Accepted));
    Box::pin(accepted_but_not_paid_by_itself(
        &world, &mut shop, &mut payer, &key,
    ))
    .await;
}

#[tokio::test]
async fn test_acceptance_refused_every_time_is_prepared_once_for_each_data_epoch() {
    // The Dispatch refuses the acceptance each time. However often the user accepts in one
    // data epoch, its writes are prepared once; the next epoch adds one. All of them go once
    // one applied, or once the user rejected the proposal instead.
    for last in [Answer::Accept, Answer::Reject] {
        let world = World::new();
        let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, store())).await;
        for epochs in 1..=3 {
            for _ in 0..5 {
                refuse_next_batch(&world);
                Answer::Accept.give(&mut payer, &key).await.unwrap_err();
                Box::pin(payer.receive(None)).await.unwrap();
            }
            assert_eq!(kept(&payer, "ap/").await, epochs);
            assert_eq!(openings(&payer).await, epochs);
            Box::pin(next_data_epoch(&world, &mut payer)).await;
        }
        last.give(&mut payer, &key).await.unwrap();
        assert_eq!(kept(&payer, "ap/").await, 0);
        if last == Answer::Accept {
            assert_eq!(openings(&payer).await, 1);
            Box::pin(grants_and_pays(&world, &mut shop, &mut payer, &key)).await;
        } else {
            assert_eq!(kept(&payer, "ao/").await, 0);
            assert_eq!(shown_at(&mut shop).await, None);
        }
    }
}

#[tokio::test]
async fn test_acceptance_of_a_proposal_written_again_drops_the_earlier_writes() {
    // The acceptance is refused for good, then another own app writes the same proposal again.
    // What was prepared for its earlier version can't apply any more, so only the opening
    // prepared for the new one is kept, and it applies and pays.
    let world = World::new();
    let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, store())).await;
    let id = payer.allowance(&key).await.unwrap().allowance_id;
    refuse_next_batch(&world);
    Answer::Accept.give(&mut payer, &key).await.unwrap_err();
    Box::pin(another_app_writes_the_proposal_again(&world, &payer, &id)).await;
    Box::pin(payer.receive(None)).await.unwrap();

    refuse_next_batch(&world);
    Answer::Accept.give(&mut payer, &key).await.unwrap_err();
    assert_eq!(openings(&payer).await, 1);
    Answer::Accept.give(&mut payer, &key).await.unwrap();
    assert_eq!(shown_at(&mut shop).await, Some(AllowanceStatus::Accepted));
    assert_eq!(kept(&payer, "ap/").await, 0);
    Box::pin(grants_and_pays(&world, &mut shop, &mut payer, &key)).await;
}

/// Another own app of `payer`'s user writes the proposal again as it is, a later write of the
/// same record.
async fn another_app_writes_the_proposal_again(
    world: &World,
    payer: &Paykit,
    id: &paykit_lib::AllowanceId,
) {
    let target = pending_target(world, id);
    let at = payer.app().record_key(&target).unwrap();
    let held = payer.app().shared_record(&at).await.unwrap().unwrap();
    let value = held.content.value().unwrap().to_vec();
    PendingAllowanceRecord::read(&value, &payer.identity()).unwrap();
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(world.join(&world.alice, "phone", scopes)).await;
    Box::pin(phone.receive(None)).await.unwrap();
    Box::pin(crate::periods::writes_value(&mut phone, &target, &value)).await;
}

#[tokio::test]
async fn test_payer_answers_anew_once_its_kept_acceptance_is_refused() {
    // The acceptance is kept with its message, and refused for good when it is sent again: for
    // itself, or since another own app wrote the proposal again meanwhile. The proposal still
    // stands. Accepting again sends the same acceptance, which reaches the seller; rejecting
    // sends the rejection. What was prepared for an earlier write of the proposal stays then
    // until its replay window is over, and the user is told that it wasn't delivered (Paykit
    // spec 8.3.1).
    for (answer, written_again) in [
        (Answer::Accept, false),
        (Answer::Accept, true),
        (Answer::Reject, false),
        (Answer::Reject, true),
    ] {
        let case = format!("{answer:?}, written again: {written_again}");
        let world = World::new();
        let (mut payer, mut shop, key) = Box::pin(proposed_to_alice(&world, store())).await;
        let id = payer.allowance(&key).await.unwrap().allowance_id;
        leave_next_batch_unanswered(&world);
        let first = Answer::Accept.give(&mut payer, &key).await.unwrap();
        assert!(on_its_way(&payer, &first).await, "{case}");
        if written_again {
            Box::pin(another_app_writes_the_proposal_again(&world, &payer, &id)).await;
        } else {
            refuse_next_batch(&world);
        }
        Box::pin(payer.receive(None)).await.unwrap();
        assert!(refused_for_good(&payer, &first).await, "{case}");
        assert_eq!(
            payer.allowance(&key).await.unwrap().status,
            AllowanceStatus::Proposed,
            "{case}"
        );

        let sent = answer.give(&mut payer, &key).await.unwrap();
        let delivery = payer.app().delivery(&sent).await.unwrap();
        assert!(
            matches!(delivery, Some(Delivery::Accepted { .. })),
            "{case}: {delivery:?}"
        );
        let left = usize::from(answer == Answer::Reject && written_again);
        assert_eq!(kept(&payer, "ap/").await, left, "{case}");
        if answer == Answer::Accept {
            assert_eq!(sent, first, "{case}");
            assert_eq!(shown_at(&mut shop).await, Some(AllowanceStatus::Accepted));
            Box::pin(grants_and_pays(&world, &mut shop, &mut payer, &key)).await;
        } else {
            assert_eq!(kept(&payer, "ao/").await, 0, "{case}");
            assert_eq!(shown_at(&mut shop).await, None, "{case}");
            world
                .clock
                .advance_ms(pubky_dispatch_client::app::SENT_RETENTION_MS + 1);
            Box::pin(payer.receive(None)).await.unwrap();
            assert_eq!(kept(&payer, "ap/").await, 0, "{case}");
            let notices = payer.notices().await.unwrap();
            let told = notices.iter().filter(|notice| {
                notice.kind == NoticeKind::MessageGivenUp
                    && notice.msg_id.as_deref() == Some(first.as_str())
            });
            assert_eq!(told.count(), left, "{case}");
        }
    }
}

const REFUSALS: [ErrorCode; 3] = [
    ErrorCode::QuotaExceeded,
    ErrorCode::PermissionMissing,
    ErrorCode::TooLarge,
];

/// `given` was refused with `code`: in its call, or once the batch the client kept, `kept_first`,
/// goes again. The proposal at `key` stands, and nothing is paid under it.
async fn refused_with(
    world: &World,
    (payer, shop, key): (&mut Paykit, &mut Paykit, &[u8; 32]),
    given: paykit_sdk::Result<String>,
    (code, kept_first): (ErrorCode, bool),
    case: &str,
) {
    if kept_first {
        let given = given.unwrap();
        assert!(on_its_way(payer, &given).await, "{case}");
        refuse_next_batch_with(world, code);
        Box::pin(payer.receive(None)).await.unwrap();
        assert!(refused_for_good(payer, &given).await, "{case}");
    } else {
        let error = given.unwrap_err();
        assert_eq!(error.code(), Some(code), "{case}: {error}");
        assert_eq!(error.kept_batch(), None, "{case}");
    }
    let shown = payer.allowance(key).await.unwrap().status;
    assert_eq!(shown, AllowanceStatus::Proposed, "{case}");
    let paid = Box::pin(pays_under(world, shop, payer, key, "1")).await;
    assert!(paid.outcome.is_err(), "{case}: {paid:?}");
    assert!(world.rail.all_pay_calls().is_empty(), "{case}");
}

/// The next batch gets the answer that [`refused_with`] then finds.
fn refuses_with(world: &World, (code, kept_first): (ErrorCode, bool)) {
    if kept_first {
        leave_next_batch_unanswered(world);
    } else {
        refuse_next_batch_with(world, code);
    }
}

#[tokio::test]
async fn test_payer_answers_freely_after_a_refusal_that_applied_nothing() {
    // A full limit, a missing permission or a value over the size limit refuses the first
    // answer: the user gives the same one or the other as soon as the Dispatch takes it.
    for code in REFUSALS {
        for kept_first in [false, true] {
            for first in [Answer::Accept, Answer::Reject] {
                for second in [Answer::Accept, Answer::Reject] {
                    let case = format!("{code}, kept: {kept_first}, {first:?}, {second:?}");
                    let world = World::new();
                    let set_up = Box::pin(proposed_to_alice(&world, store()));
                    let (mut payer, mut shop, key) = set_up.await;
                    let how = (code, kept_first);
                    refuses_with(&world, how);
                    let given = first.give(&mut payer, &key).await;
                    let parties = (&mut payer, &mut shop, &key);
                    Box::pin(refused_with(&world, parties, given, how, &case)).await;

                    let sent = second.give(&mut payer, &key).await;
                    let sent = sent.unwrap_or_else(|error| panic!("{case}: {error}"));
                    let delivery = payer.app().delivery(&sent).await.unwrap();
                    assert!(
                        matches!(delivery, Some(Delivery::Accepted { .. })),
                        "{case}: {delivery:?}"
                    );
                    assert_eq!(kept(&payer, "ap/").await, 0, "{case}");
                    let accepted = second == Answer::Accept;
                    let shown = accepted.then_some(AllowanceStatus::Accepted);
                    assert_eq!(shown_at(&mut shop).await, shown, "{case}");
                    if accepted {
                        Box::pin(grants_and_pays(&world, &mut shop, &mut payer, &key)).await;
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn test_payer_withdraws_again_after_a_refusal_that_applied_nothing() {
    for code in REFUSALS {
        for kept_first in [false, true] {
            let case = format!("{code}, kept: {kept_first}");
            let world = World::new();
            let (mut payer, mut shop) = Box::pin(introduced(&world, store())).await;
            let (to, consent) = (shop.identity(), UserConfirmed::new());
            let offer = Box::pin(payer.propose_executable_allowance(to, terms(), consent));
            let key = offer.await.unwrap().record;
            assert_eq!(shown_at(&mut shop).await, Some(AllowanceStatus::Proposed));
            let how = (code, kept_first);
            refuses_with(&world, how);
            let given = Box::pin(payer.end_allowance(&key)).await;
            let parties = (&mut payer, &mut shop, &key);
            Box::pin(refused_with(&world, parties, given, how, &case)).await;

            let sent = Box::pin(payer.end_allowance(&key)).await;
            let sent = sent.unwrap_or_else(|error| panic!("{case}: {error}"));
            let delivery = payer.app().delivery(&sent).await.unwrap();
            assert!(
                matches!(delivery, Some(Delivery::Accepted { .. })),
                "{case}: {delivery:?}"
            );
            assert_eq!(kept(&payer, "ap/").await, 0, "{case}");
            assert_eq!(shown_at(&mut shop).await, None, "{case}");
        }
    }
}

/// How many openings the wallet keeps of the one Allowance it answered.
async fn openings(payer: &Paykit) -> usize {
    let rows = payer.app().protocol_scan("paykit", b"ao/").await.unwrap();
    let [(_, row)] = rows.as_slice() else {
        panic!("one Allowance")
    };
    let row: serde_json::Value = serde_json::from_slice(row).unwrap();
    row["d"]["openings"].as_array().unwrap().len()
}
