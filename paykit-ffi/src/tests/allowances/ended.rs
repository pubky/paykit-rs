//! A host ends the wait of an Allowance call while the wallet's Dispatch doesn't answer
//! ([`NativeWallet::stop_waiting_for_dispatch`]).

use super::*;
use crate::{
    tests::{
        ended_payments::{queued, LocalRead},
        lookups::soon,
    },
    MessageDelivery,
};
use pubky_dispatch_client::app::{WaitingCall, WaitingCalls};
use pubky_dispatch_core::enc::pubky_id;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};
use tokio::task::JoinHandle;

/// The calls that propose, answer or withdraw. The end of an accepted Allowance reads nothing
/// here: `executor::ended` covers it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Call {
    Propose,
    ProposeExecutable,
    Accept,
    AcceptExecutable,
    Reject,
    /// Take back the own proposal.
    Withdraw,
    /// The same of one that approved automatic payments.
    WithdrawExecutable,
}

const CALLS: [Call; 7] = [
    Call::Propose,
    Call::ProposeExecutable,
    Call::Accept,
    Call::AcceptExecutable,
    Call::Reject,
    Call::Withdraw,
    Call::WithdrawExecutable,
];

impl Call {
    /// What the call is made with: the shop, or the record of a proposal just made.
    async fn target(self, wallet: &NativeWallet, shop: &mut Paykit) -> TestResult<Vec<u8>> {
        let role = match self {
            Self::Propose | Self::ProposeExecutable => return Ok(shop.identity().into()),
            Self::Accept | Self::Reject => AllowanceRole::Allowee,
            Self::AcceptExecutable => AllowanceRole::Allower,
            Self::Withdraw => {
                let role = AllowanceRole::Allowee;
                let to = shop.identity().into();
                return Ok(wallet.propose_allowance(to, role, terms()).await?.record);
            }
            Self::WithdrawExecutable => {
                let to = shop.identity().into();
                let proposing = wallet.propose_executable_allowance(to, terms(), true);
                return Ok(proposing.await?.record);
            }
        };
        Ok(Box::pin(incoming(wallet, shop, role)).await?.record)
    }

    /// Make the call and leave it under way.
    fn make(self, wallet: &Arc<NativeWallet>, target: Vec<u8>) -> JoinHandle<Answer> {
        let wallet = wallet.clone();
        tokio::spawn(async move {
            let sent = match self {
                Self::Propose => {
                    let role = AllowanceRole::Allowee;
                    wallet.propose_allowance(target, role, terms()).await?
                }
                Self::ProposeExecutable => {
                    let proposing = wallet.propose_executable_allowance(target, terms(), true);
                    proposing.await?
                }
                Self::Accept => return Ok(told(wallet.accept_allowance(target).await?)),
                Self::AcceptExecutable => {
                    let accepting = wallet.accept_executable_allowance(target, true);
                    return Ok(told(accepting.await?));
                }
                Self::Reject => return Ok(told(wallet.reject_allowance(target).await?)),
                Self::Withdraw | Self::WithdrawExecutable => {
                    return Ok(told(wallet.end_allowance(target).await?));
                }
            };
            Ok((sent.msg_id, Some(sent.delivery)))
        })
    }
}

/// The message a call sent, and what a proposal tells of its delivery.
type Answer = Result<(String, Option<MessageDelivery>), WalletError>;

fn told(msg_id: String) -> (String, Option<MessageDelivery>) {
    (msg_id, None)
}

