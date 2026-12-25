//! Showing the destination of a Billing Period's payment before the user approves it, and
//! paying only what was shown (Paykit spec 8.1, "Showing the destination"; 8.2; 8.4, "The
//! payload reviewed").

use std::sync::Arc;

use paykit_lib::bodies::{Conversion, PeriodDetails, RequestDestination};
use paykit_lib::derive::natural_key;
use paykit_lib::periods::PeriodRef;
use paykit_lib::{PaymentAmount, PaymentEndpointPayload};
use paykit_sdk::rail::{Behaviour, EndpointSelection, PaymentEndpointCandidate};
use paykit_sdk::{
    AcceptOptions, EndpointSource, PaidFor, PayOptions, PayOutcome, Paykit, PaykitConfig, Rail,
    RateSource, Refusal, RequestDraft, RequestRef, RequestStatus, ShownDestination,
};
use pubky_dispatch_client::app::{AppError, LeaveMode, Refusal as ClientRefusal, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::START_MS;

use crate::common::{btc, endpoint, list_version, store, FinishRestore, World, HOUR_MS};
use crate::destinations::handed_for;
use crate::divergent::{confirm, shown_paused};
use crate::final_check::{change_shop_on_the_dispatch_only, held_dispatch, shop_removed};
use crate::period_payments::{
    by_policy, by_user, details, february, january, monthly, period_key, period_record,
    priced_period_on, request_record, requested, subscribed_to, write_payer_record,
};
use crate::request_destination::{
    changed, confirming, contacts_wallet_unlisted, held_changed, kept, kept_by_preview,
    lightning_list, list_reads, list_until, list_with, naming, paid_payload, payloads, public,
    publish_endpoints, two_apps, unpaid, LIGHTNING, ONCHAIN,
};

const INVOICE: &str = "btc-lightning-bolt11";
const ACCOUNT: &str = "usd-ach-account";
const DAY_MS: u64 = 24 * HOUR_MS;

/// [`details`] for February offering `endpoints`, an identifier and a payload each, for an
/// hour.
fn february_details(endpoints: &[(&str, &str)]) -> PeriodDetails {
    let mut offered = details(february(), "unused", february().starts_at + HOUR_MS);
    offered.payment_endpoints = Some(
        endpoints
            .iter()
            .map(|(id, payload)| (endpoint(id), PaymentEndpointPayload::new(payload).unwrap()))
            .collect(),
    );
    offered
}

/// Alice's wallet, subscribed to a request of bob's shop whose later periods need their own
/// destination, at the start of February. Returns the shop's record of it too.
async fn february_due(w: &World, shop: &mut Paykit) -> (Paykit, RequestRef, [u8; 32]) {
    let mut wallet = w.wallet("wallet").await;
    let draft = monthly().with_per_period_endpoints();
    let (request, sale) = subscribed_to(w, shop, &mut wallet, draft).await;
    w.clock.set_ms(february().starts_at);
    wallet.receive(None).await.unwrap();
    (wallet, request, sale)
}

/// `app` sends the details `offered` of the subscription at `sale`, received by `wallet`.
async fn send_details(
    w: &World,
    app: &mut Paykit,
    sale: &[u8; 32],
    offered: PeriodDetails,
    wallet: &mut Paykit,
) {
    w.clock.advance_ms(1_000);
    app.receive(None).await.unwrap();
    app.send_period_details(sale, offered).await.unwrap();
    wallet.receive(None).await.unwrap();
}

/// A monthly request that any current list of bob's pays.
fn monthly_by_list() -> RequestDraft {
    let mut draft = monthly();
    draft.destination = RequestDestination::Any;
    draft
}

async fn preview(
    wallet: &mut Paykit,
    request: &RequestRef,
    period: PeriodRef,
    options: PayOptions,
) -> paykit_sdk::Result<Vec<ShownDestination>> {
    Box::pin(wallet.period_destination_preview(request, &period, options)).await
}

/// `wallet` pays `period` with `options`, to `payload`.
async fn pays(
    w: &World,
    wallet: &mut Paykit,
    request: &RequestRef,
    period: PeriodRef,
    options: PayOptions,
    payload: &str,
) {
    let outcome = by_user(wallet, request, period, options).await.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(w, wallet).await, payload);
}

#[tokio::test]
async fn test_period_destination_preview_of_signed_details_paid() {
    // February's signed details offer two endpoints: the preview lists both in the method's
    // order and writes nothing, and the payment naming the second pays exactly that.
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ONCHAIN)]);
    let mut shop = w.shop().await;
    let (mut wallet, request, sale) = february_due(&w, &mut shop).await;
    let offered = february_details(&[(ONCHAIN, "bc1qfeb"), (LIGHTNING, "lno1feb")]);
    send_details(&w, &mut shop, &sale, offered, &mut wallet).await;

    let applied = w.alice.dispatch().applied().len();
    let before = kept(&wallet).await;
    let asked = w.router.log().len();
    let shown = preview(&mut wallet, &request, february(), PayOptions::default())
        .await
        .unwrap();
    // Only the payee's identity.json is asked for.
    let log = w.router.log();
    assert!(log[asked..].iter().all(|line| line.ends_with("/identity")));
    assert_eq!(payloads(&shown), ["lno1feb", "bc1qfeb"]);
    for shown in &shown {
        assert_eq!(shown.app_id, shop.app_id());
        assert_eq!(shown.amount, btc("1"));
        assert_eq!(shown.confirmations, []);
    }
    kept_by_preview(&changed(&before, &kept(&wallet).await), false);
    unpaid(&w, &wallet, applied).await;
    let record = period_record(&w, &wallet, &request, february())
        .await
        .unwrap();
    assert!(!record.manual_only);

    pays(
        &w,
        &mut wallet,
        &request,
        february(),
        naming(&shown[1]),
        "bc1qfeb",
    )
    .await;
    let again = preview(&mut wallet, &request, february(), PayOptions::default())
        .await
        .unwrap_err();
    assert_eq!(again.refusal(), Some(&Refusal::AlreadyPaid));
}

