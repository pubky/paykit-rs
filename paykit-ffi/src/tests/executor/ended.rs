//! A host ends the wait for the confirmation of a resume, or for the end of an Allowance that pays,
//! while the wallet's Dispatch doesn't answer ([`NativeWallet::stop_waiting_for_dispatch`]).

use super::*;
use crate::{
    tests::{
        allowances::ended::{was_ended, EndedAt},
        lookups::soon,
    },
    AllowanceResumeToken,
};
use paykit_sdk::UserConfirmed;
use pubky_dispatch_client::app::{AppEvent, WaitingCalls};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use pubky_dispatch_core::enc::pubky_id;
use std::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{sync::watch, task::JoinHandle};

/// The way to the Dispatch. Its reads of the wallet's own account wait from the one numbered
/// `from` on, or get no answer.
struct Reads {
    inner: Arc<dyn Transport>,
    own: String,
    from: watch::Sender<usize>,
    seen: AtomicUsize,
    held: AtomicUsize,
    unanswered: AtomicBool,
}

impl Reads {
    /// Hold those from the `from`th on, counted from now.
    fn hold_from(&self, from: usize) {
        self.seen.store(0, Ordering::SeqCst);
        self.held.store(0, Ordering::SeqCst);
        self.from.send_replace(from);
    }

    fn let_go(&self) {
        self.from.send_replace(usize::MAX);
    }

    /// Ends once a read waits.
    async fn held(&self) {
        soon(async {
            while self.held.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
    }
}

impl Transport for Reads {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            if request.method == "GET" && request.path_and_query.starts_with(&self.own) {
                let number = self.seen.fetch_add(1, Ordering::SeqCst);
                if number >= *self.from.borrow() {
                    if self.unanswered.load(Ordering::SeqCst) {
                        return Err(TransportError::Timeout);
                    }
                    self.held.fetch_add(1, Ordering::SeqCst);
                    let mut from = self.from.subscribe();
                    let _ = from.wait_for(|from| number < *from).await;
                }
            }
            self.inner.send(request).await
        })
    }
}

/// Confirm the resume and leave the call under way.
fn confirm(
    wallet: &Arc<NativeWallet>,
    token: &Arc<AllowanceResumeToken>,
) -> JoinHandle<Result<ResumeOutcome, WalletError>> {
    let (wallet, token) = (wallet.clone(), token.clone());
    tokio::spawn(async move { wallet.confirm_allowance_resume(token, true).await })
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

/// The payer restored on another device after it paid once, with the way its reads take.
async fn restore(world: &World, p: &mut Parties) -> TestResult<(Arc<NativeWallet>, Arc<Reads>)> {
    let id = p.payer.app_id().await?;
    let backup = p.payer.backup().await?;
    Box::pin(p.checkout("1")).await?;
    p.payer
        .lend(async |app| app.app_mut().flush_cursor().await)
        .await??;
    p.payer.shutdown().await?;
    let directory = p._directory.path().join("restored");
    std::fs::create_dir(&directory)?;
    let mut restoring = (*host(world, &directory, p.account.clone())).clone();
    restoring.rail = Arc::new(p.account.rail_without_restored_history());
    let reads = Arc::new(Reads {
        inner: restoring.transport,
        own: format!("/v1/{}/", pubky_id(&p.buyer)),
        from: watch::Sender::new(usize::MAX),
        seen: AtomicUsize::new(0),
        held: AtomicUsize::new(0),
        unanswered: AtomicBool::new(false),
    });
    restoring.transport = reads.clone();
    Ok((restoring.restore(id, backup).await?, reads))
}

/// After a restore. Ended while it reads for the resume, the confirmation keeps nothing, and the
/// same offer stands. Ended in the reads after the resume was kept, it fails as where those get no
/// answer, and the view shows what is missing: the Allowance's own confirmation.
async fn after_a_restore(world: &World, by_the_host: bool) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let record = Box::pin(p.accept()).await?;
    let (restored, reads) = Box::pin(restore(world, &mut p)).await?;
    receive(&restored).await?;
    super::super::reconcile::finish(&restored).await?;
    soon(restored.flush()).await?;

    // The offer makes the reads that its confirmation makes before the resume is kept.
    reads.hold_from(usize::MAX);
    let AllowanceResume::Offered { offer } = restored.allowance_resume(record.clone()).await?
    else {
        return Err("expected a resume to confirm".into());
    };
    let before_it_is_kept = reads.seen.load(Ordering::SeqCst);
    assert!(before_it_is_kept > 0 && offer.confirms_allowance);

    for read in 0..before_it_is_kept {
        if !by_the_host {
            // Ended at the answer of the read instead, so also with nothing left to read.
            assert!(confirmed_until(world, &restored, &offer.token.0, read)
                .await?
                .is_none());
            continue;
        }
        reads.hold_from(read);
        let ended = confirm(&restored, &offer.token);
        reads.held().await;
        restored.stop_waiting_for_dispatch();
        refusal(soon(ended).await?, "retry_later", "wait_ended")
            .map_err(|error| format!("read {read}: {error}"))?;
        reads.let_go();
    }
    let view = restored.allowance(record.clone()).await?;
    assert!(view.resume_needed && view.confirmation_needed && !view.consented);

    reads.unanswered.store(!by_the_host, Ordering::SeqCst);
    reads.hold_from(before_it_is_kept);
    let ended = confirm(&restored, &offer.token);
    if by_the_host {
        reads.held().await;
        restored.stop_waiting_for_dispatch();
    }
    refusal(soon(ended).await?, "retry_later", "dispatch_unavailable")?;
    assert!(restored.transport.unanswered.borrow().is_some());
    reads.let_go();
    let view = restored.allowance(record.clone()).await?;
    assert!(!view.resume_needed && view.confirmation_needed && !view.consented);
    restored.confirm_allowance_executor(view.hold, true).await?;
    let view = restored.allowance(record).await?;
    assert!(!view.resume_needed && !view.confirmation_needed && view.consented);
    if by_the_host {
        ends_at_each_read(world, &restored, &offer.token.0).await?;
    }
    restored.shutdown().await?;
    Ok(())
}

