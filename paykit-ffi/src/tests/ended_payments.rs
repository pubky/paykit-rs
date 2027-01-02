//! A host ends the wait of a payment by hand while the wallet's Dispatch doesn't answer
//! ([`NativeWallet::stop_waiting_for_dispatch`]): until the attempt is saved nothing is paid. From
//! there the payment runs until the method has answered, and is told as made at once then, with
//! the rest left to a resume (Paykit spec 7.2).

use super::{
    lookups::{as_time_passes, soon},
    method::Account,
    periods::{receive, refusal, Wallets, ENDPOINT},
    slow_pay::recorded,
    wallet::{configured_shop_seller, enrolled_wallet, run},
};
use crate::{
    Amount, NativeWallet, PaymentDecision, PaymentOptions, PaymentOutcome, PaymentResult,
    RequestId, WalletError, WalletScopes,
};
use paykit_lib::{bodies::ListEndpoint, PaymentEndpointIdentifier, PaymentEndpointPayload};
use paykit_sdk::PaykitConfig;
use pubky_dispatch_client::app::AppConfig;
use pubky_dispatch_core::enc::pubky_id;
use pubky_dispatch_harness::{Backend, World};
use std::{
    collections::BTreeMap,
    error::Error,
    mem::discriminant,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio::{sync::Notify, task::JoinHandle};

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

pub(super) fn btc() -> Amount {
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
pub(super) fn decided(result: PaymentResult) -> Result<PaymentOutcome, WalletError> {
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

/// A call that only reads what the wallet holds, and holds the wallet until the test ends it.
pub(super) struct LocalRead {
    end: Arc<Notify>,
    call: JoinHandle<Result<(), WalletError>>,
}

impl LocalRead {
    /// The call, once the wallet runs it.
    pub(super) async fn hold(wallet: &Arc<NativeWallet>) -> Self {
        let (begun, end) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let call = tokio::spawn({
            let (wallet, begun, end) = (wallet.clone(), begun.clone(), end.clone());
            async move {
                let reads = wallet.read_wallet(move |_| {
                    Box::pin(async move {
                        begun.notify_one();
                        end.notified().await;
                        Ok(())
                    })
                });
                reads.await
            }
        });
        soon(begun.notified()).await;
        Self { end, call }
    }

    pub(super) async fn end(self) -> TestResult {
        self.end.notify_one();
        Ok(soon(self.call).await??)
    }
}

/// Ends once a call waits for its turn in the wallet.
pub(super) async fn queued(wallet: &NativeWallet) {
    soon(async {
        while !wallet.call_waits() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

/// Ends once the wallet took the answer of every look-up of a payee that a payment left running.
async fn looked_up(wallet: &NativeWallet) {
    soon(async {
        while wallet.senders.look_ups_left.any() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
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

/// A host that goes on calling the stop, as for the sheet of the second payment, has both of them
/// answered while the Dispatch stays silent, with nothing paid. Each can be made again.
async fn repeated_stops_end_both(world: &World) -> TestResult {
    let p = Box::pin(Wallets::open(world, false)).await?;
    publish_list(&p, world).await?;
    soon(p.payer.flush()).await?;
    hold_reads(world)?;
    let first = unrequested(&p.payer, &p);
    held_back(world).await;
    let second = unrequested(&p.payer, &p);
    assert!(goes_on(&second).await);
    soon(async {
        while !(first.is_finished() && second.is_finished()) {
            p.payer.stop_waiting_for_dispatch();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    was_ended(first).await?;
    was_ended(second).await?;
    assert!(soon(p.payer.payments()).await?.is_empty());
    world.let_go();
    for paid in 1..=2 {
        was_paid(unrequested(&p.payer, &p)).await?;
        assert_eq!(p.account.count(), paid);
    }
    p.close().await
}

#[test]
fn test_payment_by_hand_repeated_stops_end_each_that_waits() {
    run(Backend::Scripted, repeated_stops_end_both);
    run(Backend::Service, repeated_stops_end_both);
}

/// Each payment waits for its turn behind a call that only reads what the wallet holds. No server
/// keeps it waiting, so no stop ends it: it pays once that call has ended, one time.
async fn goes_on_behind_a_local_read(world: &World) -> TestResult {
    let p = Box::pin(Wallets::open(world, false)).await?;
    for (before, what) in BY_HAND.into_iter().enumerate() {
        let request = Box::pin(what.target(&p, world)).await?;
        soon(p.payer.flush()).await?;
        let read = LocalRead::hold(&p.payer).await;
        let call = what.pay(&p, &request)?;
        queued(&p.payer).await;
        for _ in 0..3 {
            p.payer.stop_waiting_for_dispatch();
            assert!(goes_on(&call).await, "{what:?}");
        }
        assert_eq!(p.account.count(), before, "{what:?}");
        read.end().await?;
        was_paid(call)
            .await
            .map_err(|error| format!("{what:?}: {error}"))?;
        assert_eq!(p.account.count(), before + 1, "{what:?}");
        assert_eq!(soon(p.payer.payments()).await?.len(), before + 1);
    }
    p.close().await
}

#[test]
fn test_payment_by_hand_behind_a_local_read_is_paid_once() {
    run(Backend::Scripted, goes_on_behind_a_local_read);
    run(Backend::Service, goes_on_behind_a_local_read);
}

/// The Dispatch is silent too: the stop made during the local read is dropped, and the next one,
/// once the payment has its turn, ends it with nothing paid.
async fn ends_in_its_turn_after_a_local_read(world: &World) -> TestResult {
    let p = Box::pin(Wallets::open(world, false)).await?;
    publish_list(&p, world).await?;
    soon(p.payer.flush()).await?;
    hold_reads(world)?;
    let read = LocalRead::hold(&p.payer).await;
    let call = unrequested(&p.payer, &p);
    queued(&p.payer).await;
    p.payer.stop_waiting_for_dispatch();
    assert!(goes_on(&call).await);
    read.end().await?;
    held_back(world).await;
    assert!(goes_on(&call).await);
    p.payer.stop_waiting_for_dispatch();
    was_ended(call).await?;
    assert!(soon(p.payer.payments()).await?.is_empty());
    assert_eq!(p.account.count(), 0);
    world.let_go();
    was_paid(unrequested(&p.payer, &p)).await?;
    assert_eq!(p.account.count(), 1);
    p.close().await
}

#[test]
fn test_payment_by_hand_ends_in_its_turn_after_a_local_read() {
    run(Backend::Scripted, ends_in_its_turn_after_a_local_read);
    run(Backend::Service, ends_in_its_turn_after_a_local_read);
}

/// The payment waits for its turn behind a call that waits for the silent Dispatch: a `receive`,
/// or the first `backup` after a load. One stop ends the payment, whose turn hasn't come.
async fn ends_behind_a_call_that_asks(world: &World, backup: bool) -> TestResult {
    let mut p = Box::pin(Wallets::open(world, false)).await?;
    publish_list(&p, world).await?;
    soon(p.payer.flush()).await?;
    if backup {
        p.payer.shutdown().await?;
        p.payer = p.host.load(p.app_id.clone()).await?;
    }
    hold_reads(world)?;
    let asking = tokio::spawn({
        let wallet = p.payer.clone();
        async move {
            if backup {
                wallet.backup().await.map(drop)
            } else {
                wallet.receive().await.map(drop)
            }
        }
    });
    held_back(world).await;
    let call = unrequested(&p.payer, &p);
    queued(&p.payer).await;
    p.payer.stop_waiting_for_dispatch();
    was_ended(call).await?;
    assert!(!asking.is_finished());
    world.let_go();
    soon(asking).await??;
    assert!(soon(p.payer.payments()).await?.is_empty());
    assert_eq!(p.account.count(), 0);
    p.close().await
}

async fn ends_behind_a_receive(world: &World) -> TestResult {
    Box::pin(ends_behind_a_call_that_asks(world, false)).await
}

async fn ends_behind_a_backup(world: &World) -> TestResult {
    Box::pin(ends_behind_a_call_that_asks(world, true)).await
}

#[test]
fn test_payment_by_hand_ends_behind_a_receive_without_an_answer() {
    run(Backend::Scripted, ends_behind_a_receive);
    run(Backend::Service, ends_behind_a_receive);
}

#[test]
fn test_payment_by_hand_ends_behind_a_backup_without_an_answer() {
    run(Backend::Scripted, ends_behind_a_backup);
    run(Backend::Service, ends_behind_a_backup);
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

/// Pay while the method holds the payment, and leave the call under way.
async fn held_at_the_method(account: &Account, call: Call) -> Call {
    soon(account.entered.notified()).await;
    account.park.store(false, Ordering::SeqCst);
    call
}

/// The payment was made, and the call answered before its outcome was written. Returns its attempt.
async fn was_made(call: Call) -> TestResult<String> {
    match decided(soon(call).await??)? {
        PaymentOutcome::PaidOutcomeUnwritten { attempt_id } => Ok(attempt_id),
        other => Err(format!("{:?}", discriminant(&other)).into()),
    }
}

/// The Dispatch falls silent while the method pays. A stop before the method answers does
/// nothing. One after it has the call answer at once that the payment was made, and doesn't end
/// the calls behind it. Once the Dispatch answers again it is recorded, with one proof.
async fn made_while_the_dispatch_is_silent(world: &World) -> TestResult {
    let p = Box::pin(Wallets::open(world, false)).await?;
    let mut paid = 0;
    for what in BY_HAND {
        let request = Box::pin(what.target(&p, world)).await?;
        soon(p.payer.flush()).await?;
        // The payment before left a look-up of the payee running, and its answer takes a turn in
        // the wallet. If that came while the method pays, the wallet would go on without waiting
        // for the method, and the payment would be told as `PaidUnreported`.
        looked_up(&p.payer).await;
        p.account.park.store(true, Ordering::SeqCst);
        let call = held_at_the_method(&p.account, what.pay(&p, &request)?).await;
        p.payer.stop_waiting_for_dispatch();
        assert!(goes_on(&call).await, "{what:?}: the method still pays");
        world.hold_back("POST", "/ops");
        p.account.finish.notify_one();
        held_back(world).await;
        assert!(goes_on(&call).await, "{what:?}: that stop is over");
        // Both wait for the wallet: a payment to the same contact, a preview for another one.
        let behind = (what == ByHand::Unrequested).then(|| unrequested(&p.payer, &p));
        let other = world.identity("other-buyer")?.public();
        let preview = tokio::spawn({
            let wallet = p.payer.clone();
            async move {
                let options = PaymentOptions::default();
                let preview = wallet.contact_destination_preview(other.into(), btc(), options);
                preview.await.map(drop)
            }
        });
        assert!(goes_on(&preview).await);
        p.payer.stop_waiting_for_dispatch();
        let attempt = was_made(call)
            .await
            .map_err(|error| format!("{what:?}: {error}"))?;
        assert!(p.payer.transport.unanswered.borrow().is_some(), "{what:?}");
        paid += 1;
        if let Some(behind) = behind {
            assert!(goes_on(&behind).await);
            world.let_go();
            was_paid(behind).await?;
            paid += 1;
        }
        world.let_go();
        if let Err(error) = soon(preview).await? {
            let ended = error.is_wait_ended() || error.is_no_answer();
            assert!(!ended, "{what:?}: {error:?}");
        }
        recorded(&p.payer, &attempt).await?;
        assert_eq!(p.account.count(), paid, "{what:?}");
    }
    p.close().await
}

#[test]
fn test_payment_made_is_told_while_the_dispatch_is_silent() {
    run(Backend::Scripted, made_while_the_dispatch_is_silent);
    run(Backend::Service, made_while_the_dispatch_is_silent);
}

/// The method didn't make the payment, and the wait to write that is ended: told as a request
/// without an answer, not as a payment ended before it began. A resume writes it, and the request
/// can be paid then.
async fn not_made_while_the_dispatch_is_silent(world: &World) -> TestResult {
    let p = Box::pin(Wallets::open(world, false)).await?;
    let request = Box::pin(ByHand::Request.target(&p, world)).await?;
    soon(p.payer.flush()).await?;
    p.account.park.store(true, Ordering::SeqCst);
    p.account.fail_pay.store(true, Ordering::SeqCst);
    let call = held_at_the_method(&p.account, ByHand::Request.pay(&p, &request)?).await;
    world.hold_back("POST", "/ops");
    p.account.finish.notify_one();
    held_back(world).await;
    p.payer.stop_waiting_for_dispatch();
    refusal(
        decided(soon(call).await??),
        "outcome_unknown",
        "transport_no_answer",
    )?;
    // Until a resume wrote it, the request isn't payable again.
    world.let_go();
    let again = ByHand::Request.pay(&p, &request)?;
    refusal(
        decided(soon(again).await??),
        "retry_later",
        "payment_in_progress",
    )?;
    assert_eq!(p.account.calls.load(Ordering::SeqCst), 1);
    soon(p.payer.resume_payments()).await?;
    assert_eq!(p.account.count(), 0);
    p.account.fail_pay.store(false, Ordering::SeqCst);
    was_paid(ByHand::Request.pay(&p, &request)?).await?;
    assert_eq!(p.account.count(), 1);
    p.close().await
}

#[test]
fn test_payment_not_made_is_told_while_the_dispatch_is_silent() {
    run(Backend::Scripted, not_made_while_the_dispatch_is_silent);
    run(Backend::Service, not_made_while_the_dispatch_is_silent);
}

/// The wallet went on to a second payment while the method still had the first, and that second one
/// waits for the Dispatch. The method answers: the first waits for its record behind it. A stop has
/// the first answer, that it was made or, if it wasn't, that this is still open, and doesn't end the
/// second.
async fn answered_behind_a_call_that_waits(world: &World, made: bool) -> TestResult {
    let p = Box::pin(Wallets::open(world, false)).await?;
    publish_list(&p, world).await?;
    soon(p.payer.flush()).await?;
    p.account.park.store(true, Ordering::SeqCst);
    p.account.fail_pay.store(!made, Ordering::SeqCst);
    let first = held_at_the_method(&p.account, unrequested(&p.payer, &p)).await;
    hold_reads(world)?;
    let second = unrequested(&p.payer, &p);
    held_back(world).await;
    p.account.finish.notify_one();
    assert!(goes_on(&first).await);
    p.payer.stop_waiting_for_dispatch();
    let first = decided(soon(first).await??)?;
    assert!(goes_on(&second).await);
    p.account.fail_pay.store(false, Ordering::SeqCst);
    world.let_go();
    was_paid(second).await?;
    match first {
        PaymentOutcome::PaidUnreported { attempt_id } if made => {
            recorded(&p.payer, &attempt_id).await?;
        }
        PaymentOutcome::Pending { attempt_id } if !made => {
            soon(p.payer.resume_payments()).await?;
            let payments = soon(p.payer.payments()).await?;
            let first = payments.iter().find(|entry| entry.attempt_id == attempt_id);
            assert!(!first.ok_or("the payment is gone")?.paid_by_method);
        }
        other => return Err(format!("{:?}", discriminant(&other)).into()),
    }
    assert_eq!(p.account.count(), 1 + usize::from(made));
    p.close().await
}

async fn made_behind_a_call_that_waits(world: &World) -> TestResult {
    Box::pin(answered_behind_a_call_that_waits(world, true)).await
}

async fn not_made_behind_a_call_that_waits(world: &World) -> TestResult {
    Box::pin(answered_behind_a_call_that_waits(world, false)).await
}

#[test]
fn test_payment_made_is_told_behind_a_call_that_waits() {
    run(Backend::Scripted, made_behind_a_call_that_waits);
    run(Backend::Service, made_behind_a_call_that_waits);
}

#[test]
fn test_payment_not_made_stays_pending_behind_a_call_that_waits() {
    run(Backend::Scripted, not_made_behind_a_call_that_waits);
    run(Backend::Service, not_made_behind_a_call_that_waits);
}

/// The claim's read gets no answer, so the payment to a public endpoint is made offline, and the
/// Dispatch stays silent. A stop has the call answer at once that it was made. Once the Dispatch
/// answers again the payment is recorded and its proof sent, once.
async fn made_offline_while_the_dispatch_is_silent(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let enrolled = enrolled_wallet(world, root.path(), account.clone(), scopes, None);
    let (host, payer, ..) = Box::pin(enrolled).await?;
    let publishing = PaykitConfig::default().with_app(AppConfig {
        publishes_record: true,
        ..AppConfig::default()
    });
    let (shop, mut seller) = Box::pin(configured_shop_seller(world, &host, publishing)).await?;
    Box::pin(seller.receive(None)).await?;
    let buyer = world.identity("buyer")?.public();
    seller.app_mut().allow_connect(&buyer).await?;
    payer.allow_connect(shop.public().into()).await?;
    let offer = PaymentEndpointPayload::new("lnbc1public")?;
    Box::pin(seller.set_public_endpoint(PaymentEndpointIdentifier::new(ENDPOINT)?, offer)).await?;
    soon(receive(&payer)).await?;
    soon(payer.flush()).await?;

    world.lose_answer("GET", "/claims");
    account.park.store(true, Ordering::SeqCst);
    let call: Call = tokio::spawn({
        let (payer, payee) = (payer.clone(), shop.public().into());
        async move {
            let options = PaymentOptions {
                endpoint: Some(ENDPOINT.into()),
                public_endpoints_confirmed: true,
                ..PaymentOptions::default()
            };
            payer.pay_without_request(payee, btc(), options).await
        }
    });
    let call = held_at_the_method(&account, call).await;
    hold_reads(world)?;
    account.finish.notify_one();
    held_back(world).await;
    // The payment looked the payee up at their own Dispatch too. That answer takes a turn in the
    // wallet: did it come while the method paid, the wallet went on, and the payment waits for its
    // record there. So the host may have to end the wait again, and hears of the payment either way.
    let call = soon(async {
        while !call.is_finished() {
            payer.stop_waiting_for_dispatch();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        call.await
    });
    let attempt = match decided(call.await??)? {
        PaymentOutcome::PaidOutcomeUnwritten { attempt_id }
        | PaymentOutcome::PaidUnreported { attempt_id } => attempt_id,
        other => return Err(format!("{:?}", discriminant(&other)).into()),
    };
    world.let_go();
    soon(payer.resume_payments()).await?;
    recorded(&payer, &attempt).await?;
    assert_eq!(account.count(), 1);
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    payer.shutdown().await?;
    Ok(())
}

#[test]
fn test_payment_made_offline_is_told_while_the_dispatch_is_silent() {
    run(Backend::Scripted, made_offline_while_the_dispatch_is_silent);
    run(Backend::Service, made_offline_while_the_dispatch_is_silent);
}