#[tokio::test]
async fn test_period_destination_preview_of_private_lists_paid() {
    // A period paid by the payee's list: the preview lists its endpoints. A newer list with
    // another payload refuses the payment naming the one shown, which writes nothing, and the
    // one then shown is paid.
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ONCHAIN)]);
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly_by_list()).await;
    let wallets = [wallet.app_id()];
    let endpoints = [(LIGHTNING, "lno1old"), (ONCHAIN, "bc1qold")];
    list_with(&w, &mut shop, &wallets, list_version(1, 1), &endpoints).await;
    wallet.receive(None).await.unwrap();
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lno1old", "bc1qold"]);

    lightning_list(&w, &mut shop, &wallets, list_version(1, 2), "lno1new").await;
    wallet.receive(None).await.unwrap();
    let applied = w.alice.dispatch().applied().len();
    // The identifier kept offers another payload; the other one is no longer offered.
    for shown in &shown {
        let refused = by_user(&mut wallet, &request, january(), naming(shown))
            .await
            .unwrap_err();
        assert!(held_changed(&refused), "{refused:?}");
    }
    unpaid(&w, &wallet, applied).await;

    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lno1new"]);
    let mut more = naming(&shown[0]);
    more.expected_amount = Some(btc("2"));
    let refused = by_user(&mut wallet, &request, january(), more)
        .await
        .unwrap_err();
    assert!(held_changed(&refused), "{refused:?}");
    unpaid(&w, &wallet, applied).await;
    let options = naming(&shown[0]);
    pays(&w, &mut wallet, &request, january(), options, "lno1new").await;
}

