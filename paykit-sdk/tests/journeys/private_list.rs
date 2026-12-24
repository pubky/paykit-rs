//! Paying a contact without a request, at the endpoint of the Private Payment List it shared,
//! and that list updated and withdrawn (Paykit spec 8.4).

use std::collections::BTreeMap;
use std::sync::Arc;

use paykit_lib::bodies::{ListEndpoint, PrivatePaymentList, PRIVATE_LIST_MAX_AGE_MS};
use paykit_lib::identifiers::PaymentEndpointIdentifier;
use paykit_lib::kinds::OPAQUE_MEMBERS;
use paykit_lib::{Kind, ListVersion};
use paykit_sdk::rail::FakeRail;
use paykit_sdk::{AppScopes, PayOutcome, Paykit, PaykitConfig, Refusal, UnrequestedPayment};
use pubky_dispatch_client::store::MemoryStore;
use pubky_dispatch_core::message::Message;
use pubky_dispatch_harness::World;

use super::{
    btc, checkout, connect, endpoint, finish_listing, journey_rail, on_both_backends,
    paid_and_receipted, payload, Checkout, Expected, Owner, TestResult,
};

#[tokio::test]
async fn test_private_list_paid_without_a_request_credited_and_receipted() -> TestResult {
    on_both_backends(paid_without_a_request).await
}

#[tokio::test]
async fn test_private_list_updated_then_withdrawn() -> TestResult {
    on_both_backends(updated_then_withdrawn).await
}

#[tokio::test]
async fn test_private_list_renewed_after_a_provider_loss() -> TestResult {
    on_both_backends(renewed_after_a_loss).await
}

fn offer(text: &str) -> TestResult<BTreeMap<PaymentEndpointIdentifier, ListEndpoint>> {
    let offered = ListEndpoint {
        payload: payload(text)?,
        single_use: false,
    };
    Ok([(endpoint("btc-lightning-bolt12")?, offered)]
        .into_iter()
        .collect())
}

fn expected(rail: &FakeRail, value: &str) -> TestResult<Expected> {
    Ok(Expected::new(
        rail,
        None,
        btc(value)?,
        endpoint("btc-lightning-bolt12")?,
    ))
}

/// The seller sets `text` as its list's endpoints and chooses the payer as a contact to
/// publish the list to; the payer's wallet receives it.
async fn shared(wallet: &mut Paykit, shop: &mut Paykit, text: &str) -> TestResult {
    Box::pin(shop.publish_list_to(wallet.identity(), offer(text)?)).await?;
    Box::pin(wallet.receive(None)).await?;
    Ok(())
}

/// The seller changes the payer's list's endpoints to `text`: the changed list is owed to
/// that contact. The payer's wallet receives it.
async fn updated(wallet: &mut Paykit, shop: &mut Paykit, text: &str) -> TestResult {
    Box::pin(shop.publish_list_to(wallet.identity(), offer(text)?)).await?;
    Box::pin(wallet.receive(None)).await?;
    Ok(())
}

/// The wallet pays the seller `value` without a request, from the list it holds; the method
/// is handed the payload `published`, and the payment is credited and receipted.
async fn pay_from_list(
    wallet: &mut Paykit,
    shop: &mut Paykit,
    rail: &FakeRail,
    value: &str,
    published: &str,
) -> TestResult<String> {
    let payment = UnrequestedPayment::new(shop.identity(), btc(value)?);
    let expected = expected(rail, value)?;
    let outcome = Box::pin(wallet.pay_without_request(payment))
        .await
        .outcome?;
    let selections = rail.selections();
    let (candidates, _) = selections
        .last()
        .ok_or("the method was handed no endpoint")?;
    assert_eq!(candidates.len(), 1, "{candidates:?}");
    assert_eq!(candidates[0].payload.as_str(), published);
    Box::pin(paid_and_receipted(wallet, shop, rail, outcome, &expected)).await
}

/// A payment without a request to the seller is refused with `refusal`, and nothing is paid.
async fn refused(
    wallet: &mut Paykit,
    rail: &FakeRail,
    seller: [u8; 32],
    refusal: impl Fn(&Refusal) -> bool,
) -> TestResult {
    let before = rail.all_executions().len();
    let payments = Box::pin(wallet.payments()).await?.len();
    let payment = UnrequestedPayment::new(seller, btc("0.001")?);
    let outcome = Box::pin(wallet.pay_without_request(payment)).await.outcome;
    let error = outcome
        .err()
        .ok_or("a payment with no list to pay was made")?;
    assert!(error.refusal().is_some_and(&refusal), "{error:?}");
    assert_eq!(rail.all_executions().len(), before);
    assert_eq!(Box::pin(wallet.payments()).await?.len(), payments);
    Ok(())
}

async fn paid_without_a_request(world: &World) -> TestResult {
    let Checkout {
        mut wallet,
        mut shop,
        rail,
        ..
    } = Box::pin(checkout(world, PaykitConfig::default())).await?;
    Box::pin(shared(&mut wallet, &mut shop, "lno1shop")).await?;
    // A reusable endpoint: the payer pays it twice, and each payment is its own. The proof,
    // signed once the money has moved, carries the first amount without its zeros: spelled as
    // given, its message would be larger than the payee takes (Paykit wire 4.1).
    let spelled = format!("{}.001", "0".repeat(20_000));
    let first = Box::pin(pay_from_list(
        &mut wallet,
        &mut shop,
        &rail,
        &spelled,
        "lno1shop",
    ))
    .await?;
    let second = Box::pin(pay_from_list(
        &mut wallet,
        &mut shop,
        &rail,
        "0.002",
        "lno1shop",
    ))
    .await?;
    assert_ne!(first, second);
    assert_eq!(Box::pin(wallet.payments()).await?.len(), 2);
    assert_eq!(Box::pin(shop.payee_activity()).await?.len(), 2);
    assert_eq!(rail.all_executions().len(), 2);
    Ok(())
}

