//! The executor's own read of the Allowance and its ledger while the Dispatch doesn't show one
//! of them (Paykit spec 8.3). A read that says nothing of the record now holds nothing for the
//! user: an automatic payment, the grant and the resume ask for a later try, open, write and pay
//! nothing, and pass when the call is made again. A record that contradicts what the executor
//! accepted still pays nothing, whatever reads came before.

use paykit_lib::allowances::EntryOutcome;
use paykit_lib::periods::PeriodRef;
use paykit_lib::Collection;
use paykit_sdk::{
    AllowanceResume, HeldForUserReason, PayOutcome, Paykit, PaykitError, Refusal, RequestRef,
    RequestStatus, ResumeOutcome, ResumeUnavailable, UserConfirmed,
};
use pubky_dispatch_client::app::{AppError, Refusal as ClientRefusal};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::http::ErrorCode;

use super::after_loss::subscription;
use super::receive_read::{another_installation, outcome_of};
use super::resume::{lifetime, not_offered, offered, open_attempt, restored_from, rewrite};
use super::shown::held_value;
use super::unanswered_reads::{
    assert_execution_held, assert_to_try_again, write_against, Against, Record, Silent,
};
use super::{approvals, assert_pays_under, first_grant, granted, grants, missed_item};
use crate::common::{draft, request_from, share_keys, World};

/// The two records every payment under the Allowance needs shown.
const RECORDS: [Record; 2] = [Record::Allowance, Record::Ledger];

/// The payer's wallet, whose first payment under the Allowance moved the ledger on, with the
/// shop and the Allowance's key. Usage counts from the wallet's complete history or, with
/// `own_lookups`, from the method's lookups.
async fn paid_once(own_lookups: bool) -> (World, Paykit, Paykit, [u8; 32]) {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    let history = if own_lookups { &shop } else { &payer };
    world.rail.set_history_payer(history.identity());
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
    world.clock.advance_ms(60_001);
    (world, payer, shop, key)
}

/// [`paid_once`] on a wallet restored since, which goes on as the same executor: a full read on
/// the complete history verified the ledger. Before the shop and the key comes the installation
/// the backup is of, which still runs.
async fn restored_and_verified() -> (World, Paykit, Paykit, Paykit, [u8; 32]) {
    let (world, mut payer, shop, key) = Box::pin(paid_once(false)).await;
    let backup = Box::pin(payer.backup()).await.unwrap();
    let mut wallet = Box::pin(restored_from(&world, &backup)).await;
    Box::pin(share_keys(&mut payer, &wallet)).await;
    assert!(resume_needed(&wallet, &key).await);
    assert_eq!(lifetime(&mut wallet, &key).await, "1");
    assert!(!resume_needed(&wallet, &key).await);
    (world, wallet, payer, shop, key)
}

async fn resume_needed(wallet: &Paykit, key: &[u8; 32]) -> bool {
    wallet.allowance(key).await.unwrap().resume_needed
}

/// A request of 2 that `payer` received, with no hold of a restore left on it.
async fn requested(world: &World, shop: &mut Paykit, payer: &mut Paykit) -> RequestRef {
    let draft = draft("2", world.clock.now_ms());
    let request = Box::pin(request_from(shop, payer.identity(), draft)).await;
    Box::pin(payer.receive(None)).await.unwrap();
    if let Some(held) = payer.request(&request).await.unwrap().held {
        Box::pin(payer.confirm_possibly_cancelled(&request, &held, UserConfirmed::new()))
            .await
            .unwrap();
    }
    request
}

/// What a payment adds to: the wallet's attempts, the method's executions and the writes at
/// the service.
async fn made(world: &World, payer: &Paykit) -> (usize, usize, u64) {
    (
        payer.payments().await.unwrap().len(),
        world.rail.all_executions().len(),
        world.alice.dispatch().tip_seq(),
    )
}