#[tokio::test]
async fn test_period_destination_method_told_where_the_endpoint_comes_from() {
    // January is paid at the request's own endpoint, February at the one its details bring.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let draft = monthly().with_per_period_endpoints();
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, draft).await;
    by_user(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(
        handed_for(&w),
        [(EndpointSource::Request, PaidFor::BillingPeriod)]
    );
    w.clock.set_ms(february().starts_at);
    wallet.receive(None).await.unwrap();
    let offered = february_details(&[(INVOICE, "lnbc1feb")]);
    send_details(&w, &mut shop, &sale, offered, &mut wallet).await;
    by_user(&mut wallet, &request, february(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(
        handed_for(&w),
        [(EndpointSource::PeriodDetails, PaidFor::BillingPeriod)]
    );
}

#[tokio::test]
async fn test_period_destination_shown_replaced_by_later_details_refused() {
    // The shop sends February's details again with another payload under the same identifier:
    // the payment naming the one shown is refused before any write.
    let w = World::new();
    let mut shop = w.shop().await;
    let (mut wallet, request, sale) = february_due(&w, &mut shop).await;
    let offered = february_details(&[(INVOICE, "lnbc1first")]);
    send_details(&w, &mut shop, &sale, offered, &mut wallet).await;
    let first = preview(&mut wallet, &request, february(), PayOptions::default())
        .await
        .unwrap()
        .remove(0);
    let offered = february_details(&[(INVOICE, "lnbc1second")]);
    send_details(&w, &mut shop, &sale, offered, &mut wallet).await;
    let applied = w.alice.dispatch().applied().len();
    // In either mode: the endpoints are the details' own, never public ones.
    for mode in [PayOptions::default().mode, public().mode] {
        let options = naming(&first).with_mode(mode);
        let refused = by_user(&mut wallet, &request, february(), options)
            .await
            .unwrap_err();
        assert!(held_changed(&refused), "{refused:?}");
    }
    unpaid(&w, &wallet, applied).await;
    let shown = preview(&mut wallet, &request, february(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lnbc1second"]);
    let options = naming(&shown[0]);
    pays(
        &w,
        &mut wallet,
        &request,
        february(),
        options,
        "lnbc1second",
    )
    .await;
}

#[tokio::test]
async fn test_period_destination_shown_paid_while_its_details_are_valid() {
    // Later details of bob's other app replace none of the shop's: the payment naming the
    // shop's is still made to it, though a preview now shows the later one's (Paykit spec 8.2).
    let w = World::new();
    let (mut shop, mut seller) = two_apps(&w).await;
    let (mut wallet, request, sale) = february_due(&w, &mut shop).await;
    let offered = february_details(&[(INVOICE, "lnbc1shop")]);
    send_details(&w, &mut shop, &sale, offered, &mut wallet).await;
    let first = preview(&mut wallet, &request, february(), PayOptions::default())
        .await
        .unwrap()
        .remove(0);
    let offered = february_details(&[(INVOICE, "lnbc1seller")]);
    send_details(&w, &mut seller, &sale, offered, &mut wallet).await;
    let shown = preview(&mut wallet, &request, february(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lnbc1seller"]);
    assert_eq!(shown[0].app_id, seller.app_id());
    let options = naming(&first);
    pays(&w, &mut wallet, &request, february(), options, "lnbc1shop").await;
}

#[tokio::test]
async fn test_period_destination_of_earlier_details_shown_and_paid() {
    // The method pays nothing the latest details offer: the preview shows the earlier ones'
    // endpoint under the same identifier, and the payment naming it is made to it. While the
    // method pays neither, that payment is refused as changed (Paykit spec 8.4).
    let w = World::new();
    let mut shop = w.shop().await;
    let (mut wallet, request, sale) = february_due(&w, &mut shop).await;
    for invoice in ["lnbc1first", "lnbc1unpayable"] {
        let offered = february_details(&[(INVOICE, invoice)]);
        send_details(&w, &mut shop, &sale, offered, &mut wallet).await;
    }
    let pays_the_first = |candidates: &[PaymentEndpointCandidate], _: Option<&PaymentAmount>| {
        Ok(EndpointSelection::new(
            candidates
                .iter()
                .filter(|candidate| candidate.payload.as_str() != "lnbc1unpayable")
                .map(|candidate| candidate.id)
                .collect(),
        ))
    };
    w.rail.set_selection(pays_the_first);
    let shown = preview(&mut wallet, &request, february(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lnbc1first"]);
    let options = naming(&shown[0]);
    w.rail
        .set_selection(|_, _| Ok(EndpointSelection::new(Vec::new())));
    let refused = by_user(&mut wallet, &request, february(), options.clone()).await;
    let refused = refused.unwrap_err();
    assert!(held_changed(&refused), "{refused:?}");
    w.rail.set_selection(pays_the_first);
    pays(&w, &mut wallet, &request, february(), options, "lnbc1first").await;
}

/// `shop` prices February again `times` times, each destination valid for an hour and
/// expired by the time the next goes; the last still stands. Returns the last payload.
async fn priced_again(
    w: &World,
    shop: &mut Paykit,
    sale: &[u8; 32],
    times: usize,
    wallet: Option<&mut Paykit>,
) -> String {
    let mut last = String::new();
    for i in 0..times {
        w.clock.advance_ms(HOUR_MS + 1_000);
        shop.receive(None).await.unwrap();
        last = format!("lnbc1again{i}");
        let mut offered = february_details(&[(INVOICE, &last)]);
        offered.expires_at = w.clock.now_ms() + HOUR_MS;
        shop.send_period_details(sale, offered).await.unwrap();
    }
    if let Some(wallet) = wallet {
        wallet.receive(None).await.unwrap();
    }
    last
}

/// `shop` credits February, and `wallet` receives its receipt.
async fn february_credited(shop: &mut Paykit, wallet: &mut Paykit, request: &RequestRef) {
    shop.receive(None).await.unwrap();
    let period = shop.payee_activity().await.unwrap()[0].periods[0].record;
    let receipt = shop.confirm_payment(&period).await.unwrap();
    assert!(receipt.is_some());
    wallet.receive(None).await.unwrap();
    let view = wallet.request(request).await.unwrap();
    assert!(view.periods[0].receipt.is_some(), "{view:?}");
}

#[tokio::test]
async fn test_period_destination_after_many_expired_ones_paid_and_credited() {
    // Nothing limits how often the payee gives a period a new destination after the earlier
    // ones expired unpaid (Paykit spec 8.2).
    let w = World::new();
    let mut shop = w.shop().await;
    let (mut wallet, request, sale) = february_due(&w, &mut shop).await;
    let last = priced_again(&w, &mut shop, &sale, 12, Some(&mut wallet)).await;
    let view = wallet.request(&request).await.unwrap();
    assert_eq!(view.periods[0].details.len(), 12);
    let options = PayOptions::default();
    pays(&w, &mut wallet, &request, february(), options, &last).await;
    february_credited(&mut shop, &mut wallet, &request).await;
}

#[tokio::test]
async fn test_period_destination_paid_in_time_credited_after_many_later_ones() {
    // The payment is made while the first details stand. Its proof reaches the shop only
    // after they expired and twelve others followed: the shop still holds the ones it names,
    // and credits it (Paykit spec 8.2).
    let w = World::new();
    let mut shop = w.shop().await;
    let (mut wallet, request, sale) = february_due(&w, &mut shop).await;
    let offered = february_details(&[(INVOICE, "lnbc1first")]);
    send_details(&w, &mut shop, &sale, offered, &mut wallet).await;
    w.rail.next(Behaviour::LoseAnswer);
    let doubtful = by_user(&mut wallet, &request, february(), PayOptions::default()).await;
    assert!(
        !matches!(
            doubtful,
            Ok(PayOutcome::Paid { .. } | PayOutcome::Failed { .. })
        ),
        "{doubtful:?}"
    );
    priced_again(&w, &mut shop, &sale, 12, None).await;
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    february_credited(&mut shop, &mut wallet, &request).await;
}

#[tokio::test]
async fn test_period_destination_none_offered_refused_as_the_payment_is() {
    // No current details carry a destination for February: the preview is refused as the
    // payment is, and so is one naming the destination of details expired since.
    let w = World::new();
    let mut shop = w.shop().await;
    let (mut wallet, request, sale) = february_due(&w, &mut shop).await;
    let none = |error: paykit_sdk::PaykitError| {
        assert!(
            matches!(error.refusal(), Some(Refusal::NoDestination(_))),
            "{error:?}"
        );
    };
    none(
        preview(&mut wallet, &request, february(), PayOptions::default())
            .await
            .unwrap_err(),
    );
    let offered = february_details(&[(INVOICE, "lnbc1first")]);
    send_details(&w, &mut shop, &sale, offered, &mut wallet).await;
    let shown = preview(&mut wallet, &request, february(), PayOptions::default())
        .await
        .unwrap()
        .remove(0);
    w.clock.advance_ms(HOUR_MS);
    wallet.receive(None).await.unwrap();
    let applied = w.alice.dispatch().applied().len();
    none(
        by_user(&mut wallet, &request, february(), naming(&shown))
            .await
            .unwrap_err(),
    );
    unpaid(&w, &wallet, applied).await;
}

#[tokio::test]
async fn test_period_destination_preview_names_the_rate_of_each() {
    // Under per-period terms the preview carries the exact quote and the details it comes
    // from. Paid with it, the period moves the amount shown at that rate, though later details
    // offer another.
    let (w, mut shop, mut wallet, request, msg_id) =
        Box::pin(priced_period_on(true, store(), None)).await;
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap()
        .remove(0);
    assert_eq!(shown.payload.as_str(), "lnbc1invoice");
    assert_eq!(shown.amount, btc("0.00012346"));
    let [Refusal::PricedByRate { payment }] = shown.confirmations.as_slice() else {
        panic!("{shown:?}");
    };
    assert_eq!(payment.source, RateSource::PeriodDetails { msg_id });
    assert_eq!(payment.billing_period, Some(january()));
    let applied = w.alice.dispatch().applied().len();
    let asked = by_user(&mut wallet, &request, january(), naming(&shown))
        .await
        .unwrap_err();
    assert_eq!(asked.refusal(), Some(&shown.confirmations[0]));
    unpaid(&w, &wallet, applied).await;

    let sale = shop.payee_activity().await.unwrap()[0].record;
    let mut later = details(january(), "unused", START_MS + 120_000);
    later.payment_endpoints = None;
    later.rates = Some(vec![rate("0.00002")]);
    send_details(&w, &mut shop, &sale, later, &mut wallet).await;
    let options = confirming(&shown);
    pays(
        &w,
        &mut wallet,
        &request,
        january(),
        options,
        "lnbc1invoice",
    )
    .await;
    let paid = wallet.payments().await.unwrap()[0].attempt_id;
    assert_eq!(w.rail.paid_amount(&paid), Some(shown.amount));
}

fn rate(btc_per_unit: &str) -> paykit_lib::Rate {
    paykit_lib::Rate::new(
        paykit_lib::Asset::new("btc").unwrap(),
        paykit_lib::Decimal::new(btc_per_unit).unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn test_period_destination_priced_by_a_removed_app_not_shown() {
    // The list is one app's and the rate another's, which turns out removed while the method
    // selects: its rate no longer counts, so the preview is refused as the payment would be
    // (Paykit spec 7.2, 8.2).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let (mut shop, mut seller) = two_apps(&w).await;
    seller.app_mut().invite(&w.alice_id()).await.unwrap();
    let mut draft = monthly_by_list();
    draft.amount = paykit_lib::PaymentAmount {
        asset: paykit_lib::Asset::new("usd").unwrap(),
        value: paykit_lib::Decimal::new("10").unwrap(),
    };
    let draft = draft.with_conversion(Conversion::PerPeriod);
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, draft).await;
    // The copy of bob's identity.json the wallet read is too old to use.
    let later = START_MS + 11 * 60_000;
    let ends = later + HOUR_MS;
    list_until(&w, "seller-wallet", app_id, LIGHTNING, "lno1seller", ends);
    let mut offered = details(january(), "unused", ends);
    offered.payment_endpoints = None;
    offered.rates = Some(vec![rate("0.0000123456")]);
    shop.send_period_details(&sale, offered).await.unwrap();
    wallet.receive(None).await.unwrap();
    drop(wallet);
    w.clock.set_ms(later);
    change_shop_on_the_dispatch_only(&w, shop_removed(&w));
    let slow = held_dispatch(&w);
    let answer = Arc::clone(&slow);
    w.rail.set_selection(move |candidates, _| {
        answer.release();
        Ok(EndpointSelection::new(
            candidates.iter().map(|candidate| candidate.id).collect(),
        ))
    });
    let mut wallet = w.load_with_transport(&w.alice, base, app_id, slow).await;
    let applied = w.alice.dispatch().applied().len();
    let refused = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Destination(_))),
        "{refused:?}"
    );
    assert!(!w.rail.selections().is_empty());
    unpaid(&w, &wallet, applied).await;
}

#[tokio::test]
async fn test_period_destination_of_a_blocked_payee_names_the_period() {
    // The preview goes by the deny list as kept, and its confirmation is of this period.
    let w = World::new();
    let (mut wallet, mut shop) = contacts_wallet_unlisted(&w).await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    wallet.block(&request.payee).await.unwrap();
    // The copy is old enough for a payment to read the list again.
    w.clock.advance_ms(DAY_MS);
    let applied = w.alice.dispatch().applied().len();
    let asked = w.router.log().len();
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap()
        .remove(0);
    assert_eq!(list_reads(&w, asked), 0);
    let [Refusal::Blocked { payment }] = shown.confirmations.as_slice() else {
        panic!("{shown:?}");
    };
    assert_eq!(payment.period, Some(january()));
    assert_eq!(payment.amount, btc("1"));
    let refused = by_user(&mut wallet, &request, january(), naming(&shown))
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&shown.confirmations[0]));
    unpaid(&w, &wallet, applied).await;
    let options = confirming(&shown);
    pays(
        &w,
        &mut wallet,
        &request,
        january(),
        options,
        "lnbc1invoice",
    )
    .await;
}

#[tokio::test]
async fn test_period_destination_public_preview_shows_public_endpoints() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly_by_list()).await;
    publish_endpoints(&w, &[(INVOICE, "lnbc1public")]);
    let shown = preview(&mut wallet, &request, january(), public())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lnbc1public"]);
    let options = naming(&shown[0]).with_mode(public().mode);
    pays(&w, &mut wallet, &request, january(), options, "lnbc1public").await;
}

#[tokio::test]
async fn test_period_destination_past_the_payment_deadline_by_the_device_clock_refused() {
    // January's payment deadline has passed on the wallet's clock, not on the service's: the
    // preview and every payment are refused before any payment state is written, also over a
    // divergent record, which asks the user nothing but stays paused (Paykit spec 6, 7.2
    // step 1).
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let draft = monthly().with_period_deadline_s(60);
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, draft).await;
    let offered = details(january(), "lnbc1jan", START_MS + HOUR_MS);
    shop.send_period_details(&sale, offered).await.unwrap();
    wallet.receive(None).await.unwrap();
    let parent = wallet.request(&request).await.unwrap().record;
    let record = period_key(&wallet, &request, january());
    drop(wallet);
    let deadline = january().starts_at + 60_000;
    let ahead = w.device_clock(deadline + 1);
    let mut early = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, ahead)
        .await;
    // An automatic payment waits for a read of this load (Paykit spec 8.1).
    early.receive(None).await.unwrap();
    let applied = w.alice.dispatch().applied().len();
    for divergent in [false, true] {
        for key in [&parent, &record] {
            crate::divergent::set_divergent(&base, &early, key, divergent);
        }
        let previewed = preview(&mut early, &request, january(), PayOptions::default())
            .await
            .unwrap_err();
        assert_eq!(previewed.refusal(), Some(&Refusal::DeadlinePassed));
        let refused = by_user(&mut early, &request, january(), PayOptions::default())
            .await
            .unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::DeadlinePassed));
    }
    // A later write clears what made them divergent, but the user hasn't seen it.
    for key in [&parent, &record] {
        crate::divergent::set_divergent(&base, &early, key, false);
        assert!(shown_paused(&early, key).await);
        confirm(&mut early, key).await.unwrap();
    }
    let refused = by_policy(&mut early, &request, january())
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::DeadlinePassed));
    unpaid(&w, &early, applied).await;
    drop(early);

    // The deadline is inclusive.
    let on_time = w.device_clock(deadline);
    let mut wallet = w.load_on_clock(&w.alice, base, app_id, on_time).await;
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    let options = naming(&shown[0]);
    pays(
        &w,
        &mut wallet,
        &request,
        january(),
        options,
        "lnbc1invoice",
    )
    .await;
}

