//! The executor's grant while the Dispatch doesn't show a record it needs (Paykit spec 8.3). A
//! read that says nothing of the record now decides nothing: the call asks for a later try,
//! writes nothing, and passes when it is made again, with no new confirmation. A record that
//! contradicts what the user approved still leaves the grant to the user.

use std::sync::Arc;

use paykit_lib::records::{AllowanceRecord, PendingAllowanceRecord};
use paykit_lib::Collection;
use paykit_sdk::{
    AllowanceHold, AllowanceRole, AppScopes, HeldForUserReason, Paykit, PaykitError, Refusal,
    ResumeOutcome,
};
use pubky_dispatch_client::app::{AppError, RecordTarget, UserConfirmed};
use pubky_dispatch_client::error::ClientError;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::http::ErrorCode;

use super::resume::{offered, restored_with_offer};
use super::shown::{allowance_target, held_value, ledger_target};
use super::{accepted_not_granted, accepted_proposal_of, approvals, first_grant, grants};
use super::{granted, missed_item};
use crate::common::{put_sealed_at, store, ReadHook, World};

/// A record the grant of an Allowance reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Record {
    /// The Allowance's own.
    Allowance,
    /// Its ledger.
    Ledger,
    /// The proposal it was accepted from, deleted since.
    Proposal,
}

/// How a read says nothing of its record now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Silent {
    /// No answer comes to the request.
    Unanswered,
    /// The Dispatch can't be reached.
    Unreachable,
    /// The answer is of before what the app has seen since.
    Overtaken,
}

impl Silent {
    /// The fault that the read of `path` after `after` others meets.
    pub(super) fn fault(self, path: String, after: usize) -> Fault {
        match self {
            Self::Unanswered => Fault::Unanswered { path, after },
            Self::Unreachable => Fault::Unreachable { path, after },
            Self::Overtaken => {
                assert_eq!(after, 0, "an earlier head takes the next read");
                Fault::Head {
                    path,
                    at: Some(1),
                    forked: false,
                }
            }
        }
    }
}

impl Record {
    pub(super) async fn target(self, payer: &Paykit, key: &[u8; 32]) -> RecordTarget {
        match self {
            Self::Allowance => allowance_target(payer, key).await,
            Self::Ledger => ledger_target(payer, key).await,
            Self::Proposal => {
                let family = Collection::AllowanceProposals;
                RecordTarget::new(
                    pubky_dispatch_client::app::Collection::new(
                        family.name(),
                        family.fixed_policy(),
                    ),
                    &allowance_target(payer, key).await.natural_key,
                )
            }
        }
    }

    /// The path of a read of it alone.
    pub(super) async fn path(self, payer: &Paykit, key: &[u8; 32]) -> String {
        let target = self.target(payer, key).await;
        format!(
            "/records/{}",
            b64(&payer.app().record_key(&target).unwrap())
        )
    }
}

/// The call that makes the grant: with `confirmed` the user's confirmation for that hold, else
/// the resume of what they approved before.
async fn grant(
    payer: &mut Paykit,
    key: &[u8; 32],
    confirmed: Option<&AllowanceHold>,
) -> paykit_sdk::Result<()> {
    match confirmed {
        Some(hold) => Box::pin(payer.confirm_allowance_executor(hold, UserConfirmed::new())).await,
        None => Box::pin(payer.resume_allowance_executor(key)).await,
    }
}

/// `error` asks for the same call later and for nothing of the user (the bindings'
/// `RetryLater`, `dispatch_unavailable`).
pub(super) fn assert_to_try_again(error: &PaykitError, case: &str) {
    assert!(
        matches!(error.refusal(), Some(Refusal::DispatchUnavailable(_))) && error.is_wait(),
        "{case}: {error:?}"
    );
}

/// `result` leaves the grant to the user.
fn assert_held(result: paykit_sdk::Result<()>, case: &str) {
    assert_execution_held(&result.expect_err(case), case);
}

/// `error` leaves the executor's use of the Allowance to the user.
pub(super) fn assert_execution_held(error: &PaykitError, case: &str) {
    assert!(
        matches!(
            error.refusal(),
            Some(Refusal::HeldForUser(
                HeldForUserReason::AllowanceExecutionHeld(_)
            ))
        ) && !error.is_wait(),
        "{case}: {error:?}"
    );
}

/// The reads of a first grant in their order, each with how many reads of its record come
/// before it. The last reads the grant back once it applied.
const FIRST_GRANT: [(Record, usize); 5] = [
    (Record::Allowance, 0),
    (Record::Ledger, 0),
    (Record::Proposal, 0),
    (Record::Proposal, 1),
    (Record::Allowance, 1),
];