async fn updated_then_withdrawn(world: &World) -> TestResult {
    let Checkout {
        mut wallet,
        mut shop,
        rail,
        ..
    } = Box::pin(checkout(world, PaykitConfig::default())).await?;
    let seller = shop.identity();

    // Before any list, the payment waits for one.
    Box::pin(refused(&mut wallet, &rail, seller, |refusal| {
        matches!(refusal, Refusal::WaitingForList { .. })
    }))
    .await?;

    // The seller shares a list, then updates it; each time the payer pays the current one.
    Box::pin(shared(&mut wallet, &mut shop, "lno1first")).await?;
    Box::pin(pay_from_list(
        &mut wallet,
        &mut shop,
        &rail,
        "0.001",
        "lno1first",
    ))
    .await?;
    Box::pin(updated(&mut wallet, &mut shop, "lno1second")).await?;
    Box::pin(pay_from_list(
        &mut wallet,
        &mut shop,
        &rail,
        "0.001",
        "lno1second",
    ))
    .await?;

    // The seller withdraws the list; the payer has nothing left to pay at.
    Box::pin(shop.withdraw_list_from(wallet.identity())).await?;
    Box::pin(wallet.receive(None)).await?;
    Box::pin(refused(&mut wallet, &rail, seller, |refusal| {
        matches!(refusal, Refusal::NoDestination(_))
    }))
    .await?;
    assert_eq!(Box::pin(shop.payee_activity()).await?.len(), 2);
    Ok(())
}

/// Where the seller's signer recovers its account.
const RECOVERY_ORIGIN: &str = "https://seller-recovery.journey.test";

/// More than half of a list's lifetime, after which it is renewed (Paykit wire 4.13).
const PAST_HALF_LIFETIME_MS: u64 = PRIVATE_LIST_MAX_AGE_MS / 2 + 60_000;

/// The seller's service is lost after its shop shared a list, and its signer recovers the
/// account at another service, in a new generation. Past half of the list's lifetime the shop
/// renews it there, on the counter its recovery upload brought back, and the payer pays from
/// the renewed list once the first has expired (Paykit spec 8.4.1; Paykit wire 4.13, Renewal).
async fn renewed_after_a_loss(world: &World) -> TestResult {
    let rail = journey_rail(world);
    let mut payer = Box::pin(Owner::enroll(world, "payer")).await?;
    let mut seller = Box::pin(Owner::enroll(world, "seller")).await?;
    let mut wallet = Box::pin(payer.join(
        world,
        "wallet",
        AppScopes::new().pay().manage_contacts().build()?,
        PaykitConfig::default(),
        Arc::new(MemoryStore::new()),
        &rail,
    ))
    .await?;
    let mut shop = Box::pin(seller.join(
        world,
        "shop",
        AppScopes::new().request().manage_contacts().build()?,
        PaykitConfig::default(),
        Arc::new(MemoryStore::new()),
        &rail,
    ))
    .await?;
    Box::pin(connect(&mut wallet, &mut shop)).await?;
    Box::pin(shared(&mut wallet, &mut shop, "lno1offer")).await?;

    world.lose_dispatch("https://seller.journey.test");
    let identity = world.identity("seller")?;
    Box::pin(world.add_dispatch(RECOVERY_ORIGIN, &[&identity])).await?;
    Box::pin(seller.signer.declare_provider_loss(
        RECOVERY_ORIGIN,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;
    world.advance_ms(1_000);
    Box::pin(shop.app_mut().refresh_identity()).await?;
    for _ in 0..4 {
        Box::pin(shop.receive(None)).await?;
    }
    Box::pin(finish_listing(&mut shop)).await?;
    world.advance_ms(PAST_HALF_LIFETIME_MS);
    for _ in 0..2 {
        Box::pin(shop.receive(None)).await?;
        while Box::pin(shop.flush()).await? {}
    }
    let mut versions = Vec::new();
    for sent in Box::pin(shop.app().sent_to(&wallet.identity(), 0, u64::MAX)).await? {
        if sent.kind == Kind::PrivatePaymentList.as_str() {
            let signed = Message::parse(sent.plaintext.json(), OPAQUE_MEMBERS)?;
            versions.push(PrivatePaymentList::from_body(&signed.body)?.version);
        }
    }
    versions.sort_unstable();
    let generation = shop.app().own_identity().generation();
    assert!(generation > 1);
    assert_eq!(
        versions,
        [ListVersion::new(1, 1)?, ListVersion::new(generation, 1)?]
    );
    Box::pin(wallet.receive(None)).await?;
    // The first list has expired by now.
    world.advance_ms(PAST_HALF_LIFETIME_MS);
    Box::pin(wallet.receive(None)).await?;
    let payment = UnrequestedPayment::new(shop.identity(), btc("0.001")?);
    let paid = Box::pin(wallet.pay_without_request(payment))
        .await
        .outcome?;
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    Ok(())
}