#[tokio::test]
async fn test_period_destination_preview_past_the_deadline_reads_nothing() {
    // By the service's time the wallet knows, with no request to a Dispatch, though no record
    // of the period is held.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let draft = monthly().with_period_deadline_s(60);
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, draft).await;
    w.clock.set_ms(january().starts_at + 60_001);
    wallet.receive(None).await.unwrap();
    assert!(period_record(&w, &wallet, &request, january())
        .await
        .is_none());
    let before = w.router.log().len();
    let refused = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::DeadlinePassed));
    assert_eq!(w.router.log().len(), before);
}

#[tokio::test]
async fn test_period_destination_preview_before_the_start_needs_the_early_confirmation() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let refused = preview(&mut wallet, &request, february(), PayOptions::default())
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::PeriodNotStarted));
    let early = |options: PayOptions| options.with_early_payment_confirmed(UserConfirmed::new());
    let shown = preview(
        &mut wallet,
        &request,
        february(),
        early(PayOptions::default()),
    )
    .await
    .unwrap();
    let options = early(naming(&shown[0]));
    pays(
        &w,
        &mut wallet,
        &request,
        february(),
        options,
        "lnbc1invoice",
    )
    .await;
}

#[tokio::test]
async fn test_period_destination_preview_naming_one_refused() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let named = PayOptions::default().with_endpoint(endpoint(INVOICE));
    let refused = preview(&mut wallet, &request, january(), named)
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Usage(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_period_destination_preview_asks_the_method_nothing_about_an_earlier_payment() {
    // January's payment is in progress, then reported failed though it was paid after all.
    // The preview answers from what is kept; the payment learns that it was paid.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.rail.next(Behaviour::Hang);
    let first = by_user(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    let attempt = first.attempt_id();
    let under_way = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap_err();
    assert_eq!(under_way.refusal(), Some(&Refusal::PaymentInProgress));
    w.rail.settle(&attempt, false);
    wallet.resume_payments().await.unwrap();
    w.rail.complete_after_failure(&attempt);
    let lookups = w.rail.lookups_asked(&attempt);
    let before = kept(&wallet).await;
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lnbc1invoice"]);
    assert_eq!(w.rail.lookups_asked(&attempt), lookups);
    assert_eq!(kept(&wallet).await, before);
    let refused = by_user(&mut wallet, &request, january(), naming(&shown[0]))
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::AlreadyPaid));
    assert_eq!(w.rail.all_executions().len(), 1);
}

