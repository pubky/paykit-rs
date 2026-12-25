//! A payee's servers are asked while the wallet is free for other calls, by a preview, a
//! payment by hand and an automatic one (Paykit spec 4, 7.2, 14; Dispatch spec 4.3).

use super::*;
use crate::{AcceptOptions, BillingPeriod, PaymentResult, PeriodPriceChoice, RefusalKind};
use paykit_lib::{
    periods::{AnchoredRule, PeriodRef, Recurrence, Unit},
    PaymentEndpointIdentifier, PaymentEndpointPayload,
};
use pubky_dispatch_client::app::Publication;
use pubky_dispatch_signer::UserConfirmed;

/// The request of a payee's Dispatch for its copy of their `identity.json`.
fn copy_of(payee: &[u8; 32]) -> String {
    format!("/{}/identity", pubky_id(payee))
}

/// Wait until `count` requests are held back on their way.
async fn held_back(world: &World, count: usize) {
    soon(async {
        while world.held_back_now() < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    assert_eq!(world.held_back_now(), count);
}

/// `seller` offers a public endpoint.
async fn offers_publicly(seller: &mut Paykit) -> TestResult {
    let identifier = PaymentEndpointIdentifier::new("btc-lightning-bolt11")?;
    let payload = PaymentEndpointPayload::new("lnbc1public")?;
    let published = Box::pin(seller.set_public_endpoint(identifier, payload)).await?;
    assert!(matches!(published, Publication::Published));
    Ok(())
}

/// A preview of a payment to `payee`'s public endpoint, left under way.
fn preview(
    wallet: &Arc<NativeWallet>,
    payee: [u8; 32],
) -> JoinHandle<Result<Vec<crate::ShownDestination>, WalletError>> {
    let wallet = wallet.clone();
    tokio::spawn(async move {
        let options = PaymentOptions {
            public_endpoints_confirmed: true,
            ..PaymentOptions::default()
        };
        let amount = Amount {
            asset: "btc".into(),
            value: "0.001".into(),
        };
        let shown = wallet.contact_destination_preview(payee.into(), amount, options);
        Box::pin(shown).await
    })
}

fn paying(
    wallet: &Arc<NativeWallet>,
    request: RequestId,
) -> JoinHandle<Result<PaymentResult, WalletError>> {
    let wallet = wallet.clone();
    tokio::spawn(
        async move { Box::pin(wallet.pay_request(request, PaymentOptions::default())).await },
    )
}

fn is_paid(result: &PaymentResult) -> bool {
    matches!(
        result.decision,
        PaymentDecision::Outcome {
            outcome: PaymentOutcome::Paid { .. }
        }
    )
}

/// What refused a payment.
fn refusal(result: PaymentResult) -> WalletError {
    match result.decision {
        PaymentDecision::Error { error } => error,
        PaymentDecision::Outcome { .. } => panic!("nothing refused the payment"),
    }
}

/// The subscription of the wallet to `seller`'s request, and its first Billing Period.
async fn subscribed(
    world: &World,
    seller: &mut Paykit,
    wallet: &NativeWallet,
) -> TestResult<(RequestId, BillingPeriod)> {
    let start = world.now_ms();
    let schedule = Recurrence::new(AnchoredRule::new(start, 1, Unit::Hour)?, start, None)?;
    let first = schedule.first()?;
    let draft = paykit_sdk::RequestDraft::try_from(draft("subscription"))?
        .with_proposal_expires_at_ms(first.ends_at)
        .with_recurrence(schedule);
    let request = Box::pin(received_request(seller, wallet, draft)).await?;
    let accepted = wallet.accept_subscription(request.clone(), Some(AcceptOptions::default()));
    soon(Box::pin(accepted)).await?;
    Ok((request, PeriodRef::from(first).into()))
}

/// The three servers of a payee that can be silent.
#[derive(Clone, Copy, PartialEq)]
enum Silent {
    Homeserver,
    Records,
    Dispatch,
}

/// While a preview and a payment by hand wait for one payee's `silent` server, the wallet
/// answers its other calls and pays another payee. Once the server answers, both end.
async fn payee_holds_up_no_call(world: &World, silent: Silent) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account.clone())).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let (mut other, _) = Box::pin(shop_of(world, &host, &wallet, "other-shop")).await?;
    Box::pin(offers_publicly(&mut seller)).await?;
    let request = Box::pin(requested(&mut seller, &wallet, "silent")).await?;
    let free = Box::pin(requested(&mut other, &wallet, "free")).await?;
    let payee = seller.identity();

    if silent == Silent::Dispatch {
        world.advance_ms(DOC_CACHE_MS);
        world.hold_back("GET", &copy_of(&payee));
    } else {
        homes.silence(world, payee);
    }
    let shown = preview(&wallet, payee);
    let mut paid = None;
    match silent {
        Silent::Homeserver => {
            homes.asked(1).await;
            paid = Some(paying(&wallet, request));
        }
        Silent::Records => {
            homes.asked(1).await;
            homes.gate.add_permits(1);
            homes.asked(2).await;
        }
        Silent::Dispatch => held_back(world, 1).await,
    }
    assert!(soon(wallet.payments()).await?.is_empty());
    pay(wallet.clone(), free).await;
    assert_eq!(account.count(), 1);
    assert_eq!(soon(wallet.payments()).await?.len(), 1);
    if silent != Silent::Dispatch {
        assert!(!shown.is_finished());
        // The payment and the preview wait for the same read.
        homes
            .asked(if silent == Silent::Records { 2 } else { 1 })
            .await;
    }
    if let Some(paid) = &paid {
        assert!(!paid.is_finished());
    }

    homes.gate.close();
    world.let_go();
    assert_eq!(soon(shown).await??.len(), 1);
    if let Some(paid) = paid {
        assert!(is_paid(&soon(paid).await??));
        assert_eq!(account.count(), 2);
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_of_a_payee_with_a_silent_homeserver_hold_up_no_call() {
    let journey = async |world: &World| payee_holds_up_no_call(world, Silent::Homeserver).await;
    run(Backend::Scripted, journey);
    run(Backend::Service, journey);
}

#[test]
fn test_lookups_of_a_payee_with_silent_app_records_hold_up_no_call() {
    let journey = async |world: &World| payee_holds_up_no_call(world, Silent::Records).await;
    run(Backend::Scripted, journey);
    run(Backend::Service, journey);
}

#[test]
fn test_lookups_of_a_payee_with_a_silent_dispatch_hold_up_no_call() {
    let journey = async |world: &World| payee_holds_up_no_call(world, Silent::Dispatch).await;
    run(Backend::Scripted, journey);
    run(Backend::Service, journey);
}

/// A payment to a request's endpoint doesn't wait for the payee's Dispatch, and one to a public
/// endpoint waits for it only so long. An answer that comes later is taken with no call of the
/// host: the payment after it meets the newer `identity.json`.
async fn late_answer_stops_the_next_payment(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, _, host, _) = Box::pin(opened(world, root.path(), account.clone())).await?;
    let (mut seller, mut signer) = Box::pin(shop_of(world, &host, &wallet, "shop")).await?;
    Box::pin(offers_publicly(&mut seller)).await?;
    let first = Box::pin(requested(&mut seller, &wallet, "first")).await?;
    let second = Box::pin(requested(&mut seller, &wallet, "second")).await?;
    let payee = seller.identity();
    world.advance_ms(DOC_CACHE_MS);
    world.hold_back_next("GET", &copy_of(&payee));

    pay(wallet.clone(), first).await;
    held_back(world, 1).await;
    // Unconfirmed after the grace of Paykit spec 7.2, on the host's timer and by its clock.
    world.advance_ms(2_000);
    let unconfirmed = match soon(preview(&wallet, payee)).await? {
        Err(WalletError::NeedsUser { failure }) => failure.refusal().ok_or("missing refusal")?,
        Err(error) => return Err(error.into()),
        Ok(shown) => return Err(format!("shown under an unconfirmed copy: {shown:?}").into()),
    };
    assert!(matches!(
        unconfirmed.kind(),
        RefusalKind::IdentityUnconfirmed
    ));
    held_back(world, 1).await;

    // The shop is removed meanwhile, which the late answer shows.
    let removed = signer.revoke(seller.app_id(), None, UserConfirmed::shown_and_confirmed());
    let version = Box::pin(removed).await?.version();
    world.let_go();
    let held = || {
        wallet.with_wallet(move |app| {
            Box::pin(async move {
                // It says what the wallet holds, and makes no request.
                let held = app.app_mut().begin_identity_lookup(&payee, false).await?;
                Ok(held.identity.map(|identity| identity.doc.version()))
            })
        })
    };
    let taken = async {
        while held().await? != Some(version) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        TestResult::Ok(())
    };
    soon(taken).await?;
    let refused = refusal(soon(paying(&wallet, second)).await??);
    assert!(
        matches!(refused, WalletError::NotSent { .. }),
        "{refused:?}"
    );
    assert_eq!(account.count(), 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_late_answer_of_a_payees_dispatch_stops_the_next_payment() {
    run(Backend::Scripted, late_answer_stops_the_next_payment);
    run(Backend::Service, late_answer_stops_the_next_payment);
}

/// One payee's silence delays only the automatic payment to them.
async fn automatic_payments_wait_apart(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account.clone())).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let (mut other, _) = Box::pin(shop_of(world, &host, &wallet, "other-shop")).await?;
    let silent = Box::pin(subscribed(world, &mut seller, &wallet)).await?;
    let free = Box::pin(subscribed(world, &mut other, &wallet)).await?;
    // An automatic payment waits until the feed is read to its end (Paykit spec 8.1).
    while soon(wallet.receive()).await?.more {}
    homes.silence(world, seller.identity());
    let automatic = |(request, period): (RequestId, BillingPeriod)| {
        let wallet = wallet.clone();
        tokio::spawn(async move {
            let price = PeriodPriceChoice::RequestedAmount;
            Box::pin(wallet.pay_period_automatically(request, period, price)).await
        })
    };
    let waiting = automatic(silent);
    homes.asked(1).await;
    assert!(is_paid(&soon(automatic(free)).await??));
    assert!(!waiting.is_finished());
    homes.gate.close();
    assert!(is_paid(&soon(waiting).await??));
    assert_eq!(account.count(), 2);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_of_a_payee_delay_no_automatic_payment_to_another() {
    run(Backend::Scripted, automatic_payments_wait_apart);
    run(Backend::Service, automatic_payments_wait_apart);
}

/// Two calls that pay one obligation wait for the same look-up. The second to go on meets what
/// the first wrote: there is one attempt and one handoff.
async fn one_obligation_is_paid_once(world: &World, period: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account.clone())).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let (first, second);
    if period {
        let (request, period) = Box::pin(subscribed(world, &mut seller, &wallet)).await?;
        homes.silence(world, seller.identity());
        let (by_hand, id, of) = (wallet.clone(), request.clone(), period.clone());
        first = tokio::spawn(async move {
            Box::pin(by_hand.pay_period(id, of, PaymentOptions::default())).await
        });
        homes.asked(1).await;
        let automatic = wallet.clone();
        second = tokio::spawn(async move {
            let price = PeriodPriceChoice::RequestedAmount;
            Box::pin(automatic.pay_period_automatically(request, period, price)).await
        });
    } else {
        let request = Box::pin(requested(&mut seller, &wallet, "twice")).await?;
        homes.silence(world, seller.identity());
        first = paying(&wallet, request.clone());
        homes.asked(1).await;
        second = paying(&wallet, request);
    }
    // Both calls had their first turn before this one.
    assert!(soon(wallet.payments()).await?.is_empty());
    assert!(!first.is_finished() && !second.is_finished());
    homes.gate.close();
    let (first, second) = (soon(first).await??, soon(second).await??);
    assert!(is_paid(&first) != is_paid(&second));
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    assert_eq!(account.count(), 1);
    assert_eq!(soon(wallet.payments()).await?.len(), 1);
    received(&mut seller, "paykit.payment_proof", 1).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_two_payments_of_one_request_make_one_attempt() {
    let journey = async |world: &World| one_obligation_is_paid_once(world, false).await;
    run(Backend::Scripted, journey);
    run(Backend::Service, journey);
}