/// One read of `payer`'s grant of the Allowance at `key` gets no answer, the one of `record`
/// after `after` others: the call is to be made again and wrote nothing, unless the read came
/// after the grant's own write; and made again as it was, it leaves one grant and the consent.
async fn passes_once_answered(
    world: &World,
    payer: &mut Paykit,
    key: &[u8; 32],
    confirmed: Option<&AllowanceHold>,
    (record, after): (Record, usize),
    silent: Silent,
) {
    let case = format!("{record:?} after {after}, {silent:?}, {confirmed:?}");
    let service = world.alice.dispatch().clone();
    let path = record.path(payer, key).await;
    service.fail_next(silent.fault(path, after));
    let before = (
        service.tip_seq(),
        grants(payer, key).await,
        granted(payer, key).await,
        approvals(payer).await,
    );
    let error = grant(payer, key, confirmed).await.expect_err(&case);
    assert_to_try_again(&error, &case);
    assert!(!payer.allowance(key).await.unwrap().consented, "{case}");
    if (record, after) != (Record::Allowance, 1) {
        let now = (
            service.tip_seq(),
            grants(payer, key).await,
            granted(payer, key).await,
            approvals(payer).await,
        );
        assert_eq!(now, before, "{case}");
    }
    grant(payer, key, confirmed)
        .await
        .unwrap_or_else(|error| panic!("{case}: {error:?}"));
    assert_eq!(grants(payer, key).await, 1, "{case}");
    let view = payer.allowance(key).await.unwrap();
    assert!(
        view.consented && !view.confirmation_needed,
        "{case}: {view:?}"
    );
    assert_eq!(view.executor_app_id, Some(payer.app_id()), "{case}");
}

#[tokio::test]
async fn test_first_grant_with_an_unanswered_read_passes_when_resumed_again() {
    // The payer accepted the seller's proposal with automatic execution. Each read of its first
    // grant in turn says nothing of the record: the user approved already and has nothing to
    // decide.
    for (read, silent) in FIRST_GRANT
        .into_iter()
        .flat_map(|read| [(read, Silent::Unanswered), (read, Silent::Unreachable)])
        .chain(
            FIRST_GRANT
                .into_iter()
                .filter(|(_, after)| *after == 0)
                .map(|read| (read, Silent::Overtaken)),
        )
    {
        let scopes = AppScopes::new().allowance_execute().build().unwrap();
        let (world, mut payer, _shop, key) = Box::pin(accepted_proposal_of(
            store(),
            scopes,
            AllowanceRole::Allowee,
        ))
        .await;
        Box::pin(passes_once_answered(
            &world, &mut payer, &key, None, read, silent,
        ))
        .await;
    }
}

#[tokio::test]
async fn test_confirmed_grant_with_an_unanswered_read_passes_when_confirmed_again() {
    // The user confirms after a `missed` item, before the first grant and once it was made.
    // The host calls again with the confirmation it keeps, without asking the user again.
    let first = FIRST_GRANT.map(|read| (read, false));
    let made = [(Record::Allowance, 0), (Record::Ledger, 0)].map(|read| (read, true));
    for (read, granted_before) in first.into_iter().chain(made) {
        let (world, mut payer, _shop, key) = if granted_before {
            Box::pin(first_grant()).await
        } else {
            Box::pin(accepted_not_granted(store())).await
        };
        Box::pin(missed_item(&world, &mut payer)).await;
        let view = payer.allowance(&key).await.unwrap();
        assert!(view.confirmation_needed && !view.consented, "{view:?}");
        Box::pin(passes_once_answered(
            &world,
            &mut payer,
            &key,
            Some(&view.hold),
            read,
            Silent::Unanswered,
        ))
        .await;
    }
}

/// [`accepted_not_granted`], the payer's wallet loaded again behind a [`ReadHook`]: the world,
/// the wallet, the Allowance's key and the hook.
async fn accepted_with_hook() -> (World, Paykit, [u8; 32], Arc<ReadHook>) {
    let disk = store();
    let (world, payer, _shop, key) = Box::pin(accepted_not_granted(disk.clone())).await;
    let app_id = payer.app_id();
    drop(payer);
    let reads = Arc::new(ReadHook::new(Arc::clone(&world.router)));
    let loaded = world.load_with_transport(&world.alice, disk, app_id, reads.clone());
    let payer = Box::pin(loaded).await;
    (world, payer, key, reads)
}