/// The error of an automatic payment of `request` that opens, writes and pays nothing.
async fn not_paid(
    world: &World,
    payer: &mut Paykit,
    request: &RequestRef,
    key: &[u8; 32],
    case: &str,
) -> PaykitError {
    let before = made(world, payer).await;
    let result = Box::pin(payer.pay_under_allowance(request, key)).await;
    assert_eq!(made(world, payer).await, before, "{case}: {result:?}");
    result.outcome.expect_err(case)
}

/// [`not_paid`] while the next read of `record` says nothing of it: the payment is to be made
/// again later.
async fn not_paid_unread(
    world: &World,
    payer: &mut Paykit,
    request: &RequestRef,
    key: &[u8; 32],
    (record, silent): (Record, Silent),
    case: &str,
) {
    let path = record.path(payer, key).await;
    world.alice.dispatch().fail_next(silent.fault(path, 0));
    let error = Box::pin(not_paid(world, payer, request, key, case)).await;
    assert_to_try_again(&error, case);
}

/// `request` is paid once under the Allowance, by a call that read both records itself.
async fn paid(world: &World, payer: &mut Paykit, request: &RequestRef, key: &[u8; 32], case: &str) {
    let from = world.router.log().len();
    let executions = world.rail.all_executions().len();
    let result = Box::pin(payer.pay_under_allowance(request, key)).await;
    let Ok(PayOutcome::Paid { attempt_id, .. }) = &result.outcome else {
        panic!("{case}: {result:?}");
    };
    assert_eq!(world.rail.executions(attempt_id), 1, "{case}");
    assert_eq!(world.rail.all_executions().len(), executions + 1, "{case}");
    for record in RECORDS {
        let path = record.path(payer, key).await;
        assert!(reads_since(world, from, &path) > 0, "{case}, {record:?}");
    }
}

/// The reads of `path` since the request `from`.
fn reads_since(world: &World, from: usize, path: &str) -> usize {
    world.router.log()[from..]
        .iter()
        .filter(|line| line.starts_with("GET ") && line.contains(path))
        .count()
}

#[tokio::test]
async fn test_automatic_payment_with_an_unanswered_ledger_read_is_paid_when_called_again() {
    // Nothing is kept of the call, so neither a receive nor a resume pays the request: the
    // host's next call does, once.
    for (own_lookups, record, silent) in [false, true].into_iter().flat_map(|own_lookups| {
        RECORDS.into_iter().flat_map(move |record| {
            [Silent::Unanswered, Silent::Unreachable, Silent::Overtaken]
                .map(|silent| (own_lookups, record, silent))
        })
    }) {
        let case = format!("own lookups: {own_lookups}, {record:?}, {silent:?}");
        let (world, mut payer, mut shop, key) = Box::pin(paid_once(own_lookups)).await;
        let request = Box::pin(requested(&world, &mut shop, &mut payer)).await;
        let unread = (record, silent);
        Box::pin(not_paid_unread(
            &world, &mut payer, &request, &key, unread, &case,
        ))
        .await;
        let view = payer.allowance(&key).await.unwrap();
        assert!(view.consented && !view.confirmation_needed, "{case}");
        let before = made(&world, &payer).await;
        Box::pin(payer.receive(None)).await.unwrap();
        Box::pin(payer.resume_payments()).await.unwrap();
        assert_eq!(made(&world, &payer).await, before, "{case}");
        let status = payer.request(&request).await.unwrap().status;
        assert_eq!(status, RequestStatus::Open, "{case}");
        Box::pin(paid(&world, &mut payer, &request, &key, &case)).await;
        assert_eq!(lifetime(&mut payer, &key).await, "3", "{case}");
    }
}

#[tokio::test]
async fn test_automatic_payment_with_a_refused_ledger_read_keeps_what_the_answer_says() {
    // The Dispatch refuses the read. That it is unavailable now is to be tried again; any
    // other code stays, so a refusal no wait clears isn't one to try again.
    for record in RECORDS {
        for code in [
            ErrorCode::Unavailable,
            ErrorCode::PermissionMissing,
            ErrorCode::NotCurrent,
        ] {
            let case = format!("{record:?}, {code:?}");
            let (world, mut payer, mut shop, key) = Box::pin(paid_once(false)).await;
            let request = Box::pin(requested(&world, &mut shop, &mut payer)).await;
            let path = record.path(&payer, &key).await;
            world.alice.dispatch().fail_next(Fault::Error {
                path,
                code,
                current: serde_json::Value::Null,
            });
            let error = Box::pin(not_paid(&world, &mut payer, &request, &key, &case)).await;
            if code == ErrorCode::Unavailable {
                assert_to_try_again(&error, &case);
            } else {
                assert_eq!(error.code(), Some(code), "{case}: {error:?}");
                assert!(!error.is_wait(), "{case}: {error:?}");
            }
        }
    }
}

