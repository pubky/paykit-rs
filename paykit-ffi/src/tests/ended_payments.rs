//! A host ends the wait of a payment by hand while the wallet's Dispatch doesn't answer
//! ([`NativeWallet::stop_waiting_for_dispatch`]): until the attempt is saved nothing is paid, and
//! from there the payment runs to its outcome (Paykit spec 7.2).

use super::{
    lookups::{as_time_passes, soon},
    periods::{refusal, Wallets, ENDPOINT},
    wallet::run,
};
use crate::{
    Amount, NativeWallet, PaymentDecision, PaymentOptions, PaymentOutcome, PaymentResult,
    RequestId, WalletError,
};
use paykit_lib::{bodies::ListEndpoint, PaymentEndpointIdentifier, PaymentEndpointPayload};
use pubky_dispatch_core::enc::pubky_id;
use pubky_dispatch_harness::{Backend, World};
use std::{collections::BTreeMap, error::Error, mem::discriminant, sync::Arc, time::Duration};
use tokio::task::JoinHandle;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[derive(Clone, Copy, Debug, PartialEq)]
enum ByHand {
    Request,
    Period,
    Unrequested,
}

const BY_HAND: [ByHand; 3] = [ByHand::Request, ByHand::Period, ByHand::Unrequested];

type Call = JoinHandle<Result<PaymentResult, WalletError>>;

/// The seller's list for the payer, which a payment without a request goes by.
async fn publish_list(p: &Wallets, world: &World) -> TestResult {
    let buyer = world.identity("buyer")?.public();
    let list = BTreeMap::from([(
        PaymentEndpointIdentifier::new(ENDPOINT)?,
        ListEndpoint {
            payload: PaymentEndpointPayload::new("lnbc1list")?,
            single_use: false,
        },
    )]);
    p.payer.allow_connect(p.seller.identity().await?).await?;
    p.seller
        .lend(async |app| Box::pin(app.publish_list_to(buyer, list)).await)
        .await??;
    p.read(&p.payer).await
}

impl ByHand {
    /// The request it pays, if it pays one.
    async fn target(self, p: &Wallets, world: &World) -> TestResult<Option<RequestId>> {
        if self == Self::Unrequested {
            publish_list(p, world).await?;
            return Ok(None);
        }
        let request = p.send_request("btc", self == Self::Period).await?;
        if self == Self::Period {
            p.subscribe(&request).await?;
        }
        Ok(Some(request))
    }

    /// Make the payment and leave it under way.
    fn pay(self, p: &Wallets, request: &Option<RequestId>) -> TestResult<Call> {
        let options = PaymentOptions::default();
        let wallet = p.payer.clone();
        let Some(request) = request.clone() else {
            return Ok(unrequested(&wallet, p));
        };
        let period = p.first()?;
        Ok(tokio::spawn(async move {
            if self == Self::Period {
                wallet.pay_period(request, period, options).await
            } else {
                wallet.pay_request(request, options).await
            }
        }))
    }
}

fn btc() -> Amount {
    Amount {
        asset: "btc".into(),
        value: "1".into(),
    }
}

fn unrequested(wallet: &Arc<NativeWallet>, p: &Wallets) -> Call {
    let (wallet, seller) = (wallet.clone(), p.seller.clone());
    tokio::spawn(async move {
        let payee = seller.identity().await?;
        let options = PaymentOptions::default();
        wallet.pay_without_request(payee, btc(), options).await
    })
}

/// The outcome of the payment, or why there is none.
fn decided(result: PaymentResult) -> Result<PaymentOutcome, WalletError> {
    match result.decision {
        PaymentDecision::Outcome { outcome } => Ok(outcome),
        PaymentDecision::Error { error } => Err(error),
    }
}

/// The payment was ended before anything of it was saved.
async fn was_ended(call: Call) -> TestResult {
    refusal(decided(soon(call).await??), "retry_later", "wait_ended")?;
    Ok(())
}

async fn was_paid(call: Call) -> TestResult {
    let outcome = decided(soon(call).await??)?;
    assert!(
        matches!(outcome, PaymentOutcome::Paid { .. }),
        "{:?}",
        discriminant(&outcome)
    );
    Ok(())
}