#[tokio::test]
async fn test_first_grant_whose_second_proposal_read_shows_nothing_passes_when_resumed_again() {
    // The proposal is read twice, and the second answer shows no record: it is of before the
    // deletion, or the Dispatch has forgotten the deletion since the first. Neither speaks
    // against the grant, and the next call decides it.
    for forgotten in [false, true] {
        let (world, mut payer, key, reads) = Box::pin(accepted_with_hook()).await;
        let path = Record::Proposal.path(&payer, &key).await;
        let proposal = Record::Proposal.target(&payer, &key).await;
        let proposal = payer.app().record_key(&proposal).unwrap();
        let service = world.alice.dispatch().clone();
        reads.after_read(&path.clone(), move || {
            if forgotten {
                service.drop_record(&proposal).unwrap();
            } else {
                service.fail_next(Fault::Head {
                    path,
                    at: Some(1),
                    forked: false,
                });
            }
        });
        let case = format!("forgotten: {forgotten}");
        let before = world.alice.dispatch().tip_seq();
        let error = grant(&mut payer, &key, None).await.expect_err(&case);
        assert!(reads.fired(), "{case}");
        assert_to_try_again(&error, &case);
        assert_eq!(world.alice.dispatch().tip_seq(), before, "{case}");
        assert_eq!(grants(&payer, &key).await, 0, "{case}");
        grant(&mut payer, &key, None).await.unwrap();
        assert_eq!(grants(&payer, &key).await, 1, "{case}");
        assert!(payer.allowance(&key).await.unwrap().consented, "{case}");
    }
}

#[tokio::test]
async fn test_first_grant_whose_second_proposal_read_fails_keeps_what_the_answer_says() {
    // The second read of the proposal fails with an answer under `503`. One the Dispatch
    // signed, also with a code this client doesn't know, keeps its code and the time it asks
    // for (Dispatch wire 7.6). One it didn't sign is no answer. The next call grants.
    for (code, signed) in [
        ("a_later_code", true),
        ("unavailable", true),
        ("unavailable", false),
    ] {
        let case = format!("{code}, signed: {signed}");
        let (world, mut payer, key, reads) = Box::pin(accepted_with_hook()).await;
        let path = Record::Proposal.path(&payer, &key).await;
        let service = world.alice.dispatch().clone();
        let known = ErrorCode::Unavailable;
        let answer = match (code, signed) {
            ("a_later_code", _) => Fault::UnknownCode {
                path: path.clone(),
                status: 503,
                code: code.into(),
                retry_after: Some(7),
            },
            (_, true) => Fault::Error {
                path: path.clone(),
                code: known,
                current: serde_json::Value::Null,
            },
            (_, false) => Fault::ErrorSignedWith {
                path: path.clone(),
                code: known,
                secret: [9; 32],
            },
        };
        reads.after_read(&path, move || service.fail_next(answer));
        let before = world.alice.dispatch().tip_seq();
        let error = grant(&mut payer, &key, None).await.expect_err(&case);
        assert!(reads.fired() && error.is_wait(), "{case}: {error:?}");
        match (&error, signed) {
            (PaykitError::Client(AppError::Dispatch(answer)), true) => match answer {
                ClientError::UnknownCode {
                    status,
                    code: shown,
                    retry_after,
                } => assert_eq!(
                    (*status, shown.as_str(), *retry_after),
                    (503, code, Some(7))
                ),
                known => assert_eq!(known.code(), Some(ErrorCode::Unavailable), "{case}"),
            },
            (_, true) => panic!("{case}: {error:?}"),
            (_, false) => assert_to_try_again(&error, &case),
        }
        assert_eq!(world.alice.dispatch().tip_seq(), before, "{case}");
        assert_eq!(grants(&payer, &key).await, 0, "{case}");
        grant(&mut payer, &key, None).await.unwrap();
        assert_eq!(grants(&payer, &key).await, 1, "{case}");
        assert!(payer.allowance(&key).await.unwrap().consented, "{case}");
    }
}