#[tokio::test]
async fn test_subscription_with_an_unanswered_ledger_read_goes_on_when_called_again() {
    // Accepting a subscription under the Allowance and paying its period read the same.
    for record in RECORDS {
        let case = format!("{record:?}");
        let (world, mut payer, mut shop, key) = Box::pin(paid_once(false)).await;
        let (request, schedule) = Box::pin(subscription(&world, &mut shop, &mut payer)).await;
        let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
        let service = world.alice.dispatch().clone();
        let path = record.path(&payer, &key).await;
        let silent = || Silent::Unanswered.fault(path.clone(), 0);

        let before = made(&world, &payer).await;
        service.fail_next(silent());
        let accepts = Box::pin(payer.accept_subscription_under_allowance(&request, &key)).await;
        assert_to_try_again(&accepts.expect_err(&case), &case);
        assert_eq!(made(&world, &payer).await, before, "{case}");
        Box::pin(payer.accept_subscription_under_allowance(&request, &key))
            .await
            .unwrap();

        let before = made(&world, &payer).await;
        service.fail_next(silent());
        let pays = Box::pin(payer.pay_period_under_allowance(&request, &period)).await;
        assert_to_try_again(&pays.outcome.expect_err(&case), &case);
        assert_eq!(made(&world, &payer).await, before, "{case}");
        let pays = Box::pin(payer.pay_period_under_allowance(&request, &period)).await;
        assert!(
            matches!(pays.outcome, Ok(PayOutcome::Paid { .. })),
            "{case}: {pays:?}"
        );
        assert_eq!(world.rail.all_executions().len(), before.1 + 1, "{case}");
    }
}

#[tokio::test]
async fn test_outcome_with_an_unanswered_ledger_read_goes_on_without_the_ledger() {
    // Another installation reserved after this one, so the outcome of this one's payment needs
    // the records read, and one of the reads gets no answer. The payment ends as paid all the
    // same, and its outcome is copied into the ledger by a later read (Paykit spec 8.3,
    // Outcomes in the ledger).
    for record in RECORDS {
        let case = format!("{record:?}");
        let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
        let (own, _) = Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "7")).await;
        world.clock.advance_ms(60_001);
        let mut other = Box::pin(another_installation(&world, &mut payer, &key)).await;
        Box::pin(open_attempt(&world, &mut other, &mut shop, &key, "3")).await;
        world.rail.settle(&own, true);

        let path = record.path(&payer, &key).await;
        let from = world.router.log().len();
        let service = world.alice.dispatch();
        service.fail_next(Silent::Unanswered.fault(path.clone(), 0));
        let resumed = Box::pin(payer.resume_payments()).await.unwrap();
        assert!(
            matches!(&resumed[..], [PayOutcome::Paid { attempt_id, .. }] if *attempt_id == own),
            "{case}: {resumed:?}"
        );
        assert!(reads_since(&world, from, &path) > 0, "{case}");
        Box::pin(payer.receive(None)).await.unwrap();
        let outcome = outcome_of(&payer, &own).await;
        assert_eq!(outcome, Some(EntryOutcome::Done), "{case}");
        assert_eq!(world.rail.executions(&own), 1, "{case}");
    }
}