/// Confirm the resume on the SDK itself. What it answers, or `None` where the host ended it at the
/// answer of its `read`th read, from 0.
async fn confirmed_until(
    world: &World,
    wallet: &NativeWallet,
    offer: &paykit_sdk::AllowanceResumeOffer,
    read: usize,
) -> TestResult<Option<paykit_sdk::ResumeOutcome>> {
    let at = EndedAt::read(world, read)?;
    let mut outcome = None;
    let made = wallet.lend(async |app| {
        app.calls_give_way_to(&at.calls);
        let confirming = app.confirm_allowance_resume(offer, UserConfirmed::new());
        Box::pin(confirming).await.map(|told| outcome = Some(told))
    });
    let made = soon(made).await?;
    Ok(if was_ended(world, &at, made)? {
        None
    } else {
        outcome
    })
}

/// A confirmation that no longer fits tells what stands now, except where the host ended it
/// before, at the last of its reads too: what the ended reads left out isn't what stands.
async fn ends_at_each_read(
    world: &World,
    wallet: &NativeWallet,
    offer: &paykit_sdk::AllowanceResumeOffer,
) -> TestResult {
    for read in 0.. {
        assert!(read < 100, "the call never answered");
        if let Some(outcome) = confirmed_until(world, wallet, offer, read).await? {
            let changed = matches!(outcome, paykit_sdk::ResumeOutcome::Changed(_));
            assert!(changed && read > 0);
            break;
        }
    }
    Ok(())
}

async fn ended_after_a_restore(world: &World) -> TestResult {
    Box::pin(after_a_restore(world, true)).await
}

async fn unanswered_after_a_restore(world: &World) -> TestResult {
    Box::pin(after_a_restore(world, false)).await
}

#[test]
fn test_allowance_resume_ended_before_and_after_it_is_kept() {
    run(Backend::Scripted, ended_after_a_restore);
    run(Backend::Service, ended_after_a_restore);
}

/// What the ended reads after the resume was kept are compared with.
#[test]
fn test_allowance_resume_without_an_answer_after_it_is_kept() {
    run(Backend::Scripted, unanswered_after_a_restore);
    run(Backend::Service, unanswered_after_a_restore);
}