/// The refusal of a preview of `period` of a subscription not accepted yet, `options` its own.
async fn not_shown(
    wallet: &mut Paykit,
    request: &RequestRef,
    period: PeriodRef,
    options: PayOptions,
) -> Refusal {
    let error = preview(wallet, request, period, options).await.unwrap_err();
    error
        .refusal()
        .unwrap_or_else(|| panic!("{error:?}"))
        .clone()
}

/// The refusal of accepting `request` with nothing confirmed.
async fn not_accepted(wallet: &mut Paykit, request: &RequestRef) -> Refusal {
    let error = wallet.accept_subscription(request).await.unwrap_err();
    error
        .refusal()
        .unwrap_or_else(|| panic!("{error:?}"))
        .clone()
}

#[tokio::test]
async fn test_period_destination_shown_before_accepting_then_accepted_and_paid() {
    // The preview answers before the user accepts and writes nothing, no acceptance either.
    // Paying what it showed still needs the acceptance; after it, exactly that is paid, once.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    let applied = w.alice.dispatch().applied().len();
    let before = kept(&wallet).await;
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(
        handed_for(&w),
        [(EndpointSource::Request, PaidFor::BillingPeriod)]
    );
    assert_eq!(payloads(&shown), ["lnbc1invoice"]);
    assert_eq!(shown[0].app_id, shop.app_id());
    assert_eq!(shown[0].amount, btc("1"));
    assert_eq!(shown[0].confirmations, []);
    kept_by_preview(&changed(&before, &kept(&wallet).await), false);
    let refused = by_user(&mut wallet, &request, january(), naming(&shown[0]))
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::NotSubscribed));
    unpaid(&w, &wallet, applied).await;
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Open
    );

    wallet.accept_subscription(&request).await.unwrap();
    let options = naming(&shown[0]);
    pays(
        &w,
        &mut wallet,
        &request,
        january(),
        options.clone(),
        "lnbc1invoice",
    )
    .await;
    let again = by_user(&mut wallet, &request, january(), options)
        .await
        .unwrap_err();
    assert_eq!(again.refusal(), Some(&Refusal::AlreadyPaid));
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_period_destination_shown_before_accepting_at_the_requests_fixed_rate() {
    // The request's own rates are signed with it: the amount shown before accepting is the
    // one paid after it, on the same confirmation.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let mut draft = crate::conversion::priced(
        w.clock.now_ms(),
        &[(INVOICE, "lnbc1invoice")],
        &[("btc", "0.0000123456")],
    );
    draft.recurrence = monthly().recurrence;
    let request = requested(&w, &mut shop, &mut wallet, draft).await;
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(shown[0].amount, btc("0.00012346"));
    assert!(matches!(
        shown[0].confirmations.as_slice(),
        [Refusal::PricedByRate { .. }]
    ));
    wallet.accept_subscription(&request).await.unwrap();
    let options = confirming(&shown[0]);
    pays(
        &w,
        &mut wallet,
        &request,
        january(),
        options,
        "lnbc1invoice",
    )
    .await;
    let attempt = wallet.payments().await.unwrap()[0].attempt_id;
    assert_eq!(w.rail.paid_amount(&attempt), Some(btc("0.00012346")));
}

