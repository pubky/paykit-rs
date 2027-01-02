//! A payment whose method takes long holds up no other call of the wallet. Its own call still
//! answers what the method says within the wallet's limit (Paykit spec 7.2).

use super::{
    late_answer::{draft, proofs, requested_by_shop},
    lookups::soon,
    method::{Account, HELD_PAY_LIMIT},
    periods::Wallets,
    reconcile::{receive, shop},
    refusal::categorized,
    storage::DeviceStore,
    wallet::{enrolled_payer, recorded_paid, run},
};
use crate::{
    Amount, ConfirmedResolution, LeaveOutcome, NativeWallet, PaymentDecision, PaymentEntry,
    PaymentOptions, PaymentOutcome, PaymentResult, PaymentStage, WalletError, WalletHost,
};
use paykit_lib::{bodies::ListEndpoint, PaymentEndpointIdentifier, PaymentEndpointPayload};
use paykit_sdk::{PayOutcome, Paykit, Rail, RailError, WasPaid};
use pubky_dispatch_harness::{Backend, World};
use std::{
    collections::BTreeMap,
    error::Error,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::task::JoinHandle;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Far longer than a test waits for a call ([`soon`]).
const NEVER: Duration = Duration::from_secs(600);
const MINUTE_MS: u64 = 60_000;

/// A wallet, the shop it pays, and the payment under way at the account.
struct Paying {
    wallet: Arc<NativeWallet>,
    host: Arc<WalletHost>,
    app_id: Vec<u8>,
    shop: Paykit,
    request: crate::RequestId,
    call: JoinHandle<Result<PaymentResult, WalletError>>,
}

/// Pay `request`, and leave the call under way once the account has it.
async fn pay(
    wallet: &Arc<NativeWallet>,
    account: &Account,
    request: crate::RequestId,
) -> JoinHandle<Result<PaymentResult, WalletError>> {
    let wallet = wallet.clone();
    let call =
        tokio::spawn(async move { wallet.pay_request(request, PaymentOptions::default()).await });
    soon(account.entered.notified()).await;
    call
}

/// A wallet that pays a request at `account`, which holds the payment.
async fn paying(world: &World, root: &Path, account: &Arc<Account>) -> TestResult<Paying> {
    let (host, wallet, app_id, _) = Box::pin(enrolled_payer(world, root, account.clone())).await?;
    let (shop, request) = Box::pin(requested_by_shop(world, &wallet, draft()?)).await?;
    let request = crate::RequestId::from(request);
    let call = pay(&wallet, account, request.clone()).await;
    Ok(Paying {
        wallet,
        host,
        app_id,
        shop,
        request,
        call,
    })
}

/// The wallet shows its one payment, which the method is making.
async fn shown_paying(wallet: &NativeWallet) -> TestResult<PaymentEntry> {
    let mut payments = soon(wallet.payments()).await?;
    let entry = payments.pop().ok_or("no payment")?;
    assert!(payments.is_empty());
    assert!(matches!(entry.stage, PaymentStage::Paying));
    Ok(entry)
}

/// The outcome the payment's own call answered.
async fn told(call: JoinHandle<Result<PaymentResult, WalletError>>) -> TestResult<PaymentOutcome> {
    match soon(call).await??.decision {
        PaymentDecision::Outcome { outcome } => Ok(outcome),
        PaymentDecision::Error { error } => Err(error.into()),
    }
}

fn is_paid(outcome: &PaymentOutcome, attempt: &str) -> bool {
    matches!(
        outcome,
        PaymentOutcome::Paid { attempt_id, proof_message_id: Some(_) } if attempt_id == attempt
    )
}

/// Wait until the wallet recorded that the payment `attempt` was made, with one proof.
pub(super) async fn recorded(wallet: &NativeWallet, attempt: &str) -> TestResult {
    let recorded = async {
        loop {
            let payments = wallet.payments().await?;
            if payments
                .iter()
                .any(|entry| entry.attempt_id == attempt && recorded_paid(entry))
            {
                return TestResult::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    soon(recorded).await?;
    soon(wallet.resume_payments()).await?;
    assert_eq!(proofs(wallet, attempt).await?.len(), 1);
    Ok(())
}

/// The calls that meet `attempt`, the running payment of `request`: a resume, a reconcile and
/// another payment of the request.
async fn meet(wallet: &NativeWallet, request: &crate::RequestId, attempt: &str) -> TestResult {
    let resumed = soon(wallet.resume_payments()).await?;
    assert!(matches!(
        resumed.as_slice(),
        [PaymentOutcome::Pending { attempt_id }] if attempt_id == attempt
    ));
    assert!(soon(wallet.reconcile()).await?.doubtful.is_empty());
    let options = PaymentOptions::default();
    let again = soon(wallet.pay_request(request.clone(), options)).await?;
    let PaymentDecision::Error { error } = again.decision else {
        return Err("the request was paid again".into());
    };
    let (_, failure) = categorized(error).ok_or("expected a refusal")?;
    assert_eq!(failure.code(), "payment_in_progress");
    Ok(())
}

/// While the method pays, the wallet shows the payment, receives another request, rejects it,
/// and runs the calls that meet the payment itself. None of them pays again, and the payment's
/// call answers that it was paid.
async fn other_calls_go_on(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()).held_for(NEVER));
    let mut paying = Box::pin(paying(world, root.path(), &account)).await?;
    let wallet = &paying.wallet;
    let attempt = shown_paying(wallet).await?.attempt_id;

    let buyer = world.identity("buyer")?.public();
    let other = Box::pin(paying.shop.send_request(buyer, draft()?)).await?;
    let other = other.request.ok_or("missing request")?;
    soon(receive(wallet, 0)).await?;
    soon(wallet.reject_request(other.into(), None)).await?;

    meet(wallet, &paying.request, &attempt).await?;
    assert!(!paying.call.is_finished());

    account.finish.notify_one();
    assert!(is_paid(&told(paying.call).await?, &attempt));
    recorded(wallet, &attempt).await?;
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    assert_eq!(account.lookups.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn test_slow_pay_holds_up_no_other_call_and_answers_paid() {
    run(Backend::Scripted, other_calls_go_on);
    run(Backend::Service, other_calls_go_on);
}

/// As [`other_calls_go_on`], for a payment without a request that a read of the feed meets first.
async fn other_calls_go_on_without_a_request(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()).held_for(NEVER));
    let (_host, wallet, ..) = Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    receive(&wallet, 0).await?;
    let mut seller = Box::pin(shop(world, &wallet)).await?;
    let buyer = world.identity("buyer")?.public();
    let payee = world.identity("shop")?.public();
    let list = BTreeMap::from([(
        PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
        ListEndpoint {
            payload: PaymentEndpointPayload::new("lnbc1list")?,
            single_use: false,
        },
    )]);
    Box::pin(seller.publish_list_to(buyer, list)).await?;
    receive(&wallet, 0).await?;
    let call = tokio::spawn({
        let wallet = wallet.clone();
        let amount = Amount {
            asset: "btc".into(),
            value: "1".into(),
        };
        async move {
            let options = PaymentOptions::default();
            wallet
                .pay_without_request(payee.into(), amount, options)
                .await
        }
    });
    soon(account.entered.notified()).await;
    soon(receive(&wallet, 0)).await?;
    let attempt = shown_paying(&wallet).await?.attempt_id;
    account.finish.notify_one();
    assert!(is_paid(&told(call).await?, &attempt));
    recorded(&wallet, &attempt).await
}

#[test]
fn test_slow_pay_without_a_request_holds_up_no_other_call() {
    run(Backend::Scripted, other_calls_go_on_without_a_request);
}

/// The wallet went on, and the method hasn't saved the payment yet when its history is read:
/// neither what a resume finds there nor the payer's whole history says that the payment was
/// never made. It stays open, isn't handed off again, and is paid once the method answers
/// (Paykit spec 7.2, 8.3).
async fn history_lacks_the_running_payment(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Account::open(root.path(), world.clock().clone()).held_for(NEVER);
    account.park.store(false, Ordering::SeqCst);
    account.freeze.store(true, Ordering::SeqCst);
    let account = Arc::new(account);
    let (_host, wallet, ..) = Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let (_shop, request) = Box::pin(requested_by_shop(world, &wallet, draft()?)).await?;
    let request = crate::RequestId::from(request);
    let call = tokio::spawn({
        let (wallet, request) = (wallet.clone(), request.clone());
        async move { wallet.pay_request(request, PaymentOptions::default()).await }
    });
    soon(async {
        while account.calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    let attempt = shown_paying(&wallet).await?.attempt_id;

    // The call outlives its in-flight window, so the history is read beside it.
    account.flights.set_in_flight(&attempt, false);
    let resumed = soon(wallet.resume_payments()).await?;
    assert!(matches!(
        resumed.as_slice(),
        [PaymentOutcome::Pending { attempt_id }] if *attempt_id == attempt
    ));
    assert!(account.lookups.load(Ordering::SeqCst) > 0);
    let payer = world.identity("buyer")?.public();
    assert!(matches!(
        soon(wallet.rail().allowance_history(payer)).await,
        Err(RailError::Unavailable(_))
    ));
    let options = PaymentOptions::default();
    let again = soon(wallet.pay_request(request, options)).await?;
    let PaymentDecision::Error { error } = again.decision else {
        return Err("the request was paid again".into());
    };
    let (_, failure) = categorized(error).ok_or("expected a refusal")?;
    assert_eq!(failure.code(), "payment_in_progress");
    shown_paying(&wallet).await?;
    assert_eq!(account.count(), 0);
    assert!(!call.is_finished());

    account.finish.notify_one();
    assert!(is_paid(&told(call).await?, &attempt));
    recorded(&wallet, &attempt).await?;
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    assert_eq!(account.count(), 1);
    Ok(())
}

#[test]
fn test_slow_pay_missing_in_the_history_stays_open_and_is_paid_once() {
    run(Backend::Scripted, history_lacks_the_running_payment);
    run(Backend::Service, history_lacks_the_running_payment);
}

/// How the method answers a payment it doesn't make.
#[derive(Clone, Copy, PartialEq)]
enum NotPaid {
    Failed,
    /// Refused, and the history then says so (nothing), something else, or can't be read.
    Refused {
        lookup: Lookup,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum Lookup {
    Nothing,
    Pending,
    Throws,
}

/// The method fails or refuses the payment after the wallet went on. Meanwhile the wallet
/// resumed its payments, reconciled and was asked to pay the request again, and all of them
/// met the payment still running. Its call answers that it failed, and the request can be paid
/// again. A refusal is the method's own word that it never had the payment, so its history
/// isn't asked.
async fn not_paid_while_other_calls_met_it(world: &World, how: NotPaid) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()).held_for(NEVER));
    let fails = match how {
        NotPaid::Failed => &account.fail_pay,
        NotPaid::Refused { .. } => &account.refuse_pay,
    };
    fails.store(true, Ordering::SeqCst);
    let paying = Box::pin(paying(world, root.path(), &account)).await?;
    let wallet = &paying.wallet;
    let attempt = shown_paying(wallet).await?.attempt_id;
    meet(wallet, &paying.request, &attempt).await?;
    assert_eq!(account.lookups.load(Ordering::SeqCst), 0);

    if let NotPaid::Refused { lookup } = how {
        let set = |flag: &AtomicBool, to| flag.store(lookup == to, Ordering::SeqCst);
        set(&account.lookup_silent, Lookup::Nothing);
        set(&account.lookup_pending, Lookup::Pending);
        set(&account.lookup_throws, Lookup::Throws);
    }
    account.finish.notify_one();
    let outcome = told(paying.call).await?;
    assert!(matches!(outcome, PaymentOutcome::Failed { attempt_id, .. } if attempt_id == attempt));
    if how != NotPaid::Failed {
        soon(wallet.resume_payments()).await?;
        assert_eq!(account.lookups.load(Ordering::SeqCst), 0);
    }

    for flag in [
        fails,
        &account.lookup_silent,
        &account.lookup_pending,
        &account.lookup_throws,
    ] {
        flag.store(false, Ordering::SeqCst);
    }
    let again = pay(wallet, &account, paying.request).await;
    account.finish.notify_one();
    let PaymentOutcome::Paid { attempt_id, .. } = told(again).await? else {
        return Err("the request was not paid again".into());
    };
    assert_ne!(attempt_id, attempt);
    assert_eq!(account.calls.load(Ordering::SeqCst), 2);
    assert_eq!(account.count(), 1);
    Ok(())
}

#[test]
fn test_slow_pay_that_fails_answers_failed() {
    run(Backend::Scripted, async |world: &World| {
        not_paid_while_other_calls_met_it(world, NotPaid::Failed).await
    });
}

#[test]
fn test_slow_pay_that_is_refused_answers_failed_whatever_the_lookup_says() {
    for lookup in [Lookup::Nothing, Lookup::Pending, Lookup::Throws] {
        run(Backend::Scripted, async move |world: &World| {
            not_paid_while_other_calls_met_it(world, NotPaid::Refused { lookup }).await
        });
    }
}

/// The method still pays at the wallet's limit: the call answers that the payment is pending,
/// also when the wallet went on before, and the answer is recorded when it comes.
async fn pending_at_the_limit(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Account::open(root.path(), world.clock().clone()).held_for(HELD_PAY_LIMIT);
    let account = Arc::new(account);
    let paying = Box::pin(paying(world, root.path(), &account)).await?;
    let attempt = shown_paying(&paying.wallet).await?.attempt_id;
    assert!(matches!(
        told(paying.call).await?,
        PaymentOutcome::Pending { attempt_id } if attempt_id == attempt
    ));
    account.finish.notify_one();
    recorded(&paying.wallet, &attempt).await?;
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn test_slow_pay_past_the_limit_answers_pending() {
    run(Backend::Scripted, pending_at_the_limit);
}

/// The store refuses the wallet's writes as the method answers. The call says that the payment
/// was made, not yet recorded, and the wallet records it by itself. That holds too where the user
/// has `marked` the payment failed, which is then the outcome on record.
async fn paid_while_the_store_fails(world: &World, marked: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()).held_for(NEVER));
    let paying = Box::pin(paying(world, root.path(), &account)).await?;
    let entry = shown_paying(&paying.wallet).await?;
    let attempt = entry.attempt_id;
    if marked {
        let wallet = &paying.wallet;
        soon(wallet.resolve_confirmed_attempt(entry.attempt, ConfirmedResolution::Failed)).await?;
    }
    DeviceStore::hold_installation(root.path(), true);
    account.finish.notify_one();
    let outcome = told(paying.call).await?;
    DeviceStore::hold_installation(root.path(), false);
    assert!(matches!(
        outcome,
        PaymentOutcome::PaidUnreported { attempt_id } if attempt_id == attempt
    ));
    recorded(&paying.wallet, &attempt).await?;
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn test_slow_pay_not_recorded_yet_answers_paid_unreported() {
    run(Backend::Scripted, async |world: &World| {
        paid_while_the_store_fails(world, false).await
    });
}

#[test]
fn test_slow_pay_marked_failed_and_not_recorded_yet_answers_paid_unreported() {
    run(Backend::Scripted, async |world: &World| {
        paid_while_the_store_fails(world, true).await
    });
}

/// The user marks the payment failed while the method pays, which then pays: the call answers
/// that it was paid.
async fn paid_once_marked_failed(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()).held_for(NEVER));
    let paying = Box::pin(paying(world, root.path(), &account)).await?;
    let entry = shown_paying(&paying.wallet).await?;
    let marked = paying
        .wallet
        .resolve_confirmed_attempt(entry.attempt, ConfirmedResolution::Failed);
    soon(marked).await?;
    account.finish.notify_one();
    let outcome = told(paying.call).await?;
    assert_eq!(PayOutcome::try_from(outcome)?.was_paid(), WasPaid::Yes);
    recorded(&paying.wallet, &entry.attempt_id).await?;
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn test_slow_pay_marked_failed_meanwhile_answers_paid() {
    run(Backend::Scripted, paid_once_marked_failed);
}

/// The wallet is shut down and opened again while the method pays. The payment's call goes on
/// waiting and says that it was paid, and the new wallet records it, without a second payment.
async fn reopened_while_the_method_pays(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()).held_for(NEVER));
    let paying = Box::pin(paying(world, root.path(), &account)).await?;
    soon(paying.wallet.shutdown()).await?;
    let reopened = soon(paying.host.load(paying.app_id)).await?;
    let attempt = shown_paying(&reopened).await?.attempt_id;
    soon(reopened.resume_payments()).await?;
    assert!(!paying.call.is_finished());

    account.finish.notify_one();
    assert!(matches!(
        told(paying.call).await?,
        PaymentOutcome::PaidUnreported { attempt_id } if attempt_id == attempt
    ));
    recorded(&reopened, &attempt).await?;
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn test_slow_pay_across_a_shutdown_answers_paid_and_is_recorded_once_reopened() {
    run(Backend::Scripted, reopened_while_the_method_pays);
    run(Backend::Service, reopened_while_the_method_pays);
}

/// The host drops the payment's call and its last handle of the wallet while the method pays:
/// the wallet releases its store, and the next one records the payment.
async fn dropped_while_the_method_pays(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()).held_for(NEVER));
    let paying = Box::pin(paying(world, root.path(), &account)).await?;
    paying.call.abort();
    assert!(soon(paying.call).await.is_err());
    drop(paying.wallet);
    let opened = async {
        loop {
            match paying.host.load(paying.app_id.clone()).await {
                Ok(wallet) => return wallet,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    };
    let reopened = soon(opened).await;
    let attempt = shown_paying(&reopened).await?.attempt_id;
    account.finish.notify_one();
    recorded(&reopened, &attempt).await?;
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn test_slow_pay_dropped_with_its_wallet_is_recorded_once_reopened() {
    run(Backend::Scripted, dropped_while_the_method_pays);
}

/// The user signs out while the method pays: the app leaves at once, and the payment's call
/// ends with it, saying neither that it was paid nor that it wasn't.
async fn left_while_the_method_pays(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()).held_for(NEVER));
    let paying = Box::pin(paying(world, root.path(), &account)).await?;
    let left = soon(paying.wallet.leave_dispatch(5_000)).await?;
    assert_eq!(left, LeaveOutcome::Left);
    assert!(matches!(
        told(paying.call).await?,
        PaymentOutcome::Pending { .. }
    ));
    account.finish.notify_one();
    Ok(())
}