/// After a provider loss the resume is a batch. Ended while it reads, the confirmation writes
/// none. The batch itself isn't ended. One kept from an earlier try, whose answer was lost, is
/// sent again before anything is read: ended there, it stays kept, and the same confirmation is
/// taken later with one grant in all.
async fn after_a_loss(world: &World, answer_lost: bool) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let payer = p.payer.clone();
    let record = Box::pin(p.accept()).await?;
    let before = grant_count(&payer, &record).await?;
    Box::pin(lose_service(world, &mut p, &payer)).await?;
    let AllowanceResume::Offered { offer } = payer.allowance_resume(record.clone()).await? else {
        return Err("expected a resume to confirm".into());
    };
    soon(payer.flush()).await?;

    world.hold_back("GET", &format!("/v1/{}/", pubky_id(&p.buyer)));
    let ended = confirm(&payer, &offer.token);
    held_back(world).await;
    payer.stop_waiting_for_dispatch();
    refusal(soon(ended).await?, "retry_later", "wait_ended")?;
    world.let_go();
    assert_eq!(grant_count(&payer, &record).await?, before);

    if answer_lost {
        world.lose_answer("POST", "/ops");
        let lost = soon(confirm(&payer, &offer.token)).await?;
        refusal(lost, "outcome_unknown", "transport_no_answer")?;
    }
    world.hold_back("POST", "/ops");
    let confirming = confirm(&payer, &offer.token);
    held_back(world).await;
    payer.stop_waiting_for_dispatch();
    if answer_lost {
        refusal(soon(confirming).await?, "retry_later", "wait_ended")?;
        world.let_go();
        let taken = soon(confirm(&payer, &offer.token)).await??;
        assert!(matches!(taken, ResumeOutcome::Resumed));
    } else {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!confirming.is_finished());
        world.let_go();
        assert!(matches!(soon(confirming).await??, ResumeOutcome::Resumed));
    }
    assert_eq!(grant_count(&payer, &record).await?, before + 1);
    let view = payer.allowance(record).await?;
    assert!(!view.resume_needed && !view.confirmation_needed && view.consented);
    payer.shutdown().await?;
    Ok(())
}

async fn after_a_loss_in_its_write(world: &World) -> TestResult {
    Box::pin(after_a_loss(world, false)).await
}

async fn after_a_loss_with_a_kept_write(world: &World) -> TestResult {
    Box::pin(after_a_loss(world, true)).await
}

#[test]
fn test_allowance_resume_after_a_loss_is_not_ended_in_its_write() {
    run(Backend::Scripted, after_a_loss_in_its_write);
    run(Backend::Service, after_a_loss_in_its_write);
}

#[test]
fn test_allowance_resume_ended_while_an_earlier_write_goes_again() {
    run(Backend::Scripted, after_a_loss_with_a_kept_write);
    run(Backend::Service, after_a_loss_with_a_kept_write);
}

/// After a provider loss the confirmation reads what its batch wrote. Ended there, it fails as
/// where that read gets no answer. The resume is written, and the same confirmation made again
/// finds it: one grant in all.
async fn after_the_write_of_a_loss(world: &World, by_the_host: bool) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let payer = p.payer.clone();
    let record = Box::pin(p.accept()).await?;
    let before = grant_count(&payer, &record).await?;
    Box::pin(lose_service(world, &mut p, &payer)).await?;
    let AllowanceResume::Offered { offer } = payer.allowance_resume(record.clone()).await? else {
        return Err("expected a resume to confirm".into());
    };
    soon(payer.flush()).await?;

    let own = format!("/v1/{}/records/", pubky_id(&p.buyer));
    world.hold_back_after(("POST", "/ops"), "GET", &own);
    let ended = confirm(&payer, &offer.token);
    held_back(world).await;
    if by_the_host {
        payer.stop_waiting_for_dispatch();
    } else {
        world.lose_answer("GET", &own);
        world.let_go();
    }
    refusal(soon(ended).await?, "retry_later", "dispatch_unavailable")?;
    assert!(payer.transport.unanswered.borrow().is_some());
    world.let_go();
    assert_eq!(grant_count(&payer, &record).await?, before + 1);

    let taken = soon(confirm(&payer, &offer.token)).await??;
    assert!(matches!(taken, ResumeOutcome::Resumed));
    assert_eq!(grant_count(&payer, &record).await?, before + 1);
    let view = payer.allowance(record).await?;
    assert!(!view.resume_needed && !view.confirmation_needed && view.consented);
    payer.shutdown().await?;
    Ok(())
}