#[tokio::test]
async fn test_automatic_payment_over_a_contradicting_record_is_never_made() {
    // Another write stands where the executor accepted its own, made before or after a read
    // that got no answer: usage can't be established, and the payment is left to the user.
    for record in RECORDS {
        for against in [Against::WrittenAgain, Against::NotTaken] {
            let case = format!("{record:?}, {against:?}");
            let (world, mut payer, mut shop, key) = Box::pin(paid_once(false)).await;
            let request = Box::pin(requested(&world, &mut shop, &mut payer)).await;
            let target = record.target(&payer, &key).await;
            let value = held_value(&payer, &target).await;
            let write = write_against(&world, &payer, &target, &value, against);
            let (writes, _) = Box::pin(write).await;
            let unread = (record, Silent::Unanswered);
            let before = not_paid_unread(&world, &mut payer, &request, &key, unread, &case);
            Box::pin(before).await;
            writes();
            let after = not_paid_unread(&world, &mut payer, &request, &key, unread, &case);
            Box::pin(after).await;
            for _ in 0..2 {
                let error = Box::pin(not_paid(&world, &mut payer, &request, &key, &case)).await;
                assert_execution_held(&error, &case);
                let usage = Box::pin(payer.reconcile_allowance(&key)).await;
                assert_eq!(usage.unwrap(), None, "{case}");
            }
        }
    }
}

#[tokio::test]
async fn test_automatic_payment_without_a_record_is_never_made() {
    // The Dispatch no longer holds the Allowance or its ledger: that is a rollback, never
    // nothing spent (Paykit spec 8.3, Last ledger version), and stops the whole wallet. A read
    // with no answer before it doesn't say so.
    for record in RECORDS {
        let case = format!("{record:?}");
        let (world, mut payer, mut shop, key) = Box::pin(paid_once(false)).await;
        let request = Box::pin(requested(&world, &mut shop, &mut payer)).await;
        let target = record.target(&payer, &key).await;
        let dropped = payer.app().record_key(&target).unwrap();
        world.alice.dispatch().drop_record(&dropped).unwrap();
        let unread = (record, Silent::Unanswered);
        let first = not_paid_unread(&world, &mut payer, &request, &key, unread, &case);
        Box::pin(first).await;
        let error = Box::pin(not_paid(&world, &mut payer, &request, &key, &case)).await;
        let alarm = matches!(error, PaykitError::Client(AppError::Alarm(_)));
        assert!(alarm, "{case}: {error:?}");
        let error = Box::pin(not_paid(&world, &mut payer, &request, &key, &case)).await;
        let stopped = matches!(
            error,
            PaykitError::Client(AppError::Refused(ClientRefusal::Stopped))
        );
        assert!(stopped, "{case}: {error:?}");
    }
}

#[tokio::test]
async fn test_restored_executor_stays_resumed_while_its_ledger_is_unread() {
    // A restored wallet that goes on as the same executor: reads with no answer ask its user
    // for no resume, and pay nothing however many come. The call that pays reads both records.
    let (world, mut wallet, _payer, mut shop, key) = Box::pin(restored_and_verified()).await;
    let request = Box::pin(requested(&world, &mut shop, &mut wallet)).await;
    for silent in [Silent::Unanswered, Silent::Unreachable, Silent::Overtaken] {
        for record in RECORDS {
            let case = format!("{record:?}, {silent:?}");
            let unread = (record, silent);
            Box::pin(not_paid_unread(
                &world,
                &mut wallet,
                &request,
                &key,
                unread,
                &case,
            ))
            .await;
            assert!(!resume_needed(&wallet, &key).await, "{case}");
        }
    }
    Box::pin(paid(&world, &mut wallet, &request, &key, "answered")).await;
    assert_eq!(lifetime(&mut wallet, &key).await, "3");
}

/// What the read after one with no answer finds.
#[derive(Clone, Copy, Debug)]
enum Later {
    /// The ledger written again, not as this executor writes it.
    LedgerRewritten,
    /// The Allowance written again.
    AllowanceRewritten,
    /// The Allowance ended by another installation.
    Ended,
    /// The ledger moved on by payments of another installation, past what this one can follow.
    MovedOn,
    /// Both records as they were, and the wallet's complete history not readable.
    NoHistory,
}