#[tokio::test]
async fn test_allowance_resume_with_an_unanswered_read_passes_when_made_again() {
    // The offer to resume after a restore, and its confirmation, read the Allowance and its
    // ledger too: with no answer to one of them nothing is offered or kept, and the same call
    // passes later.
    for (record, confirms) in [
        (Record::Allowance, false),
        (Record::Ledger, false),
        (Record::Allowance, true),
        (Record::Ledger, true),
    ] {
        let case = format!("{record:?}, confirms: {confirms}");
        let (world, _payer, _shop, mut wallet, key) =
            Box::pin(restored_with_offer(Some("7"))).await;
        let offer = offered(&mut wallet, &key).await;
        let service = world.alice.dispatch().clone();
        let path = record.path(&wallet, &key).await;
        service.fail_next(Fault::Unanswered { path, after: 0 });
        let before = service.tip_seq();
        let error = if confirms {
            let made = wallet.confirm_allowance_resume(&offer, UserConfirmed::new());
            Box::pin(made).await.map(|_| ()).expect_err(&case)
        } else {
            let read = Box::pin(wallet.allowance_resume(&key)).await;
            read.map(|_| ()).expect_err(&case)
        };
        assert_to_try_again(&error, &case);
        assert_eq!(service.tip_seq(), before, "{case}");
        assert!(wallet.allowance(&key).await.unwrap().resume_needed);
        if !confirms {
            offered(&mut wallet, &key).await;
        }
        let made = wallet.confirm_allowance_resume(&offer, UserConfirmed::new());
        let outcome = Box::pin(made).await.unwrap();
        assert!(matches!(outcome, ResumeOutcome::Resumed), "{outcome:?}");
        assert!(!wallet.allowance(&key).await.unwrap().resume_needed);
    }
}

/// What a record shows that contradicts the grant the user approved.
#[derive(Clone, Copy, Debug)]
pub(super) enum Against {
    /// Another own app wrote it again.
    WrittenAgain,
    /// Another own app's write stands there that no app takes.
    NotTaken,
}

/// Another own app of `payer`'s joins and, once the write returned is called, writes `value` at
/// `target` as `against` says, with the position the write takes.
pub(super) async fn write_against(
    world: &World,
    payer: &Paykit,
    target: &RecordTarget,
    value: &[u8],
    against: Against,
) -> (impl FnOnce() + Send + 'static, u64) {
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(world.join(&world.alice, "phone", scopes)).await;
    Box::pin(phone.receive(None)).await.unwrap();
    // Sealed for another record, its write is one no app takes.
    let sealed_at = match against {
        Against::WrittenAgain => payer.app().record_key(target).unwrap(),
        Against::NotTaken => [0; 32],
    };
    let put = put_sealed_at(&world.alice, &phone, target, value, &sealed_at);
    let keys = world.alice.identity().app_keys("phone");
    let service = world.alice.dispatch().clone();
    let written = service.tip_seq() + 1;
    let writes = move || assert_eq!(service.app_op(&keys, put).unwrap(), written);
    (writes, written)
}

#[tokio::test]
async fn test_first_grant_over_a_contradicting_record_stays_held_for_the_user() {
    // Another write stands where the grant needs the ledger or the deleted proposal the user
    // approved, also one that lands between the two reads of the proposal: every call holds
    // the grant for the user and writes nothing, also after a read that got no answer.
    for (record, against, between_reads) in [
        (Record::Ledger, Against::WrittenAgain, false),
        (Record::Ledger, Against::NotTaken, false),
        (Record::Proposal, Against::WrittenAgain, false),
        (Record::Proposal, Against::NotTaken, false),
        (Record::Proposal, Against::WrittenAgain, true),
        (Record::Proposal, Against::NotTaken, true),
    ] {
        let case = format!("{record:?}, {against:?}, between the reads: {between_reads}");
        let (world, mut payer, key, reads) = Box::pin(accepted_with_hook()).await;
        let hold = payer.allowance(&key).await.unwrap().hold;
        let target = record.target(&payer, &key).await;
        let value = if record == Record::Ledger {
            held_value(&payer, &target).await
        } else {
            let accepted = held_value(&payer, &allowance_target(&payer, &key).await).await;
            let accepted = AllowanceRecord::read(&accepted, &payer.identity()).unwrap();
            let again = PendingAllowanceRecord::new(&payer.identity(), accepted.proposal);
            again.unwrap().to_json().unwrap()
        };
        let (writes, written) =
            Box::pin(write_against(&world, &payer, &target, &value, against)).await;
        let path = record.path(&payer, &key).await;
        if between_reads {
            reads.after_read(&path, writes);
        } else {
            writes();
        }
        for confirmed in [None, None, Some(&hold), Some(&hold)] {
            assert_held(grant(&mut payer, &key, confirmed).await, &case);
        }
        assert_eq!(reads.fired(), between_reads, "{case}");
        let after = 0;
        let unanswered = Fault::Unanswered { path, after };
        world.alice.dispatch().fail_next(unanswered);
        let error = grant(&mut payer, &key, None).await.expect_err(&case);
        assert_to_try_again(&error, &case);
        assert_held(grant(&mut payer, &key, None).await, &case);
        assert_eq!(world.alice.dispatch().tip_seq(), written, "{case}");
        assert_eq!(grants(&payer, &key).await, 0, "{case}");
        assert!(!payer.allowance(&key).await.unwrap().consented, "{case}");
    }
}