#[test]
fn test_slow_pay_holds_up_no_sign_out() {
    run(Backend::Scripted, left_while_the_method_pays);
}

/// A resume makes the handoff of a payment again that the method's history forgot, and the
/// method takes long: the resume goes on without it once another call waits, and the answer is
/// recorded when it comes. Nobody waits for this payment by itself.
///
/// Refused instead (`refused`), the repeat says nothing of the first handoff, which charged the
/// account: the payment stays open until the history shows it (Paykit spec 7.2).
async fn a_resume_goes_on(world: &World, refused: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Account::open(root.path(), world.clock().clone())
        .held_for(NEVER)
        .with_history_kept_for(MINUTE_MS);
    let account = Arc::new(account);
    // The first answer is lost, and the history doesn't show the payment.
    account.lookup_silent.store(true, Ordering::SeqCst);
    account.throw_after_charge.store(true, Ordering::SeqCst);
    let paying = Box::pin(paying(world, root.path(), &account)).await?;
    world.advance_ms(2 * MINUTE_MS);
    account.finish.notify_one();
    assert!(matches!(
        told(paying.call).await?,
        PaymentOutcome::Pending { .. }
    ));
    account.throw_after_charge.store(false, Ordering::SeqCst);
    account.refuse_pay.store(refused, Ordering::SeqCst);

    let wallet = paying.wallet;
    let resuming = tokio::spawn({
        let wallet = wallet.clone();
        async move { wallet.resume_payments().await }
    });
    soon(account.entered.notified()).await;
    let attempt = shown_paying(&wallet).await?.attempt_id;
    assert!(matches!(
        soon(resuming).await??.as_slice(),
        [PaymentOutcome::Pending { attempt_id }] if *attempt_id == attempt
    ));
    if refused {
        // The host's next resume, after the refusal, is behind the wallet's own.
        account.park.store(false, Ordering::SeqCst);
        account.finish.notify_one();
        while account.flights.in_flight(&attempt) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        soon(wallet.resume_payments()).await?;
        shown_paying(&wallet).await?;
        account.lookup_silent.store(false, Ordering::SeqCst);
        soon(wallet.resume_payments()).await?;
        return recorded(&wallet, &attempt).await;
    }
    account.finish.notify_one();
    recorded(&wallet, &attempt).await?;
    assert_eq!(account.calls.load(Ordering::SeqCst), 2);
    assert_eq!(account.count(), 1);
    Ok(())
}