#[tokio::test]
async fn test_restored_executor_pays_nothing_unless_the_next_answered_read_verifies() {
    // The reads with no answer leave the wallet resumed. What stands at the service has changed
    // meanwhile: the first read that shows it refuses the payment and every later one, and ends
    // the resume where it held.
    let resume_first = Refusal::HeldForUser(HeldForUserReason::AllowanceNotResumedAfterRestore);
    for later in [
        Later::LedgerRewritten,
        Later::AllowanceRewritten,
        Later::Ended,
        Later::MovedOn,
        Later::NoHistory,
    ] {
        for record in RECORDS {
            let case = format!("{later:?}, {record:?}");
            let (world, mut wallet, mut payer, mut shop, key) =
                Box::pin(restored_and_verified()).await;
            let request = Box::pin(requested(&world, &mut shop, &mut wallet)).await;
            let unread = (record, Silent::Unanswered);
            let before = not_paid_unread(&world, &mut wallet, &request, &key, unread, &case);
            Box::pin(before).await;
            match later {
                Later::LedgerRewritten => {
                    Box::pin(rewrite(&mut payer, &key, Collection::AllowanceLedgers)).await;
                }
                Later::AllowanceRewritten => {
                    Box::pin(rewrite(&mut payer, &key, Collection::Allowances)).await;
                }
                Later::Ended => {
                    Box::pin(payer.end_allowance(&key)).await.unwrap();
                }
                Later::MovedOn => {
                    for amount in ["3", "4"] {
                        let pays = assert_pays_under(&world, &mut shop, &mut payer, &key, amount);
                        Box::pin(pays).await;
                        world.clock.advance_ms(60_001);
                    }
                }
                Later::NoHistory => world.rail.set_history_unavailable(true),
            }
            let after = not_paid_unread(&world, &mut wallet, &request, &key, unread, &case);
            Box::pin(after).await;
            assert!(!resume_needed(&wallet, &key).await, "{case}");
            let error = Box::pin(not_paid(&world, &mut wallet, &request, &key, &case)).await;
            let is_ended = |error: &PaykitError| error.refusal() == Some(&Refusal::AllowanceEnded);
            match (later, record) {
                (Later::MovedOn, _) => {
                    assert_eq!(error.refusal(), Some(&resume_first), "{case}: {error:?}");
                }
                // Before its ledger gave no answer, the call before had read that the Allowance
                // ended.
                (Later::Ended, Record::Ledger) => assert!(is_ended(&error), "{case}: {error:?}"),
                _ => assert_execution_held(&error, &case),
            }
            // An Allowance that ended has nothing to resume.
            let ended = matches!(later, Later::Ended);
            assert_eq!(resume_needed(&wallet, &key).await, !ended, "{case}");
            let error = Box::pin(not_paid(&world, &mut wallet, &request, &key, &case)).await;
            assert_eq!(is_ended(&error), ended, "{case}: {error:?}");
            // Nor once a receive has brought the change.
            Box::pin(wallet.receive(None)).await.unwrap();
            let error = Box::pin(not_paid(&world, &mut wallet, &request, &key, &case)).await;
            assert!(!error.is_wait(), "{case}: {error:?}");
            assert_eq!(is_ended(&error), ended, "{case}: {error:?}");
        }
    }
}