#[test]
fn test_lookups_two_payments_of_one_period_make_one_attempt() {
    let journey = async |world: &World| one_obligation_is_paid_once(world, true).await;
    run(Backend::Scripted, journey);
    run(Backend::Service, journey);
}

/// A payment the host drops, or that the wallet closes under, while it waits for the payee has
/// written nothing. The request is paid later as if it had never been tried.
async fn dropped_payment_leaves_nothing(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account.clone())).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let request = Box::pin(requested(&mut seller, &wallet, "dropped")).await?;
    homes.silence(world, seller.identity());
    let tries = tries_to(world, seller.identity());
    let dropped = paying(&wallet, request.clone());
    homes.asked(1).await;
    dropped.abort();
    assert!(dropped.await.is_err_and(|stopped| stopped.is_cancelled()));
    assert!(soon(wallet.payments()).await?.is_empty());

    let closed = paying(&wallet, request.clone());
    assert!(soon(wallet.payments()).await?.is_empty());
    let app_id = wallet.app_id().await?;
    soon(wallet.shutdown()).await?;
    assert!(matches!(soon(closed).await?, Err(WalletError::Closed)));
    homes.left().await;

    let wallet = host.load(app_id).await?;
    assert!(soon(wallet.payments()).await?.is_empty());
    assert_eq!(account.calls.load(Ordering::SeqCst), 0);
    assert_eq!(tries.load(Ordering::SeqCst), 0);
    homes.gate.close();
    pay(wallet.clone(), request).await;
    assert_eq!(account.count(), 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_dropped_payment_leaves_nothing_written() {
    run(Backend::Scripted, dropped_payment_leaves_nothing);
    run(Backend::Service, dropped_payment_leaves_nothing);
}

/// The payee cancels, and the wallet reads that while their Homeserver is silent: it says that a
/// message of theirs waits, and of nobody else's. The user pays meanwhile. The payment waits for
/// the payee as it does anyway, judges the cancellation and is refused.
async fn waiting_cancellation_refuses_a_payment(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let opening = opened(world, root.path(), account.clone());
    let (wallet, homes, host, other) = Box::pin(opening).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let payee = seller.identity();
    let request = Box::pin(requested(&mut seller, &wallet, "cancelled")).await?;
    assert!(!wallet.has_unjudged_message_from(payee.into()).await?);
    homes.silence(world, payee);
    let sale = seller.payee_activity().await?[0].record;
    Box::pin(seller.cancel_sent_request(&sale, None)).await?;
    assert!(soon(wallet.receive()).await?.senders_awaited > 0);
    assert!(wallet.has_unjudged_message_from(payee.into()).await?);
    assert!(!wallet.has_unjudged_message_from(other.into()).await?);
    assert!(matches!(
        wallet.has_unjudged_message_from(vec![1; 31]).await,
        Err(WalletError::InvalidInput { field }) if field == "counterparty identity"
    ));

    let paying = paying(&wallet, request);
    assert!(soon(wallet.payments()).await?.is_empty());
    homes.gate.close();
    let refused = match soon(paying).await??.decision {
        PaymentDecision::Error { error } => error,
        PaymentDecision::Outcome { .. } => return Err("a cancelled request was paid".into()),
    };
    let refusal = match refused {
        WalletError::Permanent { failure } => failure.refusal().ok_or("missing refusal")?,
        error => return Err(error.into()),
    };
    assert!(matches!(refusal.kind(), RefusalKind::Cancelled));
    assert!(!wallet.has_unjudged_message_from(payee.into()).await?);
    assert!(soon(wallet.payments()).await?.is_empty());
    assert_eq!(account.calls.load(Ordering::SeqCst), 0);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_waiting_cancellation_refuses_a_payment_by_hand() {
    run(Backend::Scripted, waiting_cancellation_refuses_a_payment);
    run(Backend::Service, waiting_cancellation_refuses_a_payment);
}
