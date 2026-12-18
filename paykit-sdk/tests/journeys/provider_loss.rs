//! After a provider loss: a wallet of the payer's identity rewrites the block floor past the
//! loss's window, so a one-time request from before the loss is never paid automatically and
//! one created after the rewritten floor is; a wallet added after the loss keeps its own window,
//! from the first service time it verified (Paykit spec 7.3 and 8.1; Paykit wire 5.6, Rewriting
//! the floor).

use std::sync::Arc;

use paykit_sdk::{AppScopes, PayOptions, PayOutcome, Paykit, PaykitConfig, Refusal};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::store::MemoryStore;
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
use pubky_dispatch_harness::World;

use super::{checkout, finish_listing, invoice, on_both_backends, Checkout, TestResult};

/// Where the payer's signer recovers the account.
const RECOVERY_ORIGIN: &str = "https://payer-recovery.journey.test";

#[tokio::test]
async fn test_provider_loss_floor_rewritten_once_for_every_wallet() -> TestResult {
    on_both_backends(rewritten_after_loss).await
}

/// Follow the declared loss: the newer `identity.json`, the reads at the new service and the
/// payment reconciliation the loss owes. Returns the end of its residual window.
async fn follow(app: &mut Paykit) -> TestResult<u64> {
    Box::pin(app.app_mut().refresh_identity()).await?;
    for _ in 0..4 {
        Box::pin(app.receive(None)).await?;
    }
    Box::pin(finish_listing(app)).await?;
    let mut reconciled = Box::pin(app.reconcile()).await;
    for _ in 0..4 {
        if reconciled.is_ok() {
            break;
        }
        Box::pin(app.receive(None)).await?;
        reconciled = Box::pin(app.reconcile()).await;
    }
    reconciled?;
    Box::pin(app.end_reconcile(UserConfirmed::new())).await?;
    let info = Box::pin(app.app().recovery_info())
        .await?
        .ok_or("the wallet follows no provider loss")?;
    Ok(info.loss.uncertain_until_ms)
}

async fn rewritten_after_loss(world: &World) -> TestResult {
    let Checkout {
        mut payer,
        mut wallet,
        mut shop,
        rail,
    } = Box::pin(checkout(world, PaykitConfig::default())).await?;
    let mut phone = Box::pin(payer.join(
        world,
        "phone",
        AppScopes::new().pay().build()?,
        PaykitConfig::default(),
        Arc::new(MemoryStore::new()),
        &rail,
    ))
    .await?;

    // A request before the loss makes the seller a counterparty the loss's steps carry to
    // the new service.
    let before = Box::pin(shop.send_request(
        wallet.identity(),
        invoice("0.0001", "order-before-loss", "lnbc-order-before-loss")?,
    ))
    .await?
    .request
    .ok_or("the request was not sent")?;
    for app in [&mut wallet, &mut phone] {
        Box::pin(app.receive(None)).await?;
    }

    // The payer's service is lost, and its signer recovers the account at another.
    world.lose_dispatch("https://payer.journey.test");
    let identity = world.identity("payer")?;
    Box::pin(world.add_dispatch(RECOVERY_ORIGIN, &[&identity])).await?;
    let doc = Box::pin(payer.signer.declare_provider_loss(
        RECOVERY_ORIGIN,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;
    assert!(doc.body().recovery_from.is_some());
    world.advance_ms(1_000);
    let mut until = 0;
    for app in [&mut wallet, &mut phone] {
        until = until.max(Box::pin(follow(app)).await?);
    }
    // Whichever wallet read first rewrote the floor; neither pays the request from before
    // the loss automatically.
    for app in [&mut wallet, &mut phone] {
        Box::pin(app.receive(None)).await?;
        let refused = Box::pin(app.pay_request_automatically(&before, PayOptions::default()))
            .await
            .outcome;
        let held = match &refused {
            Ok(outcome) => matches!(outcome, PayOutcome::Pending { .. }),
            Err(error) => matches!(
                error.refusal(),
                Some(Refusal::MayBePaid { .. } | Refusal::HeldForUser(_))
            ),
        };
        assert!(held, "{refused:?}");
    }
    assert!(rail.all_pay_calls().is_empty());

    // Past the rewritten floor, a new request goes automatically: the floor is at most the
    // loss bound, the declaration plus 120 s and five tolerances (Paykit wire 5.6).
    world.advance_ms(until.saturating_sub(world.now_ms()) + 60_000 + 6 * CLOCK_TOLERANCE_MS);
    let after = Box::pin(shop.send_request(
        wallet.identity(),
        invoice("0.00025", "order-after-loss", "lnbc-order-after-loss")?,
    ))
    .await?
    .request
    .ok_or("the request was not sent")?;
    Box::pin(phone.receive(None)).await?;
    let paid = Box::pin(phone.pay_request_automatically(&after, PayOptions::default()))
        .await
        .outcome?;
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(rail.all_pay_calls().values().sum::<u64>(), 1);

    // A wallet that joins after the loss keeps its own window, from the first service time it
    // verified: the request from before the loss is in doubt, and one after that window goes
    // automatically.
    let mut laptop = Box::pin(payer.join_unlisted(
        world,
        "laptop",
        AppScopes::new().pay().build()?,
        PaykitConfig::default(),
        Arc::new(MemoryStore::new()),
        &rail,
    ))
    .await?;
    Box::pin(super::finish_listing(&mut laptop)).await?;
    for _ in 0..2 {
        Box::pin(laptop.receive(None)).await?;
    }
    assert!(laptop.app().own_identity().body().recovery_from.is_some());
    let doubt = Box::pin(laptop.pay_request(&before, PayOptions::default()))
        .await
        .outcome
        .err()
        .ok_or("a request from before the loss paid without a doubt")?;
    assert!(
        matches!(doubt.refusal(), Some(Refusal::MayBePaid { .. })),
        "{doubt}"
    );
    world.advance_ms(pubky_dispatch_client::app::RESIDUAL_WINDOW_MS + 6 * CLOCK_TOLERANCE_MS);
    let sent = Box::pin(shop.send_request(
        wallet.identity(),
        invoice(
            "0.0003",
            "order-for-the-laptop",
            "lnbc-order-for-the-laptop",
        )?,
    ))
    .await?;
    let request = sent.request.ok_or("the request was not sent")?;
    Box::pin(laptop.receive(None)).await?;
    let paid = Box::pin(laptop.pay_request_automatically(&request, PayOptions::default()))
        .await
        .outcome?;
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(rail.all_pay_calls().values().sum::<u64>(), 2);
    Ok(())
}