#[tokio::test]
async fn test_period_destination_shown_before_accepting_replaced_since_refused() {
    // The payee's newer list arrives once the user has accepted: the payment naming the
    // destination shown before is refused with nothing written, and the new one is shown.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = requested(&w, &mut shop, &mut wallet, monthly_by_list()).await;
    let wallets = [wallet.app_id()];
    lightning_list(&w, &mut shop, &wallets, list_version(1, 1), "lno1old").await;
    wallet.receive(None).await.unwrap();
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lno1old"]);
    wallet.accept_subscription(&request).await.unwrap();
    lightning_list(&w, &mut shop, &wallets, list_version(1, 2), "lno1new").await;
    wallet.receive(None).await.unwrap();
    let applied = w.alice.dispatch().applied().len();
    let refused = by_user(&mut wallet, &request, january(), naming(&shown[0]))
        .await
        .unwrap_err();
    assert!(held_changed(&refused), "{refused:?}");
    unpaid(&w, &wallet, applied).await;
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lno1new"]);
}

#[tokio::test]
async fn test_period_destination_before_accepting_waits_for_its_period_details() {
    // Later periods of a request with `per_period_endpoints` are paid to their own details,
    // sent only after the acceptance: the preview says so, though details came early, and
    // doesn't show the request's endpoints in their place.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let own = monthly().with_per_period_endpoints();
    let own = requested(&w, &mut shop, &mut wallet, own).await;
    let shared = requested(&w, &mut shop, &mut wallet, monthly()).await;
    crate::periods::inject_details(&w, &[wallet.app_id()], own.request_hash, february());
    wallet.receive(None).await.unwrap();
    let early = PayOptions::default().with_early_payment_confirmed(UserConfirmed::new());
    assert_eq!(
        not_shown(&mut wallet, &own, february(), early.clone()).await,
        Refusal::NotSubscribed
    );
    // The request's own endpoints serve the first period, and every one without the flag.
    let first = preview(&mut wallet, &own, january(), PayOptions::default()).await;
    assert_eq!(payloads(&first.unwrap()), ["lnbc1invoice"]);
    let later = preview(&mut wallet, &shared, february(), early).await;
    assert_eq!(payloads(&later.unwrap()), ["lnbc1invoice"]);
}

/// Bob's monthly request for 10 usd at the rates of its period details, to an account in usd
/// and an invoice in btc, or with `invoice_only` just the latter.
fn monthly_in_usd(invoice_only: bool) -> RequestDraft {
    let endpoints = [(INVOICE, "lnbc1usd"), (ACCOUNT, "acct-1")];
    let offered = if invoice_only {
        &endpoints[..1]
    } else {
        &endpoints[..]
    };
    let mut draft = crate::conversion::priced(START_MS, offered, &[]);
    draft.recurrence = monthly().recurrence;
    draft.with_conversion(Conversion::PerPeriod)
}