async fn ended_after_the_write_of_a_loss(world: &World) -> TestResult {
    Box::pin(after_the_write_of_a_loss(world, true)).await
}

async fn unanswered_after_the_write_of_a_loss(world: &World) -> TestResult {
    Box::pin(after_the_write_of_a_loss(world, false)).await
}

#[test]
fn test_allowance_resume_after_a_loss_ended_after_its_write() {
    run(Backend::Scripted, ended_after_the_write_of_a_loss);
    run(Backend::Service, ended_after_the_write_of_a_loss);
}

/// What the ended read after the batch is compared with.
#[test]
fn test_allowance_resume_after_a_loss_without_an_answer_after_its_write() {
    run(Backend::Scripted, unanswered_after_the_write_of_a_loss);
    run(Backend::Service, unanswered_after_the_write_of_a_loss);
}

/// The shop gets one end of its one Allowance.
async fn ended_once(shop: &mut Paykit) -> TestResult {
    let mut ends = 0;
    for _ in 0..3 {
        let events = Box::pin(shop.receive(None)).await?.report.events;
        ends += events
            .iter()
            .filter(|event| {
                matches!(event, AppEvent::MessageReceived { kind, .. } if kind == "paykit.allowance_end")
            })
            .count();
    }
    assert_eq!(ends, 1);
    let shown = shop.allowances().await?;
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].status, paykit_sdk::AllowanceStatus::Ended);
    Ok(())
}

/// End the Allowance and leave the call under way.
fn end(wallet: &Arc<NativeWallet>, record: &[u8]) -> JoinHandle<Result<String, WalletError>> {
    let (wallet, record) = (wallet.clone(), record.to_vec());
    tokio::spawn(async move { wallet.end_allowance(record).await })
}