/// Hold back the reads of the payer at its own Dispatch.
fn hold_reads(world: &World) -> TestResult {
    let own = pubky_id(&world.identity("buyer")?.public());
    world.hold_back("GET", &format!("/v1/{own}/"));
    Ok(())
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

/// Whether the call is still under way after the wallet had time to end it.
async fn goes_on<T>(call: &JoinHandle<T>) -> bool {
    tokio::time::sleep(Duration::from_millis(100)).await;
    !call.is_finished()
}

/// Ended while it reads, each payment answers so at once and leaves nothing; ended while its
/// attempt is written, it goes on and pays once.
async fn ends_until_its_attempt(world: &World) -> TestResult {
    let p = Box::pin(Wallets::open(world, false)).await?;
    let mut paid = 0;
    for what in BY_HAND {
        let request = Box::pin(what.target(&p, world)).await?;
        soon(p.payer.flush()).await?;
        hold_reads(world)?;
        let call = what.pay(&p, &request)?;
        held_back(world).await;
        p.payer.stop_waiting_for_dispatch();
        was_ended(call)
            .await
            .map_err(|error| format!("{what:?}: {error}"))?;
        assert!(p.payer.transport.unanswered.borrow().is_some(), "{what:?}");
        assert_eq!(soon(p.payer.payments()).await?.len(), paid, "{what:?}");
        world.let_go();
        // A read after a call without an answer first asks whether the Dispatch answers again.
        as_time_passes(world, p.read(&p.payer)).await?;
        soon(p.payer.resume_payments()).await?;
        assert_eq!(p.account.count(), paid, "{what:?}");

        world.hold_back("POST", "/ops");
        let call = what.pay(&p, &request)?;
        held_back(world).await;
        p.payer.stop_waiting_for_dispatch();
        assert!(goes_on(&call).await, "{what:?}");
        world.let_go();
        was_paid(call)
            .await
            .map_err(|error| format!("{what:?}: {error}"))?;
        paid += 1;
        assert_eq!(p.account.count(), paid, "{what:?}");
        assert_eq!(soon(p.payer.payments()).await?.len(), paid, "{what:?}");
    }
    p.close().await
}

#[test]
fn test_payment_by_hand_ends_until_its_attempt_is_written() {
    run(Backend::Scripted, ends_until_its_attempt);
    run(Backend::Service, ends_until_its_attempt);
}

/// Of two payments without a request to one contact, the second waits behind the first. The stop
/// means the first, which is under way: only the second pays.
async fn stop_means_the_call_under_way(world: &World) -> TestResult {
    let p = Box::pin(Wallets::open(world, false)).await?;
    publish_list(&p, world).await?;
    soon(p.payer.flush()).await?;
    hold_reads(world)?;
    let first = unrequested(&p.payer, &p);
    held_back(world).await;
    let second = unrequested(&p.payer, &p);
    assert!(goes_on(&second).await);
    p.payer.stop_waiting_for_dispatch();
    was_ended(first).await?;
    held_back(world).await;
    assert!(goes_on(&second).await);
    world.let_go();
    was_paid(second).await?;
    assert_eq!(p.account.count(), 1);
    assert_eq!(soon(p.payer.payments()).await?.len(), 1);
    p.close().await
}

#[test]
fn test_payment_by_hand_ended_leaves_the_one_behind_it() {
    run(Backend::Scripted, stop_means_the_call_under_way);
    run(Backend::Service, stop_means_the_call_under_way);
}

/// An automatic payment under an Allowance isn't one the user waits for: a stop doesn't end it.
async fn automatic_payment_goes_on(world: &World) -> TestResult {
    let p = Box::pin(Wallets::open(world, true)).await?;
    let allowance = Box::pin(p.allowance()).await?;
    let request = p.send_request("btc", false).await?;
    soon(p.payer.flush()).await?;
    hold_reads(world)?;
    let paying = tokio::spawn({
        let wallet = p.payer.clone();
        async move {
            wallet
                .pay_under_allowance(request, allowance.into(), None)
                .await
        }
    });
    held_back(world).await;
    p.payer.stop_waiting_for_dispatch();
    assert!(goes_on(&paying).await);
    world.let_go();
    was_paid(paying).await?;
    assert_eq!(p.account.count(), 1);
    p.close().await
}

#[test]
fn test_payment_under_an_allowance_does_not_end() {
    run(Backend::Scripted, automatic_payment_goes_on);
    run(Backend::Service, automatic_payment_goes_on);
}