#[tokio::test]
async fn test_period_destination_before_accepting_leaves_out_what_period_rates_price() {
    // An endpoint of the requested asset needs no rate: it is shown and paid as asked, also
    // once rates came after the acceptance. One only period details price is left out.
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(INVOICE), endpoint(ACCOUNT)]);
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = requested(&w, &mut shop, &mut wallet, monthly_in_usd(false)).await;
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["acct-1"]);
    assert_eq!(shown[0].amount, crate::conversion::usd("10"));
    assert_eq!(shown[0].confirmations, []);
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    let mut offered = details(january(), "unused", START_MS + DAY_MS);
    offered.payment_endpoints = None;
    offered.rates = Some(vec![rate("0.0000123456")]);
    send_details(&w, &mut shop, &sale, offered, &mut wallet).await;
    let options = naming(&shown[0]);
    pays(&w, &mut wallet, &request, january(), options, "acct-1").await;
}

#[tokio::test]
async fn test_period_destination_before_accepting_waits_for_the_period_rates() {
    // With nothing but endpoints that period details price, the user accepts first, though
    // details with a rate came early. A method that pays none of them refuses for that:
    // accepting wouldn't help.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = requested(&w, &mut shop, &mut wallet, monthly_in_usd(true)).await;
    let mut early = details(january(), "unused", START_MS + DAY_MS);
    early.payment_endpoints = None;
    early.rates = Some(vec![rate("0.0000123456")]);
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[wallet.app_id()],
        "paykit.payment_period_details",
        vec![request.request_hash],
        early.to_body().unwrap(),
    );
    wallet.receive(None).await.unwrap();
    assert_eq!(
        not_shown(&mut wallet, &request, january(), PayOptions::default()).await,
        Refusal::NotSubscribed
    );
    w.rail.set_endpoint_identifiers(vec![endpoint(ACCOUNT)]);
    assert!(matches!(
        not_shown(&mut wallet, &request, january(), PayOptions::default()).await,
        Refusal::UnsupportedEndpoint(_)
    ));
}

#[tokio::test]
async fn test_period_destination_before_accepting_waits_for_rates_in_any_order() {
    // The method names no smallest unit for the account, so it can't be paid at all. The
    // invoice only awaits a rate: the user accepts first, wherever the method puts it.
    let w = World::new();
    w.rail.set_fraction_digits(endpoint(ACCOUNT), None);
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = requested(&w, &mut shop, &mut wallet, monthly_in_usd(false)).await;
    for order in [[ACCOUNT, INVOICE], [INVOICE, ACCOUNT]] {
        w.rail
            .set_endpoint_identifiers(order.map(endpoint).to_vec());
        assert_eq!(
            not_shown(&mut wallet, &request, january(), PayOptions::default()).await,
            Refusal::NotSubscribed,
            "{order:?}"
        );
    }
}

#[tokio::test]
async fn test_period_destination_without_an_asset_never_waits_for_rates() {
    // A list may offer an endpoint whose asset can't be told, and no rate can price it:
    // accepting wouldn't help, so the preview refuses it as the payment does after the
    // acceptance.
    let w = World::new();
    w.rail.set_endpoint_identifiers(vec![endpoint("voucher")]);
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let mut draft = monthly_in_usd(true);
    draft.destination = RequestDestination::Any;
    let request = requested(&w, &mut shop, &mut wallet, draft).await;
    let wallets = [wallet.app_id()];
    let offered = [("voucher", "code-1")];
    list_with(&w, &mut shop, &wallets, list_version(1, 1), &offered).await;
    wallet.receive(None).await.unwrap();
    let before = not_shown(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(
        matches!(before, Refusal::UnsupportedEndpoint(_)),
        "{before:?}"
    );
    wallet.accept_subscription(&request).await.unwrap();
    let refused = by_user(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&before));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_period_destination_before_accepting_uses_no_period_details_held() {
    // A provider loss can bring back an earlier request record, without the acceptance,
    // beside a period record with details: their rate shows nothing before the user accepts.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly_in_usd(true)).await;
    let mut offered = details(january(), "unused", START_MS + DAY_MS);
    offered.payment_endpoints = None;
    offered.rates = Some(vec![rate("0.0000123456")]);
    send_details(&w, &mut shop, &sale, offered, &mut wallet).await;
    let shown = preview(&mut wallet, &request, january(), PayOptions::default()).await;
    assert_eq!(payloads(&shown.unwrap()), ["lnbc1usd"]);

    let mut earlier = request_record(&w, &wallet, &request).await;
    earlier.response = None;
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    write_payer_record(&mut wallet, &natural, &earlier).await;
    let held = period_record(&w, &wallet, &request, january()).await;
    assert!(held.unwrap().period_details.is_some());
    assert_eq!(
        not_shown(&mut wallet, &request, january(), PayOptions::default()).await,
        Refusal::NotSubscribed
    );
}

#[tokio::test]
async fn test_period_destination_not_shown_for_a_proposal_expired_or_ended() {
    // What accepting refuses, the preview refuses the same way.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let rejected = requested(&w, &mut shop, &mut wallet, monthly()).await;
    wallet.reject_request(&rejected, None).await.unwrap();
    let cancelled = requested(&w, &mut shop, &mut wallet, monthly()).await;
    let sale = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|sale| sale.request_hash == Some(cancelled.request_hash))
        .unwrap()
        .record;
    shop.cancel_sent_request(&sale, None).await.unwrap();
    let expiring = requested(&w, &mut shop, &mut wallet, monthly()).await;
    // The proposal expiry's own millisecond is the last to accept in.
    w.clock.set_ms(START_MS + DAY_MS);
    wallet.receive(None).await.unwrap();
    let shown = preview(&mut wallet, &expiring, january(), PayOptions::default()).await;
    assert_eq!(payloads(&shown.unwrap()), ["lnbc1invoice"]);
    w.clock.advance_ms(1);
    wallet.receive(None).await.unwrap();
    for (request, refusal) in [
        (rejected, Refusal::Rejected),
        (cancelled, Refusal::Cancelled),
        (expiring, Refusal::DeadlinePassed),
    ] {
        let options = PayOptions::default();
        assert_eq!(
            not_shown(&mut wallet, &request, january(), options).await,
            refusal
        );
        assert_eq!(not_accepted(&mut wallet, &request).await, refusal);
    }
}