#[tokio::test]
async fn test_grant_over_a_moved_ledger_with_an_unanswered_read_passes_when_called_again() {
    // The grant stands and the ledger moved on since: the resume of the grant, and its
    // confirmation after a restore and a `missed` item, read both records and then reconcile
    // the ledger, which reads them again. Each read in turn gets no answer.
    for confirms in [false, true] {
        for record in RECORDS {
            for after in 0..2 {
                let case = format!("confirms: {confirms}, {record:?} after {after}");
                let (world, mut wallet, _payer, _shop, key) =
                    Box::pin(restored_and_verified()).await;
                if confirms {
                    Box::pin(missed_item(&world, &mut wallet)).await;
                }
                let hold = wallet.allowance(&key).await.unwrap().hold;
                let service = world.alice.dispatch().clone();
                let state = |consented| (consented, service.tip_seq());
                let kept = (grants(&wallet, &key).await, granted(&wallet, &key).await);
                let approved = approvals(&wallet).await;
                let before = state(wallet.allowance(&key).await.unwrap().consented);
                assert_eq!(before.0, !confirms, "{case}");
                let path = record.path(&wallet, &key).await;
                for answered in [false, true] {
                    if !answered {
                        service.fail_next(Silent::Unanswered.fault(path.clone(), after));
                    }
                    let called = if confirms {
                        let made = wallet.confirm_allowance_executor(&hold, UserConfirmed::new());
                        Box::pin(made).await
                    } else {
                        Box::pin(wallet.resume_allowance_executor(&key)).await
                    };
                    let consented = wallet.allowance(&key).await.unwrap().consented;
                    if answered {
                        called.unwrap_or_else(|error| panic!("{case}: {error:?}"));
                        assert!(consented, "{case}");
                        break;
                    }
                    assert_to_try_again(&called.expect_err(&case), &case);
                    assert_eq!(state(consented), before, "{case}");
                    assert_eq!(approvals(&wallet).await, approved, "{case}");
                }
                let after = (grants(&wallet, &key).await, granted(&wallet, &key).await);
                assert_eq!(after, kept, "{case}");
            }
        }
    }
}

#[tokio::test]
async fn test_allowance_resume_beside_a_complete_history_waits_for_an_unanswered_read() {
    // The offer of a resume after a restore reads both records in turn, and more than once:
    // while one of the reads gets no answer it names no reason against a resume, which would
    // lead the user to end the Allowance.
    for moved_on in [false, true] {
        let (world, mut payer, mut shop, key) = Box::pin(paid_once(false)).await;
        let backup = Box::pin(payer.backup()).await.unwrap();
        if moved_on {
            for amount in ["3", "4"] {
                let pays = assert_pays_under(&world, &mut shop, &mut payer, &key, amount);
                Box::pin(pays).await;
                world.clock.advance_ms(60_001);
            }
        }
        drop(payer);
        let service = world.alice.dispatch().clone();
        for record in RECORDS {
            let mut wallet = Box::pin(restored_from(&world, &backup)).await;
            let path = record.path(&wallet, &key).await;
            let from = world.router.log().len();
            if !moved_on {
                service.fail_next(Silent::Unanswered.fault(path.clone(), 0));
                let error = Box::pin(wallet.allowance_resume(&key)).await;
                assert_to_try_again(&error.unwrap_err(), &format!("{record:?}"));
                let why = not_offered(&mut wallet, &key).await;
                assert_eq!(why, ResumeUnavailable::NotHeld, "{record:?}");
                assert!(!resume_needed(&wallet, &key).await, "{record:?}");
                continue;
            }
            let offer = offered(&mut wallet, &key).await;
            assert_eq!(offer.usage.lifetime().as_str(), "8");
            let reads = reads_since(&world, from, &path);
            assert!(reads > 2, "{record:?}: {reads}");
            for after in 0..reads {
                let case = format!("{record:?} after {after}");
                let before = service.tip_seq();
                service.fail_next(Silent::Unanswered.fault(path.clone(), after));
                let error = Box::pin(wallet.allowance_resume(&key)).await;
                assert_to_try_again(&error.expect_err(&case), &case);
                service.fail_next(Silent::Unanswered.fault(path.clone(), after));
                let made = wallet.confirm_allowance_resume(&offer, UserConfirmed::new());
                assert_to_try_again(&Box::pin(made).await.expect_err(&case), &case);
                assert_eq!(service.tip_seq(), before, "{case}");
                assert!(resume_needed(&wallet, &key).await, "{case}");
            }
            let again = Box::pin(wallet.allowance_resume(&key)).await.unwrap();
            assert!(matches!(again, AllowanceResume::Offered(_)), "{again:?}");
            let made = wallet.confirm_allowance_resume(&offer, UserConfirmed::new());
            let outcome = Box::pin(made).await.unwrap();
            assert!(matches!(outcome, ResumeOutcome::Resumed), "{outcome:?}");
            assert_eq!(lifetime(&mut wallet, &key).await, "8");
        }
    }
}