/// An end whose batch is under way when the host ends the call is kept: the call answers, and the
/// Allowance has ended here, though it isn't recorded. Nothing is paid under it from then on,
/// after a start of the app and with the Dispatch still away too. The end goes by itself, once.
async fn end_is_kept(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let record = Box::pin(p.accept()).await?;
    let request = Box::pin(p.checkout("1")).await?;
    soon(p.payer.flush()).await?;
    Box::pin(receive_app(&mut p.shop)).await?;

    world.hold_back("POST", "/ops");
    let ending = end(&p.payer, &record);
    held_back(world).await;
    p.payer.stop_waiting_for_dispatch();
    let sent = soon(ending).await??;
    assert!(p.payer.transport.unanswered.borrow().is_some());
    let is_kept = async |wallet: &NativeWallet| -> TestResult<bool> {
        let delivery = soon(wallet.message_delivery(sent.clone())).await?;
        let view = soon(wallet.allowance(record.clone())).await?;
        assert_eq!(view.status, AllowanceStatus::Ended);
        let kept = matches!(delivery, Some(crate::MessageDelivery::Kept { .. }));
        assert_eq!(view.end_not_recorded, kept);
        Ok(kept)
    };
    assert!(is_kept(&p.payer).await?);
    let app_id = p.payer.app_id().await?;
    soon(p.payer.shutdown()).await?;
    world.let_go();

    // Its first payment after the start needs a read of the deny list first.
    let pay = |wallet: &Arc<NativeWallet>| {
        let (wallet, record, request) = (wallet.clone(), record.clone(), request.clone());
        async move { decision(soon(wallet.pay_under_allowance(request, record, None)).await?) }
    };
    world.unreachable("POST", "/ops");
    let wallet = soon(p.host.load(app_id)).await?;
    assert!(is_kept(&wallet).await?);
    refusal(pay(&wallet).await, "retry_later", "read_again")?;
    world.unreachable("POST", "/ops");
    soon(wallet.receive()).await?;
    world.unreachable("POST", "/ops");
    refusal(pay(&wallet).await, "permanent", "allowance_ended")?;
    assert!(is_kept(&wallet).await?);
    soon(async {
        while is_kept(&wallet).await? {
            wallet.receive().await?;
        }
        TestResult::Ok(())
    })
    .await?;
    refusal(pay(&wallet).await, "permanent", "allowance_ended")?;
    assert_eq!(p.account.count(), 0);
    soon(wallet.flush()).await?;

    ended_once(&mut p.shop).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_end_ended_in_its_write_is_kept_and_goes_once() {
    run(Backend::Scripted, end_is_kept);
    run(Backend::Service, end_is_kept);
}

/// A restored wallet reads before it ends an Allowance. Stopped while it reads, the call leaves
/// nothing: the Allowance is still accepted. The same call made again ends it, once.
async fn end_while_it_reads(world: &World) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let record = Box::pin(p.accept()).await?;
    let (restored, reads) = Box::pin(restore(world, &mut p)).await?;
    Box::pin(receive_app(&mut p.shop)).await?;

    // Twice, since the next call makes its own reads.
    for _ in 0..2 {
        reads.hold_from(0);
        let ending = end(&restored, &record);
        reads.held().await;
        restored.stop_waiting_for_dispatch();
        refusal(soon(ending).await?, "retry_later", "wait_ended")?;
        reads.let_go();
    }
    receive(&restored).await?;
    let view = restored.allowance(record.clone()).await?;
    assert_eq!(view.status, AllowanceStatus::Accepted);
    assert!(!view.end_not_recorded);

    soon(restored.end_allowance(record.clone())).await?;
    let view = restored.allowance(record).await?;
    assert_eq!(view.status, AllowanceStatus::Ended);
    assert!(!view.end_not_recorded);
    soon(restored.flush()).await?;
    ended_once(&mut p.shop).await?;
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_allowance_end_ended_while_it_reads_leaves_it_accepted() {
    run(Backend::Scripted, end_while_it_reads);
    run(Backend::Service, end_while_it_reads);
}

/// After a provider loss an end is kept before the last read for its batch. Stopped at that read
/// the call fails as where the read gets no answer, the Allowance has ended here, and the next
/// receive records it. What that receive writes isn't the host's to end.
async fn end_kept_before_its_batch(world: &World, by_the_host: bool) -> TestResult {
    let mut p = Box::pin(Parties::open(world)).await?;
    let payer = p.payer.clone();
    let record = Box::pin(p.accept()).await?;
    Box::pin(lose_service(world, &mut p, &payer)).await?;
    soon(payer.flush()).await?;

    let own = format!("/v1/{}/records/", pubky_id(&p.buyer));
    let ending = if by_the_host {
        world.hold_back("GET", &own);
        let ending = end(&payer, &record);
        held_back(world).await;
        payer.stop_waiting_for_dispatch();
        ending
    } else {
        world.lose_answer("GET", &own);
        end(&payer, &record)
    };
    let failed = soon(ending).await?;
    refusal(failed, "outcome_unknown", "transport_no_answer")?;
    let view = soon(payer.allowance(record.clone())).await?;
    assert_eq!(view.status, AllowanceStatus::Ended);
    assert!(view.end_not_recorded);
    world.let_go();

    // The SDK's own receive, told directly: the host's stop finds no call of its own here.
    let calls = WaitingCalls::default();
    world.hold_back("POST", "/ops");
    let (reader, told) = (payer.clone(), calls.clone());
    let receiving = tokio::spawn(async move {
        let receive = reader.lend(async |app| {
            app.calls_give_way_to(&told);
            Box::pin(app.receive(None)).await.map(drop)
        });
        receive.await
    });
    held_back(world).await;
    let _stopped = calls.add();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!receiving.is_finished());
    world.let_go();
    soon(receiving).await???;
    let view = soon(payer.allowance(record)).await?;
    assert_eq!(view.status, AllowanceStatus::Ended);
    assert!(!view.end_not_recorded);
    soon(payer.flush()).await?;
    ended_once(&mut p.shop).await?;
    payer.shutdown().await?;
    Ok(())
}

async fn end_ended_before_its_batch(world: &World) -> TestResult {
    Box::pin(end_kept_before_its_batch(world, true)).await
}

async fn end_unanswered_before_its_batch(world: &World) -> TestResult {
    Box::pin(end_kept_before_its_batch(world, false)).await
}

#[test]
fn test_allowance_end_ended_after_it_is_kept_goes_with_a_receive() {
    run(Backend::Scripted, end_ended_before_its_batch);
    run(Backend::Service, end_ended_before_its_batch);
}

/// What the ended read before the batch is compared with.
#[test]
fn test_allowance_end_without_an_answer_after_it_is_kept() {
    run(Backend::Scripted, end_unanswered_before_its_batch);
    run(Backend::Service, end_unanswered_before_its_batch);
}