#[tokio::test]
async fn test_period_destination_of_an_expired_proposal_asks_for_no_list() {
    // No list is held: before its expiry the preview asks the payee for one, as the payment
    // would. After it, nothing is asked or written.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = requested(&w, &mut shop, &mut wallet, monthly_by_list()).await;
    w.clock.set_ms(START_MS + DAY_MS + 1);
    wallet.receive(None).await.unwrap();
    let before = kept(&wallet).await;
    let asked = w.router.log().len();
    assert_eq!(
        not_shown(&mut wallet, &request, january(), PayOptions::default()).await,
        Refusal::DeadlinePassed
    );
    assert_eq!(kept(&wallet).await, before);
    assert_eq!(w.router.log().len(), asked);

    let open = requested(&w, &mut shop, &mut wallet, {
        let mut draft = monthly_by_list();
        draft.proposal_expires_at_ms = None;
        draft
    })
    .await;
    assert!(matches!(
        not_shown(&mut wallet, &open, january(), PayOptions::default()).await,
        Refusal::WaitingForList { .. }
    ));
}

#[tokio::test]
async fn test_period_destination_of_a_blocked_payee_shown_once_accepted() {
    // The refusal is the acceptance's own, which the user confirms to accept; the preview
    // then lists the payment's confirmation with the destination.
    let w = World::new();
    let (mut wallet, mut shop) = contacts_wallet_unlisted(&w).await;
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    let refused = not_shown(&mut wallet, &request, january(), PayOptions::default()).await;
    assert_eq!(not_accepted(&mut wallet, &request).await, refused);
    let Refusal::Blocked { payment } = refused else {
        panic!("{refused:?}");
    };
    let confirmed = AcceptOptions::default().with_blocked_confirmed(*payment);
    wallet
        .accept_subscription_with(&request, confirmed)
        .await
        .unwrap();
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    assert!(matches!(
        shown[0].confirmations.as_slice(),
        [Refusal::Blocked { payment }] if payment.period == Some(january())
    ));
    let options = confirming(&shown[0]);
    pays(
        &w,
        &mut wallet,
        &request,
        january(),
        options,
        "lnbc1invoice",
    )
    .await;
}

#[tokio::test]
async fn test_period_destination_of_a_held_proposal_shown_on_the_users_confirmation() {
    // Restored from a backup taken before the user answered: the preview and the acceptance
    // wait for the same confirmation.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut wallet).await;
    wallet.receive(None).await.unwrap();
    wallet.reconcile().await.unwrap();
    wallet.finish_restore().await.unwrap();
    let refused = not_shown(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(matches!(refused, Refusal::HeldAfterRestore { .. }));
    assert_eq!(not_accepted(&mut wallet, &request).await, refused);
    let held = crate::common::held(&wallet, &request).await;
    let options = PayOptions::default().with_possibly_cancelled_confirmed(held.clone());
    let shown = preview(&mut wallet, &request, january(), options)
        .await
        .unwrap();
    let confirmed = AcceptOptions::default().with_possibly_cancelled_confirmed(held);
    wallet
        .accept_subscription_with(&request, confirmed)
        .await
        .unwrap();
    let options = naming(&shown[0]);
    pays(
        &w,
        &mut wallet,
        &request,
        january(),
        options,
        "lnbc1invoice",
    )
    .await;
}

#[tokio::test]
async fn test_period_destination_not_shown_before_accepting_by_an_app_that_left() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    wallet
        .app_mut()
        .leave(LeaveMode::Immediate(UserConfirmed::new()))
        .await
        .unwrap();
    let left = |error: &paykit_sdk::PaykitError| {
        matches!(
            error,
            paykit_sdk::PaykitError::Client(AppError::Refused(ClientRefusal::Left))
        )
    };
    let refused = preview(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(left(&refused.unwrap_err()));
    assert!(wallet.accept_subscription(&request).await.is_err());
}

#[tokio::test]
async fn test_period_destination_shown_before_an_acceptance_kept_paid_once_recorded() {
    // The Dispatch doesn't answer the acceptance, which is kept: nothing is paid before it is
    // recorded, and then what was shown is paid once.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = requested(&w, &mut shop, &mut wallet, monthly()).await;
    let shown = preview(&mut wallet, &request, january(), PayOptions::default())
        .await
        .unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        });
    let accepted = wallet.accept_subscription(&request).await.unwrap();
    assert!(matches!(
        accepted.delivery,
        paykit_sdk::MessageDelivery::Kept { .. }
    ));
    let options = naming(&shown[0]);
    let refused = by_user(&mut wallet, &request, january(), options.clone())
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::NotSubscribed));
    assert!(w.rail.all_executions().is_empty());
    wallet.receive(None).await.unwrap();
    pays(
        &w,
        &mut wallet,
        &request,
        january(),
        options,
        "lnbc1invoice",
    )
    .await;
}