/// Ends once a request is held back.
async fn held_back(world: &World) {
    soon(async {
        while world.held_back_now() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

/// Hold back the wallet's reads at its own Dispatch.
fn hold_reads(world: &World) -> TestResult {
    let own = pubky_id(&world.identity("buyer")?.public());
    world.hold_back("GET", &format!("/v1/{own}/"));
    Ok(())
}

/// The status of each Allowance the wallet shows, by its record.
async fn shown(wallet: &NativeWallet) -> TestResult<Vec<(Vec<u8>, AllowanceStatus)>> {
    let listed = soon(wallet.allowances()).await?;
    assert!(listed.complete && listed.left_out == 0);
    let mut shown: Vec<_> = listed
        .entries
        .into_iter()
        .map(|view| (view.record, view.status))
        .collect();
    shown.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(shown)
}

/// Each call ends at once while it only reads, with its own code, and leaves nothing: no batch
/// goes out and the wallet shows what it showed. The same call made again meanwhile makes its own
/// reads, isn't ended by the first stop or by the one for a request, and does its work once the
/// Dispatch answers.
async fn ends_while_it_reads(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, mut shop) = Box::pin(parties(world, root.path())).await?;
    for call in CALLS {
        let target = Box::pin(call.target(&wallet, &mut shop)).await?;
        soon(wallet.flush()).await?;
        let before = shown(&wallet).await?;
        let batches = Arc::new(AtomicUsize::new(0));
        let count = batches.clone();
        world.distort(move |request, _| {
            if request.method == "POST" && request.path_and_query.ends_with("/ops") {
                count.fetch_add(1, Ordering::SeqCst);
            }
        });

        hold_reads(world)?;
        let ended = call.make(&wallet, target.clone());
        held_back(world).await;
        wallet.stop_waiting_for_dispatch();
        refused(soon(ended).await?, "retry_later", "wait_ended")
            .map_err(|error| format!("{call:?}: {error}"))?;
        assert!(wallet.transport.unanswered.borrow().is_some(), "{call:?}");

        let again = call.make(&wallet, target);
        held_back(world).await;
        wallet.stop_waiting_for_first_try();
        assert_eq!(batches.load(Ordering::SeqCst), 0, "{call:?}");
        world.let_go();
        let (msg_id, delivery) = soon(again).await??;
        assert!(
            delivery.is_none_or(|delivery| delivery == QUEUED),
            "{call:?}"
        );
        delivered(&wallet, msg_id).await?;

        // One proposal more, or the one there was accepted or gone.
        let after = shown(&wallet).await?;
        let count = |shown: &[(Vec<u8>, AllowanceStatus)], status| {
            shown.iter().filter(|(_, is)| *is == status).count()
        };
        let (proposed, accepted) = match call {
            Call::Propose | Call::ProposeExecutable => (1, 0),
            Call::Accept | Call::AcceptExecutable => (-1, 1),
            Call::Reject | Call::Withdraw | Call::WithdrawExecutable => (-1, 0),
        };
        for (status, more) in [
            (AllowanceStatus::Proposed, proposed),
            (AllowanceStatus::Accepted, accepted),
        ] {
            let (was, is) = (count(&before, status), count(&after, status));
            assert_eq!(
                Some(is),
                was.checked_add_signed(more),
                "{call:?} {status:?}"
            );
        }
        Box::pin(receive_shop(&wallet, &mut shop)).await?;
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_call_ended_while_it_reads_leaves_nothing() {
    run(Backend::Scripted, ends_while_it_reads);
    run(Backend::Service, ends_while_it_reads);
}

/// A proposal waits for its turn behind a call that only reads what the wallet holds. A stop doesn't
/// end it: it is sent once that call has ended.
async fn proposal_goes_on_behind_a_local_read(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, mut shop) = Box::pin(parties(world, root.path())).await?;
    let target = Box::pin(Call::Propose.target(&wallet, &mut shop)).await?;
    soon(wallet.flush()).await?;
    let before = shown(&wallet).await?.len();
    let read = LocalRead::hold(&wallet).await;
    let proposing = Call::Propose.make(&wallet, target);
    queued(&wallet).await;
    wallet.stop_waiting_for_dispatch();
    read.end().await?;
    let (msg_id, _) = soon(proposing).await??;
    delivered(&wallet, msg_id).await?;
    assert_eq!(shown(&wallet).await?.len(), before + 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_proposal_behind_a_local_read_is_sent() {
    run(Backend::Scripted, proposal_goes_on_behind_a_local_read);
    run(Backend::Service, proposal_goes_on_behind_a_local_read);
}

/// A withdrawal ended once it knew the records has taken back the approval of automatic payments. The
/// payee accepts the proposal then: the user has to approve such payments again. Without the
/// withdrawal they are approved.
async fn withdrawal_takes_the_approval_back(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, mut shop) = Box::pin(parties(world, root.path())).await?;
    for withdrawn in [false, true] {
        let call = Call::WithdrawExecutable;
        let record = Box::pin(call.target(&wallet, &mut shop)).await?;
        soon(wallet.flush()).await?;
        let proposed = soon(wallet.allowance(record.clone())).await?;
        if withdrawn {
            hold_reads(world)?;
            let ended = call.make(&wallet, record.clone());
            held_back(world).await;
            wallet.stop_waiting_for_dispatch();
            refused(soon(ended).await?, "retry_later", "wait_ended")?;
            world.let_go();
        }
        Box::pin(receive_shop(&wallet, &mut shop)).await?;
        let offers = shop.allowances().await?;
        let of = |offer: &&sdk::AllowanceView| offer.allowance_id.as_str() == proposed.allowance_id;
        let offer = offers.iter().find(of).ok_or("the proposal is gone")?;
        Box::pin(shop.accept_allowance(&offer.record)).await?;
        shop.flush().await?;
        Box::pin(receive(&wallet)).await?;
        let view = soon(wallet.allowance(record)).await?;
        assert_eq!(view.status, AllowanceStatus::Accepted);
        assert_eq!(view.confirmation_needed, withdrawn);
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_withdrawal_ended_has_taken_back_the_approval() {
    run(Backend::Scripted, withdrawal_takes_the_approval_back);
    run(Backend::Service, withdrawal_takes_the_approval_back);
}

/// A proposal whose batch is under way answers `Kept` when the host ends it, and reaches the shop
/// once, with no call of the host. Until its batch is accepted the wallet doesn't list it, though
/// it tells its delivery.
async fn proposal_is_kept(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, mut shop) = Box::pin(parties(world, root.path())).await?;
    for call in [Call::Propose, Call::ProposeExecutable] {
        let target = Box::pin(call.target(&wallet, &mut shop)).await?;
        soon(wallet.flush()).await?;
        let before = shown(&wallet).await?;
        world.hold_back("POST", "/ops");
        let proposing = call.make(&wallet, target);
        held_back(world).await;
        wallet.stop_waiting_for_dispatch();
        let (msg_id, delivery) = soon(proposing).await??;
        let kept = |delivery: &Option<MessageDelivery>| {
            matches!(delivery, Some(MessageDelivery::Kept { .. }))
        };
        assert!(kept(&delivery), "{call:?}: {delivery:?}");
        let told = soon(wallet.message_delivery(msg_id.clone())).await?;
        assert!(kept(&told), "{call:?}: {told:?}");
        assert_eq!(shown(&wallet).await?, before, "{call:?}");

        world.let_go();
        soon(async {
            while shop.allowances().await?.len() == before.len() {
                Box::pin(shop.receive(None)).await?;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            TestResult::Ok(())
        })
        .await?;
        delivered(&wallet, msg_id).await?;
        let after = shown(&wallet).await?;
        assert_eq!(after.len(), before.len() + 1, "{call:?}");
        Box::pin(receive_shop(&wallet, &mut shop)).await?;
        assert_eq!(shop.allowances().await?.len(), after.len(), "{call:?}");
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_proposal_ended_in_its_write_is_kept_and_goes_once() {
    run(Backend::Scripted, proposal_is_kept);
    run(Backend::Service, proposal_is_kept);
}

/// The host ends a call at the answer of a read, and what the wallet asks after that.
#[derive(Default)]
pub(in crate::tests) struct EndedAt {
    pub(in crate::tests) calls: WaitingCalls,
    ended: Mutex<Option<WaitingCall>>,
    reads: AtomicUsize,
    /// The batches sent after that.
    batches: AtomicUsize,
}

impl EndedAt {
    /// End the call at the answer of its `at`th read, from 0.
    pub(in crate::tests) fn read(world: &World, at: usize) -> TestResult<Arc<Self>> {
        let own = format!("/v1/{}/", pubky_id(&world.identity("buyer")?.public()));
        let this = Arc::new(Self::default());
        let ends = this.clone();
        world.distort(move |request, _| {
            if !request.path_and_query.starts_with(&own) {
                return;
            }
            let mut ended = ends.ended.lock().unwrap();
            if request.path_and_query.ends_with("/ops") {
                ends.batches
                    .fetch_add(usize::from(ended.is_some()), Ordering::SeqCst);
            } else if request.method == "GET" && ends.reads.fetch_add(1, Ordering::SeqCst) == at {
                *ended = Some(ends.calls.add());
            }
        });
        Ok(this)
    }
}

/// Make the call on the SDK itself, which the host ends as `at` says.
async fn made(
    wallet: &NativeWallet,
    call: Call,
    target: &[u8],
    at: &EndedAt,
) -> TestResult<Result<Option<sdk::MessageDelivery>, sdk::PaykitError>> {
    let target = crate::fixed(target.to_vec(), "target")?;
    let made = wallet.lend(async |app| {
        app.calls_give_way_to(&at.calls);
        let confirmed = UserConfirmed::new();
        let terms = || SignedTerms::try_from(terms()).unwrap();
        match call {
            Call::Propose => {
                let role = sdk::AllowanceRole::Allowee;
                let sent = Box::pin(app.propose_allowance(target, role, terms())).await?;
                Ok(Some(sent.delivery))
            }
            Call::ProposeExecutable => {
                let proposing = app.propose_executable_allowance(target, terms(), confirmed);
                Ok(Some(Box::pin(proposing).await?.delivery))
            }
            Call::Accept => Box::pin(app.accept_allowance(&target)).await.map(|_| None),
            Call::AcceptExecutable => {
                let accepting = app.accept_executable_allowance(&target, confirmed);
                Box::pin(accepting).await.map(|_| None)
            }
            Call::Reject => Box::pin(app.reject_allowance(&target)).await.map(|_| None),
            Call::Withdraw | Call::WithdrawExecutable => {
                Box::pin(app.end_allowance(&target)).await.map(|_| None)
            }
        }
    });
    Ok(soon(made).await?)
}

/// Whether the host ended the call, which then says so and nothing else.
pub(in crate::tests) fn was_ended<T>(
    world: &World,
    at: &EndedAt,
    made: Result<T, sdk::PaykitError>,
) -> TestResult<bool> {
    world.distort(|_, _| ());
    let ended = at.ended.lock().unwrap().take().is_some();
    let wait_ended = sdk::Refusal::NotNow(sdk::NotNowReason::WaitEnded);
    match made {
        Ok(_) if !ended => Ok(false),
        Ok(_) => Err("the call was made though the host ended it".into()),
        Err(sdk::PaykitError::Refused(refusal)) if ended && refusal == wait_ended => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Whichever read of a call was the last one answered when the host ended it, up to the one right
/// before its write: nothing of the call is saved, so nothing goes with a later receive, and the
/// same call made again starts anew. What the call wrote for a message that it read stands.
async fn ends_at_each_read(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, mut shop) = Box::pin(parties(world, root.path())).await?;
    for call in CALLS {
        let target = Box::pin(call.target(&wallet, &mut shop)).await?;
        let read_writes = call == Call::Propose;
        let own = async || -> TestResult<Vec<_>> {
            let shown = soon(wallet.allowances()).await?.entries;
            let own = shown
                .into_iter()
                .filter(|view| view.proposed_here || view.record == target);
            Ok(own.map(|view| (view.record, view.status)).collect())
        };
        // Twice at each read, since a call that was ended leaves none that goes on with it.
        for read in (0..).flat_map(|read| [read; 2]) {
            assert!(read < 100, "{call:?}: the call never wrote");
            // The Dispatch takes only so many messages a minute.
            world.advance_ms(60_000);
            if read_writes {
                // The read of the feed then writes: the shop took a proposal back.
                let role = AllowanceRole::Allowee;
                let taken_back = Box::pin(incoming(&wallet, &mut shop, role)).await?;
                let offers = shop.allowances().await?;
                let of = |offer: &&sdk::AllowanceView| {
                    offer.allowance_id.as_str() == taken_back.allowance_id
                };
                let offer = offers.iter().find(of).ok_or("no proposal of the shop")?;
                shop.end_allowance(&offer.record).await?;
            }
            soon(wallet.flush()).await?;
            let before = own().await?;
            let at = EndedAt::read(world, read)?;
            let made = Box::pin(made(&wallet, call, &target, &at)).await?;
            if !was_ended(world, &at, made)? {
                break;
            }
            // Only what the shop's message changes may be written, in the read that brought it.
            assert!(
                read_writes || at.batches.load(Ordering::SeqCst) == 0,
                "{call:?} {read}"
            );
            Box::pin(receive(&wallet)).await?;
            soon(wallet.flush()).await?;
            assert_eq!(own().await?, before, "{call:?} {read}");
        }
        Box::pin(receive_shop(&wallet, &mut shop)).await?;
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_call_ended_at_any_read_saves_nothing() {
    run(Backend::Scripted, ends_at_each_read);
    run(Backend::Service, ends_at_each_read);
}

/// An acceptance that an earlier call saved and couldn't send goes with the next one. Since it is
/// saved, that call isn't ended, though it reads before it sends.
async fn saved_answer_is_not_ended(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, mut shop) = Box::pin(parties(world, root.path())).await?;
    let record = Box::pin(Call::Accept.target(&wallet, &mut shop)).await?;
    soon(wallet.flush()).await?;
    let shop_id = shop.identity();
    let never = EndedAt::read(world, usize::MAX)?;
    // A batch from before that can't go holds up the one of the acceptance.
    world.unreachable("POST", "/ops");
    let kept = Box::pin(made(&wallet, Call::Propose, &shop_id, &never)).await??;
    assert!(matches!(kept, Some(sdk::MessageDelivery::Kept { .. })));
    world.unreachable("POST", "/ops");
    let failed = Box::pin(made(&wallet, Call::Accept, &record, &never)).await?;
    assert!(
        matches!(
            &failed,
            Err(sdk::PaykitError::Client(app::AppError::Ahead { .. }))
        ),
        "{failed:?}"
    );

    let at = EndedAt::read(world, 0)?;
    Box::pin(made(&wallet, Call::Accept, &record, &at)).await??;
    assert!(at.ended.lock().unwrap().take().is_some());
    let view = soon(wallet.allowance(record)).await?;
    assert_eq!(view.status, AllowanceStatus::Accepted);
    Box::pin(receive_shop(&wallet, &mut shop)).await?;
    let offers = shop.allowances().await?;
    let accepted = |offer: &&sdk::AllowanceView| offer.status == sdk::AllowanceStatus::Accepted;
    assert_eq!(offers.iter().filter(accepted).count(), 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_answer_saved_by_an_earlier_call_is_not_ended() {
    run(Backend::Scripted, saved_answer_is_not_ended);
    run(Backend::Service, saved_answer_is_not_ended);
}

/// An answer that writes already isn't ended: it returns the Dispatch's answer. A call that waits
/// behind it isn't ended either, nor is one made after the host asked.
async fn answer_is_not_ended(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, mut shop) = Box::pin(parties(world, root.path())).await?;
    let to = shop.identity().to_vec();
    for call in [
        Call::Accept,
        Call::AcceptExecutable,
        Call::Reject,
        Call::Withdraw,
    ] {
        let record = Box::pin(call.target(&wallet, &mut shop)).await?;
        soon(wallet.flush()).await?;
        world.hold_back("POST", "/ops");
        let answering = call.make(&wallet, record.clone());
        held_back(world).await;
        let behind = Call::Propose.make(&wallet, to.clone());
        wallet.stop_waiting_for_dispatch();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !answering.is_finished() && !behind.is_finished(),
            "{call:?}"
        );
        world.let_go();
        let (msg_id, _) = soon(answering).await??;
        delivered(&wallet, msg_id).await?;
        let (msg_id, delivery) = soon(behind).await??;
        assert_eq!(delivery, Some(QUEUED), "{call:?}");
        delivered(&wallet, msg_id).await?;
        let view = soon(wallet.allowance(record)).await;
        if matches!(call, Call::Reject | Call::Withdraw) {
            refused(view, "permanent", "not_found")?;
        } else {
            assert_eq!(view?.status, AllowanceStatus::Accepted, "{call:?}");
        }

        // With none under way it says nothing about the next one.
        wallet.stop_waiting_for_dispatch();
        let (msg_id, delivery) = soon(Call::Propose.make(&wallet, to.clone())).await??;
        assert_eq!(delivery, Some(QUEUED), "{call:?}");
        delivered(&wallet, msg_id).await?;
        Box::pin(receive_shop(&wallet, &mut shop)).await?;
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_answer_in_its_write_and_later_calls_are_not_ended() {
    run(Backend::Scripted, answer_is_not_ended);
    run(Backend::Service, answer_is_not_ended);
}
