//! What a resume and the end of a reconciliation wait for: no contact, whoever can't be reached
//! (Paykit spec 7.2, 7.3; Dispatch spec 11).

use super::*;
use crate::{tests::reconcile, ReconciliationFinish};

/// The call under test.
#[derive(Clone, Copy, PartialEq)]
enum Call {
    Resume,
    Finish,
}

/// A message is queued for a contact whose Homeserver never answers. The call returns without
/// asking it, with nothing open or with a payment to somebody else, whose proof then reaches the
/// payee with no other call of the host. With `also_payee` the payee doesn't answer either: the
/// call still returns, and the proof goes once she does.
async fn call_waits_for_no_contact(
    world: &World,
    call: Call,
    open_payment: bool,
    also_payee: bool,
) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (mut wallet, homes, host, silent) =
        Box::pin(opened(world, root.path(), account.clone())).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    if open_payment {
        // The method takes the payment, and can't say yet whether it is made.
        account.throw_after_charge.store(true, Ordering::SeqCst);
        account.lookup_pending.store(true, Ordering::SeqCst);
        let request = Box::pin(requested(&mut seller, &wallet, "open")).await?;
        let paying = Box::pin(wallet.pay_request(request, PaymentOptions::default()));
        let answer = soon(paying).await?.decision;
        let PaymentDecision::Outcome { outcome } = answer else {
            return Err("the payment was not left open".into());
        };
        assert!(matches!(outcome, PaymentOutcome::Pending { .. }));
        soon(wallet.flush()).await?;
    }
    let restored = tempfile::tempdir()?;
    if call == Call::Finish {
        let (app_id, backup) = (wallet.app_id().await?, wallet.backup().await?);
        wallet.shutdown().await?;
        let host = configured_host(world, restored.path(), account.clone(), None);
        let mut host = Arc::into_inner(host).unwrap();
        host.home = homes.clone();
        wallet = Arc::new(host).restore(app_id, backup).await?;
        reconcile::receive(&wallet, 0).await?;
    }
    soon(wallet.publish_list_to(silent.into(), list("lno1away"))).await?;
    if also_payee {
        homes.silence_with_dispatch(world, seller.identity());
    }
    account.lookup_pending.store(false, Ordering::SeqCst);

    let asked = homes.asked.lock().unwrap().len();
    assert_eq!(asked, 0);
    match call {
        Call::Resume => {
            let outcomes = soon(Box::pin(wallet.resume_payments())).await?;
            assert_eq!(outcomes.len(), usize::from(open_payment));
        }
        Call::Finish => {
            let ended = soon(Box::pin(wallet.finish_reconciliation())).await?;
            assert!(matches!(
                ended,
                ReconciliationFinish::Done { report: Some(_) }
            ));
        }
    }
    let asked = homes.asked.lock().unwrap().clone();
    assert!(!asked.contains(&silent));
    if open_payment {
        let payments = soon(wallet.payments()).await?;
        assert!(matches!(payments[0].stage, crate::PaymentStage::Finished));
        if also_payee {
            // Only the proof's own task waits for the payee.
            homes.asked(1).await;
            homes.gate.add_permits(1);
        }
        received(&mut seller, "paykit.payment_proof", 1).await?;
        assert_eq!(account.count(), 1);
    }
    homes.asked(usize::from(also_payee)).await;
    wallet.shutdown().await?;
    Ok(())
}

async fn resume_waits_for_no_contact(world: &World) -> TestResult {
    Box::pin(call_waits_for_no_contact(world, Call::Resume, false, false)).await
}

async fn resume_of_a_payment_waits_for_no_contact(world: &World) -> TestResult {
    Box::pin(call_waits_for_no_contact(world, Call::Resume, true, false)).await
}

async fn resume_of_a_payment_waits_for_no_payee(world: &World) -> TestResult {
    Box::pin(call_waits_for_no_contact(world, Call::Resume, true, true)).await
}

async fn finish_waits_for_no_contact(world: &World) -> TestResult {
    Box::pin(call_waits_for_no_contact(world, Call::Finish, false, false)).await
}

async fn finish_of_a_payment_waits_for_no_contact(world: &World) -> TestResult {
    Box::pin(call_waits_for_no_contact(world, Call::Finish, true, false)).await
}

#[test]
fn test_lookups_hold_up_no_resume() {
    run(Backend::Scripted, resume_waits_for_no_contact);
    run(Backend::Service, resume_waits_for_no_contact);
}

#[test]
fn test_lookups_hold_up_no_resume_of_another_payment() {
    run(Backend::Scripted, resume_of_a_payment_waits_for_no_contact);
    run(Backend::Service, resume_of_a_payment_waits_for_no_contact);
}

#[test]
fn test_lookups_of_the_payee_hold_up_no_resume() {
    run(Backend::Scripted, resume_of_a_payment_waits_for_no_payee);
    run(Backend::Service, resume_of_a_payment_waits_for_no_payee);
}

#[test]
fn test_lookups_hold_up_no_finish_of_a_reconciliation() {
    run(Backend::Scripted, finish_waits_for_no_contact);
    run(Backend::Service, finish_waits_for_no_contact);
}

#[test]
fn test_lookups_hold_up_no_finish_with_another_payment() {
    run(Backend::Scripted, finish_of_a_payment_waits_for_no_contact);
    run(Backend::Service, finish_of_a_payment_waits_for_no_contact);
}

/// The network drops right after a payment, so its outcome isn't written. A resume writes it,
/// without waiting for the payee, whose Homeserver doesn't answer yet. Once it does, the proof
/// reaches her with no other call of the host.
async fn proof_of_a_kept_outcome_goes_after_the_resume(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account.clone())).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let request = Box::pin(requested(&mut seller, &wallet, "dropped")).await?;
    account.park.store(true, Ordering::SeqCst);
    let paying = {
        let wallet = wallet.clone();
        tokio::spawn(async move { wallet.pay_request(request, PaymentOptions::default()).await })
    };
    soon(account.entered.notified()).await;
    world.unreachable("POST", "/ops");
    account.finish.notify_one();
    let PaymentDecision::Outcome { outcome } = soon(paying).await??.decision else {
        return Err("the payment has no outcome".into());
    };
    assert!(matches!(
        outcome,
        PaymentOutcome::PaidOutcomeUnwritten { .. }
    ));

    homes.silence_with_dispatch(world, seller.identity());
    let outcomes = soon(Box::pin(wallet.resume_payments())).await?;
    assert!(matches!(outcomes.as_slice(), [PaymentOutcome::Paid { .. }]));
    let payments = soon(wallet.payments()).await?;
    assert!(matches!(payments[0].stage, crate::PaymentStage::Finished));
    homes.asked(1).await;
    homes.gate.close();
    received(&mut seller, "paykit.payment_proof", 1).await?;
    assert_eq!(account.count(), 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_proof_of_a_kept_outcome_goes_after_the_resume() {
    run(
        Backend::Scripted,
        proof_of_a_kept_outcome_goes_after_the_resume,
    );
    run(
        Backend::Service,
        proof_of_a_kept_outcome_goes_after_the_resume,
    );
}