#[test]
fn test_slow_pay_in_a_resume_holds_up_no_other_call() {
    run(Backend::Scripted, async |world: &World| {
        a_resume_goes_on(world, false).await
    });
}

#[test]
fn test_slow_pay_repeated_and_refused_leaves_the_payment_open() {
    run(Backend::Scripted, async |world: &World| {
        a_resume_goes_on(world, true).await
    });
}

/// As [`other_calls_go_on`], for a billing period paid under an Allowance.
async fn other_calls_go_on_in_a_period(world: &World) -> TestResult {
    let wallets = Box::pin(Wallets::open(world, true)).await?;
    let id = wallets.send_request("btc", true).await?;
    let (period, allowance) = (wallets.first()?, wallets.allowance().await?);
    let accepted = wallets
        .payer
        .accept_subscription_under_allowance(id.clone(), allowance.into());
    accepted.await?;
    let account = &wallets.account;
    account.park.store(true, Ordering::SeqCst);
    let call = tokio::spawn({
        let wallet = wallets.payer.clone();
        async move { wallet.pay_period_under_allowance(id, period, None).await }
    });
    soon(account.entered.notified()).await;
    let attempt = shown_paying(&wallets.payer).await?.attempt_id;
    account.finish.notify_one();
    assert!(is_paid(&told(call).await?, &attempt));
    recorded(&wallets.payer, &attempt).await?;
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn test_slow_pay_of_a_period_under_an_allowance_holds_up_no_other_call() {
    run(Backend::Scripted, other_calls_go_on_in_a_period);
}
