//! Showing a request's destination before the user approves its payment, and paying only
//! what was shown (Paykit spec 8.1, "Showing the destination"; 8.4, "The payload reviewed").

use std::collections::BTreeMap;
use std::sync::Arc;

use paykit_lib::bodies::{ListEndpoint, RequestDestination};
use paykit_lib::PaymentEndpointPayload;
use paykit_sdk::rail::{Behaviour, RailError};
use paykit_sdk::{
    HeldForUserReason, PayOptions, PayOutcome, Paykit, PaykitError, PaymentMode, Refusal,
    RequestRef, RequestStatus, ShownDestination,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};
use serde_json::json;

use crate::common::{
    btc, draft, endpoint, list_version, request_from, single_use_payload, store, World,
};
use crate::final_check::{change_shop_on_the_dispatch_only, held_dispatch, shop_removed};

pub(crate) const LIGHTNING: &str = "btc-lightning-bolt12";
pub(crate) const ONCHAIN: &str = "btc-bitcoin-p2wpkh";
const ACCOUNT: &str = "usd-ach-account";

/// Bob's shop sends alice's `wallets` a list of `version` offering `payload` under the
/// reusable Lightning identifier.
pub(crate) async fn lightning_list(
    w: &World,
    shop: &mut Paykit,
    wallets: &[[u8; 16]],
    version: paykit_lib::ListVersion,
    payload: &str,
) {
    list_of(w, shop, wallets, version, LIGHTNING, payload).await;
}

/// Bob's shop sends alice's `wallets` a list of `version` offering `payload` under the
/// reusable identifier `id`.
pub(crate) async fn list_of(
    w: &World,
    shop: &mut Paykit,
    wallets: &[[u8; 16]],
    version: paykit_lib::ListVersion,
    id: &str,
    payload: &str,
) {
    list_with(w, shop, wallets, version, &[(id, payload)]).await;
}

/// Bob's shop sends alice's `wallets` a list of `version` offering `endpoints`, an identifier
/// and a payload each, all reusable.
pub(crate) async fn list_with(
    w: &World,
    shop: &mut Paykit,
    wallets: &[[u8; 16]],
    version: paykit_lib::ListVersion,
    endpoints: &[(&str, &str)],
) {
    let endpoints = endpoints
        .iter()
        .map(|(id, payload)| {
            let offered = ListEndpoint {
                payload: PaymentEndpointPayload::new(payload).unwrap(),
                single_use: false,
            };
            (endpoint(id), offered)
        })
        .collect();
    w.list_to_alice_with(shop, wallets, version, endpoints)
        .await;
}

/// A request from bob's shop that any current list of his pays, received by `wallet`.
async fn any_list_request(w: &World, shop: &mut Paykit, wallet: &mut Paykit) -> RequestRef {
    let mut draft = draft("1", w.clock.now_ms());
    draft.destination = RequestDestination::Any;
    let request = request_from(shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    request
}

/// The payment options naming `shown`, as a host builds them once the user approved it.
pub(crate) fn naming(shown: &ShownDestination) -> PayOptions {
    PayOptions::default()
        .with_list_app(shown.app_id)
        .with_endpoint(shown.endpoint_id.clone())
        .with_expected_payload_hash(shown.payload_hash)
        .with_expected_amount(shown.amount.clone())
}

/// As [`naming`], with everything `shown` needs confirmed, as the host passes it back.
pub(crate) fn confirming(shown: &ShownDestination) -> PayOptions {
    shown
        .confirmations
        .iter()
        .fold(naming(shown), |options, needed| match needed {
            Refusal::PricedByRate { payment } => options.with_rate_authorized((**payment).clone()),
            Refusal::Transfer { quote, .. } => options.with_transfer_confirmed((**quote).clone()),
            Refusal::Blocked { payment } => options.with_blocked_confirmed((**payment).clone()),
            other => panic!("not one the payment can be made with: {other:?}"),
        })
}

/// The one confirmation `shown` needs, as the refusal of a payment without it.
pub(crate) fn confirmation_of(shown: &ShownDestination) -> PaykitError {
    let [needed] = shown.confirmations.as_slice() else {
        panic!("one confirmation: {:?}", shown.confirmations);
    };
    needed.clone().into()
}

/// The payloads a preview listed, in its order.
pub(crate) fn payloads(shown: &[ShownDestination]) -> Vec<&str> {
    shown.iter().map(|shown| shown.payload.as_str()).collect()
}

/// The preview of `request` with `options`, which lists one destination.
async fn only_shown(
    wallet: &mut Paykit,
    request: &RequestRef,
    options: PayOptions,
) -> ShownDestination {
    let mut shown = wallet
        .request_destination_preview(request, options)
        .await
        .unwrap();
    assert_eq!(shown.len(), 1, "{shown:?}");
    shown.remove(0)
}

pub(crate) fn hash(payload: &str) -> [u8; 32] {
    pubky_dispatch_core::enc::hash(payload.as_bytes())
}

pub(crate) fn held_changed(error: &PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(paykit_sdk::Refusal::HeldForUser(
            HeldForUserReason::DestinationChanged
        ))
    )
}

/// What the payer's side shows of a payment that wrote nothing: no journal entry, the request
/// still open, no op applied at alice's Dispatch since `applied`, nothing handed to the method.
async fn nothing_written(w: &World, wallet: &Paykit, request: &RequestRef, applied: usize) {
    assert!(wallet.payments().await.unwrap().is_empty());
    assert_eq!(
        wallet.request(request).await.unwrap().status,
        RequestStatus::Open
    );
    assert_eq!(w.alice.dispatch().applied().len(), applied);
    assert!(w.rail.all_executions().is_empty());
}

/// The Paykit keys of `wallet`'s store, with their values.
pub(crate) async fn kept(wallet: &Paykit) -> BTreeMap<String, Vec<u8>> {
    wallet
        .app()
        .protocol_scan("paykit", b"")
        .await
        .unwrap()
        .into_iter()
        .map(|(key, value)| (String::from_utf8(key).unwrap(), value))
        .collect()
}

/// The Paykit keys written or deleted between `before` and `after`.
pub(crate) fn changed(
    before: &BTreeMap<String, Vec<u8>>,
    after: &BTreeMap<String, Vec<u8>>,
) -> Vec<String> {
    let mut keys: Vec<String> = after
        .iter()
        .filter(|(key, value)| before.get(*key) != Some(*value))
        .map(|(key, _)| key.clone())
        .chain(
            before
                .keys()
                .filter(|key| !after.contains_key(*key))
                .cloned(),
        )
        .collect();
    keys.sort();
    keys
}

/// What a preview may keep (Paykit spec 8.1, "Showing the destination"): the public records
/// it saw and a divergence it found; when one is due, a list request, its mark and what its
/// delivery's read of the lists keeps (the copy, its time and the service time observed).
pub(crate) fn kept_by_preview(keys: &[String], list_request: bool) {
    let request_keys = ["lq/", "qs/"];
    let lists_read = ["lf", "lr", "lu", "lt", "sv", "fg", "dl"];
    for key in keys {
        let allowed = key.starts_with("ar/")
            || key.starts_with("dv/")
            || (list_request
                && (request_keys.iter().any(|prefix| key.starts_with(prefix))
                    || lists_read.contains(&key.as_str())));
        assert!(allowed, "the preview wrote {key}: {keys:?}");
    }
}

/// Bob's shop publishes `endpoints` as its public endpoints.
pub(crate) fn publish_endpoints(w: &World, endpoints: &[(&str, &str)]) {
    let ids: Vec<&str> = endpoints.iter().map(|(id, _)| *id).collect();
    let offered: serde_json::Map<String, serde_json::Value> = endpoints
        .iter()
        .map(|(id, payload)| ((*id).to_owned(), json!(payload)))
        .collect();
    crate::public::publish_app_at(
        w,
        "shop",
        json!({
            "capabilities": { "endpoint_identifiers": ids },
            "public_endpoints": offered,
        }),
        w.clock.now_ms(),
        Some(w.clock.now_ms() + 30 * pubky_dispatch_core::records::DAY_MS),
    );
}

pub(crate) fn public() -> PayOptions {
    PayOptions::default().with_mode(PaymentMode::Public(UserConfirmed::new()))
}

/// [`nothing_written`], for a request whose view shows its payee blocked.
pub(crate) async fn unpaid(w: &World, wallet: &Paykit, applied: usize) {
    assert!(wallet.payments().await.unwrap().is_empty());
    assert_eq!(w.alice.dispatch().applied().len(), applied);
    assert!(w.rail.all_executions().is_empty());
}

/// The payload money moved to for the wallet's only payment.
pub(crate) async fn paid_payload(w: &World, wallet: &Paykit) -> String {
    let payments = wallet.payments().await.unwrap();
    assert_eq!(payments.len(), 1);
    w.rail.paid_payload(&payments[0].attempt_id).unwrap()
}

#[tokio::test]
async fn test_request_destination_preview_equals_what_the_payment_pays() {
    // Two of bob's apps share lists; the method prefers Lightning, which only the shop's
    // offers. The preview lists both in the method's order, and the payment naming the first
    // pays exactly that.
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ONCHAIN)]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut seller = w
        .join(
            &w.bob,
            "seller-wallet",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 1),
        "lno1shop",
    )
    .await;
    seller.app_mut().invite(&w.alice_id()).await.unwrap();
    crate::destinations::list_from(
        &w,
        "seller-wallet",
        wallet.app_id(),
        list_version(1, 2),
        ONCHAIN,
        "bc1qwallet",
    );
    let request = any_list_request(&w, &mut shop, &mut wallet).await;

    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lno1shop", "bc1qwallet"]);
    assert_eq!(shown[0].app_id, shop.app_id());
    assert_eq!(shown[0].endpoint_id.as_str(), LIGHTNING);
    assert_eq!(shown[0].payload_hash, hash("lno1shop"));
    assert_eq!(shown[1].app_id, seller.app_id());
    assert_eq!(shown[1].endpoint_id.as_str(), ONCHAIN);
    for shown in &shown {
        assert_eq!(shown.amount, btc("1"));
        assert_eq!(shown.confirmations, []);
    }

    let outcome = wallet
        .pay_request(&request, naming(&shown[0]))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(&w, &wallet).await, "lno1shop");
    assert_eq!(
        wallet.payments().await.unwrap()[0].endpoint_id.as_str(),
        LIGHTNING
    );
}

#[tokio::test]
async fn test_request_destination_preview_of_own_endpoints_paid() {
    // A request carrying its own endpoint shows its sender's app and that payload.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.app_id, shop.app_id());
    assert_eq!(shown.endpoint_id.as_str(), "btc-lightning-bolt11");
    assert_eq!(shown.payload.as_str(), "lnbc1invoice");
    let outcome = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(&w, &wallet).await, "lnbc1invoice");
}

#[tokio::test]
async fn test_request_destination_preview_writes_no_payment_state() {
    // The preview writes no journal entry, attempt, claim, activity record or mark, and
    // sends nothing; with nothing new to read, a second one commits nothing at all.
    let w = World::new();
    let observed = Arc::new(FaultStore::new(store(), Fault::None));
    let mut wallet = w
        .wallet_on("wallet", Arc::clone(&observed) as Arc<dyn StateStore>)
        .await;
    let mut shop = w.shop().await;
    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 1),
        "lno1shop",
    )
    .await;
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let applied = w.alice.dispatch().applied().len();
    let sent = w.bob.dispatch().entries_from(&w.alice_id());

    let before = kept(&wallet).await;
    wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
    kept_by_preview(&changed(&before, &kept(&wallet).await), false);
    nothing_written(&w, &wallet, &request, applied).await;
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);

    let commits = observed.commits();
    let before = kept(&wallet).await;
    wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
    assert_eq!(observed.commits(), commits);
    assert_eq!(kept(&wallet).await, before);
    nothing_written(&w, &wallet, &request, applied).await;
}

#[tokio::test]
async fn test_request_destination_preview_first_public_read_keeps_only_records_seen() {
    // A first preview to public endpoints reads the payee's records: it keeps that it saw
    // them, so a later payment is never shown older ones (Paykit spec 4), and nothing else.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish_endpoints(&w, &[(LIGHTNING, "lno1tips")]);
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let applied = w.alice.dispatch().applied().len();
    let before = kept(&wallet).await;
    let shown = only_shown(&mut wallet, &request, public()).await;
    assert_eq!(shown.payload.as_str(), "lno1tips");
    let keys = changed(&before, &kept(&wallet).await);
    assert!(keys.iter().any(|key| key.starts_with("ar/")), "{keys:?}");
    kept_by_preview(&keys, false);
    nothing_written(&w, &wallet, &request, applied).await;
}

#[tokio::test]
async fn test_request_destination_preview_without_a_list_asks_and_waits() {
    // No list is held: the preview asks the payee for one, as the payment would, and says it
    // waits; a second preview the same day doesn't ask again (Paykit spec 8.4, No usable
    // list).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let sent = w.bob.dispatch().entries_from(&w.alice_id());
    for (asked, due) in [(1, true), (1, false)] {
        let before = kept(&wallet).await;
        let waits = wallet
            .request_destination_preview(&request, PayOptions::default())
            .await
            .unwrap_err();
        assert!(
            matches!(
                waits.refusal(),
                Some(paykit_sdk::Refusal::WaitingForList { .. })
            ),
            "{waits:?}"
        );
        let keys = changed(&before, &kept(&wallet).await);
        kept_by_preview(&keys, due);
        // A request already outstanding: no send-path work at all.
        assert_eq!(keys.is_empty(), !due, "{keys:?}");
        wallet.flush().await.unwrap();
        assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent + asked);
    }
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_request_destination_changed_list_held() {
    // The user is shown the list's payload; bob replaces his list before the payment. The
    // payment naming the old one is held before any write, and a new preview shows the new
    // one, which its payment pays.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 1),
        "lno1first",
    )
    .await;
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.payload.as_str(), "lno1first");

    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 2),
        "lno1second",
    )
    .await;
    wallet.receive(None).await.unwrap();
    let applied = w.alice.dispatch().applied().len();
    let refused = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap_err();
    assert!(held_changed(&refused), "{refused:?}");
    nothing_written(&w, &wallet, &request, applied).await;

    let again = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(again.payload.as_str(), "lno1second");
    let outcome = wallet
        .pay_request(&request, naming(&again))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(&w, &wallet).await, "lno1second");
}

#[tokio::test]
async fn test_request_destination_used_single_use_held() {
    // The user is shown the list's single-use endpoint; another of alice's apps uses it
    // before the payment. The payment naming it is refused, and no other endpoint is paid
    // in its place, from that list or the next.
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(ONCHAIN), endpoint(LIGHTNING)]);
    let mut wallet = w.wallet("wallet").await;
    let mut other = w.wallet("other").await;
    let mut shop = w.shop().await;
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id(), other.app_id()],
        list_version(1, 1),
    )
    .await;
    other.receive(None).await.unwrap();
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap()
        .remove(0);
    assert_eq!(shown.endpoint_id.as_str(), ONCHAIN);
    let used = other
        .pay_without_request(paykit_sdk::UnrequestedPayment::new(w.bob_id(), btc("1")))
        .await
        .outcome
        .unwrap();
    assert!(matches!(used, PayOutcome::Paid { .. }), "{used:?}");
    let executions = w.rail.all_executions();

    // The list version is used up: the payment would ask for a new list, so the shown
    // endpoint isn't paid and nothing else is (Paykit spec 8.4, No usable list).
    wallet.receive(None).await.unwrap();
    let refused = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::WaitingForList { .. })
        ),
        "{refused:?}"
    );
    // Bob's next list arrives: the payment naming the used endpoint is held, and the new
    // list's endpoint is never paid in its place.
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id(), other.app_id()],
        list_version(1, 2),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let refused = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap_err();
    assert!(held_changed(&refused), "{refused:?}");
    assert!(wallet.payments().await.unwrap().is_empty());
    assert_eq!(w.rail.all_executions(), executions);
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
}

#[tokio::test]
async fn test_request_destination_never_listed_refused() {
    // A name the payee never offered matches nothing the payment would use: a payload, an
    // identifier or an app of its own choosing is refused before any write.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 1),
        "lno1shop",
    )
    .await;
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    let applied = w.alice.dispatch().applied().len();
    let forged = [
        naming(&shown).with_expected_payload_hash(hash("lno1attacker")),
        naming(&shown).with_endpoint(endpoint(ONCHAIN)),
        naming(&shown).with_list_app(wallet.app_id()),
    ];
    for options in forged {
        let refused = wallet
            .pay_request(&request, options)
            .await
            .outcome
            .unwrap_err();
        assert!(held_changed(&refused), "{refused:?}");
        nothing_written(&w, &wallet, &request, applied).await;
    }
}

#[tokio::test]
async fn test_request_destination_incomplete_name_refused() {
    // A shown payload is one app's under one identifier, for one amount: a name without one
    // of them is the caller's mistake (Paykit spec 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 1),
        "lno1shop",
    )
    .await;
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    let applied = w.alice.dispatch().applied().len();
    for options in [
        PayOptions::default()
            .with_list_app(shown.app_id)
            .with_expected_payload_hash(shown.payload_hash)
            .with_expected_amount(shown.amount.clone()),
        PayOptions::default()
            .with_endpoint(shown.endpoint_id.clone())
            .with_expected_payload_hash(shown.payload_hash)
            .with_expected_amount(shown.amount.clone()),
        PayOptions::default()
            .with_list_app(shown.app_id)
            .with_endpoint(shown.endpoint_id.clone())
            .with_expected_payload_hash(shown.payload_hash),
        PayOptions::default().with_expected_amount(shown.amount.clone()),
    ] {
        let refused = wallet
            .pay_request(&request, options)
            .await
            .outcome
            .unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(paykit_sdk::Refusal::Usage(_))),
            "{refused:?}"
        );
        nothing_written(&w, &wallet, &request, applied).await;
    }
    // Nor does a preview take a name: it lists every destination.
    let refused = wallet
        .request_destination_preview(&request, naming(&shown))
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(paykit_sdk::Refusal::Usage(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_request_destination_required_app_names_only_that_app() {
    // A request requiring the shop: a name of another app is the caller's mistake, never
    // paid to either; the shop's own shown endpoint is paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 1),
        "lno1shop",
    )
    .await;
    let mut draft = draft("1", w.clock.now_ms());
    draft.destination = RequestDestination::RequiredApp(shop.app_id());
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.app_id, shop.app_id());
    let applied = w.alice.dispatch().applied().len();
    let refused = wallet
        .pay_request(&request, naming(&shown).with_list_app(wallet.app_id()))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(paykit_sdk::Refusal::Usage(_))),
        "{refused:?}"
    );
    nothing_written(&w, &wallet, &request, applied).await;
    let outcome = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(&w, &wallet).await, "lno1shop");
}

/// Alice's wallet, holding `paykit_contacts`, with a request from bob's shop that its list
/// pays.
pub(crate) async fn contacts_wallet(w: &World) -> (Paykit, Paykit, RequestRef) {
    let (mut wallet, mut shop) = contacts_wallet_unlisted(w).await;
    lightning_list(
        w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 1),
        "lno1shop",
    )
    .await;
    let request = any_list_request(w, &mut shop, &mut wallet).await;
    (wallet, shop, request)
}

/// As [`contacts_wallet`], with no list held of bob's shop and no request.
pub(crate) async fn contacts_wallet_unlisted(w: &World) -> (Paykit, Paykit) {
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            paykit_sdk::AppScopes::new()
                .pay()
                .manage_contacts()
                .build()
                .unwrap(),
            paykit_sdk::PaykitConfig::default(),
            store(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let shop = w.shop().await;
    (wallet, shop)
}

/// Whether `error` says bob is blocked and so asked for no list.
pub(crate) fn held_blocked(error: &PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(Refusal::HeldForUser(
            HeldForUserReason::CounterpartyBlocked(_)
        ))
    )
}

/// The blocked payment `error` refuses.
pub(crate) fn blocked_payment(error: &PaykitError) -> paykit_sdk::BlockedPayment {
    match error.refusal() {
        Some(Refusal::Blocked { payment }) => (**payment).clone(),
        _ => panic!("{error:?}"),
    }
}

/// The deny-list reads in the router's log since `from`.
pub(crate) fn list_reads(w: &World, from: usize) -> usize {
    w.router.log()[from..]
        .iter()
        .filter(|line| line.starts_with("GET ") && line.contains("/allow"))
        .count()
}

#[tokio::test]
async fn test_request_destination_known_blocked_payee_shown_as_blocked() {
    // The copy of the deny list this app holds names bob: the preview shows the block with the
    // destination, with no read of its own, and the payment is refused for it until the user
    // confirms it (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, _shop, request) = contacts_wallet(&w).await;
    wallet.block(&w.bob_id()).await.unwrap();
    let applied = w.alice.dispatch().applied().len();
    let before = w.router.log().len();
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.payload.as_str(), "lno1shop");
    let payment = blocked_payment(&confirmation_of(&shown));
    assert_eq!(payment.payee, w.bob_id());
    assert_eq!(payment.request, Some(request));
    assert_eq!(payment.amount, shown.amount);
    assert_eq!(list_reads(&w, before), 0);
    unpaid(&w, &wallet, applied).await;

    let refused = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(blocked_payment(&refused), payment);
    unpaid(&w, &wallet, applied).await;
    let outcome = wallet
        .pay_request(&request, confirming(&shown))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_request_destination_stale_deny_list_read_only_by_the_payment() {
    // Another of alice's apps blocks bob, and this app's copy of the deny list is old. The
    // preview reads no list, which a read may act on by writing, and shows the destination;
    // the payment reads the list and refuses bob (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, _shop, request) = contacts_wallet(&w).await;
    let mut phone = w
        .join_with(
            &w.alice,
            "phone",
            paykit_sdk::AppScopes::new()
                .pay()
                .manage_contacts()
                .build()
                .unwrap(),
            paykit_sdk::PaykitConfig::default(),
            store(),
        )
        .await;
    phone.block(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    let before = w.router.log().len();
    let stored = kept(&wallet).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(list_reads(&w, before), 0);
    kept_by_preview(&changed(&stored, &kept(&wallet).await), false);
    let before = w.router.log().len();
    let refused = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap_err();
    blocked_payment(&refused);
    assert_eq!(list_reads(&w, before), 1);
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_request_destination_unnamed_payment_pays_as_before() {
    // A payment that names nothing chooses at payment time, as without a preview: the list
    // that replaced the one shown is paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 1),
        "lno1first",
    )
    .await;
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.payload.as_str(), "lno1first");
    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 2),
        "lno1second",
    )
    .await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(&w, &wallet).await, "lno1second");
}

#[tokio::test]
async fn test_request_destination_resume_pays_the_journaled_one() {
    // A named payment is handed to the method, which pays but loses its answer: the attempt
    // stays open. A payment naming another destination is refused, and the resume finishes
    // the attempt to the destination its journal entry holds, paid once (Paykit spec 7.2,
    // 8.4).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ONCHAIN)]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap()
        .remove(0);
    assert_eq!(shown.endpoint_id.as_str(), LIGHTNING);
    w.rail.next(Behaviour::LoseAnswer);
    let first = wallet.pay_request(&request, naming(&shown)).await.outcome;
    assert!(matches!(first, Ok(PayOutcome::Pending { .. })), "{first:?}");

    let other = PayOptions::default()
        .with_list_app(shop.app_id())
        .with_endpoint(endpoint(ONCHAIN))
        .with_expected_payload_hash(hash(&single_use_payload(list_version(1, 1))))
        .with_expected_amount(shown.amount.clone());
    let refused = wallet
        .pay_request(&request, other)
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::PaymentInProgress)
        ),
        "{refused:?}"
    );
    wallet.resume_payments().await.unwrap();
    assert_eq!(paid_payload(&w, &wallet).await, "lno1reusable");
    let executions = w.rail.all_executions();
    assert_eq!(executions.len(), 1, "{executions:?}");
    assert!(executions.values().all(|n| *n == 1), "{executions:?}");
    assert_eq!(
        wallet.payments().await.unwrap()[0].endpoint_id.as_str(),
        LIGHTNING
    );
}

#[tokio::test]
async fn test_request_destination_public_endpoint_chosen_by_the_caller_paid() {
    // Bob publishes two endpoints and the method prefers Lightning. A payment to public
    // endpoints naming the on-chain one with its reviewed payload pays it, as before any
    // preview existed (Paykit spec 8.4).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ONCHAIN)]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish_endpoints(&w, &[(LIGHTNING, "lno1tips"), (ONCHAIN, "bc1qtips")]);
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let shown = wallet
        .request_destination_preview(&request, public())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lno1tips", "bc1qtips"]);
    let chosen = public()
        .with_list_app(shop.app_id())
        .with_endpoint(endpoint(ONCHAIN))
        .with_expected_payload_hash(hash("bc1qtips"));
    let outcome = wallet.pay_request(&request, chosen).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(&w, &wallet).await, "bc1qtips");
}

#[tokio::test]
async fn test_request_destination_public_endpoint_no_longer_payable_held() {
    // The method stops paying the public endpoint shown, and would pay bob's other one: the
    // payment naming it is refused as changed before any write, and a new preview shows the
    // other. With neither payable, what was shown is gone all the same: it is refused as
    // changed too, and the new preview says that nothing is payable. One the user picked
    // without a preview keeps the refusal of an endpoint the method doesn't pay (Paykit spec
    // 8.4).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ONCHAIN)]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish_endpoints(&w, &[(LIGHTNING, "lno1tips"), (ONCHAIN, "bc1qtips")]);
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let shown = wallet
        .request_destination_preview(&request, public())
        .await
        .unwrap()
        .remove(0);
    assert_eq!(shown.endpoint_id.as_str(), LIGHTNING);
    let named = naming(&shown).with_mode(public().mode);
    let mut picked = named.clone();
    picked.expected_amount = None;
    let applied = w.alice.dispatch().applied().len();

    w.rail.set_endpoint_identifiers(vec![endpoint(ONCHAIN)]);
    let result = wallet.pay_request(&request, named.clone()).await;
    assert!(result.public_failures.is_empty());
    let refused = result.outcome.unwrap_err();
    assert!(held_changed(&refused), "{refused:?}");
    nothing_written(&w, &wallet, &request, applied).await;
    let refused = wallet
        .pay_request(&request, picked)
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::UnsupportedEndpoint(_))),
        "{refused:?}"
    );
    nothing_written(&w, &wallet, &request, applied).await;

    w.rail
        .set_endpoint_identifiers(vec![endpoint("btc-lightning-bolt11")]);
    let refused = wallet
        .pay_request(&request, named)
        .await
        .outcome
        .unwrap_err();
    assert!(held_changed(&refused), "{refused:?}");
    let refused = wallet
        .request_destination_preview(&request, public())
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::UnsupportedEndpoint(_))),
        "{refused:?}"
    );
    nothing_written(&w, &wallet, &request, applied).await;

    w.rail.set_endpoint_identifiers(vec![endpoint(ONCHAIN)]);
    let again = only_shown(&mut wallet, &request, public()).await;
    assert_eq!(again.payload.as_str(), "bc1qtips");
    let named = naming(&again).with_mode(public().mode);
    let outcome = wallet.pay_request(&request, named).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(&w, &wallet).await, "bc1qtips");
}

#[tokio::test]
async fn test_request_destination_shown_held_once_the_method_pays_nothing_offered() {
    // The method stops paying the one destination shown, of bob's list, then of a request's
    // own endpoints, and pays nothing else offered: the payment naming it is refused as
    // changed before any write, as when another took its place. One naming nothing is refused
    // for the endpoint (Paykit spec 8.4).
    let w = World::new();
    w.rail.set_endpoint_identifiers(vec![endpoint(LIGHTNING)]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let wallets = [wallet.app_id()];
    list_of(
        &w,
        &mut shop,
        &wallets,
        list_version(1, 1),
        LIGHTNING,
        "lno1shop",
    )
    .await;
    let listed = any_list_request(&w, &mut shop, &mut wallet).await;
    let mut own = draft("1", w.clock.now_ms());
    own.destination = RequestDestination::Endpoints(BTreeMap::from([(
        endpoint(LIGHTNING),
        PaymentEndpointPayload::new("lno1request").unwrap(),
    )]));
    let own = request_from(&mut shop, w.alice_id(), own).await;
    wallet.receive(None).await.unwrap();
    for request in [listed, own] {
        w.rail.set_endpoint_identifiers(vec![endpoint(LIGHTNING)]);
        let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
        let applied = w.alice.dispatch().applied().len();
        w.rail.set_endpoint_identifiers(vec![endpoint(ONCHAIN)]);
        let refused = wallet
            .pay_request(&request, naming(&shown))
            .await
            .outcome
            .unwrap_err();
        assert!(held_changed(&refused), "{refused:?}");
        let refused = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::UnsupportedEndpoint(_))),
            "{refused:?}"
        );
        nothing_written(&w, &wallet, &request, applied).await;
    }
}

#[tokio::test]
async fn test_request_destination_public_payload_replaced_or_withdrawn_refused() {
    // The public endpoint shown is replaced, then withdrawn: the payment naming it is refused
    // under the public endpoints' rule each time, before any write (Paykit spec 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish_endpoints(&w, &[(LIGHTNING, "lno1tips")]);
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &request, public()).await;
    let named = public()
        .with_list_app(shown.app_id)
        .with_endpoint(shown.endpoint_id.clone())
        .with_expected_payload_hash(shown.payload_hash);
    let applied = w.alice.dispatch().applied().len();

    w.clock.advance_ms(1);
    publish_endpoints(&w, &[(LIGHTNING, "lno1replaced")]);
    let refused = wallet
        .pay_request(&request, named.clone())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::HeldForUser(
                HeldForUserReason::PublicEndpointChanged
            ))
        ),
        "{refused:?}"
    );
    nothing_written(&w, &wallet, &request, applied).await;

    w.clock.advance_ms(1);
    publish_endpoints(&w, &[(ONCHAIN, "bc1qtips")]);
    let refused = wallet
        .pay_request(&request, named)
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
        "{refused:?}"
    );
    nothing_written(&w, &wallet, &request, applied).await;
}

#[tokio::test]
async fn test_request_destination_preview_after_a_failure_later_paid_asks_no_method() {
    // The method reported an attempt failed, then that it was paid after all. The preview
    // answers from what is kept: it asks the method nothing and writes nothing; the payment
    // learns it was paid (Paykit spec 7.2, 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let first = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(first, PayOutcome::Pending { .. }), "{first:?}");
    let attempt = first.attempt_id();
    w.rail.settle(&attempt, false);
    let failed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(failed.as_slice(), [PayOutcome::Failed { .. }]),
        "{failed:?}"
    );
    w.rail.complete_after_failure(&attempt);
    let lookups = w.rail.lookups_asked(&attempt);
    let pay_calls = w.rail.all_pay_calls();
    let before = kept(&wallet).await;

    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.payload.as_str(), "lnbc1invoice");
    assert_eq!(kept(&wallet).await, before);
    assert_eq!(w.rail.lookups_asked(&attempt), lookups);
    assert_eq!(w.rail.all_pay_calls(), pay_calls);

    let refused = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_pay_calls(), pay_calls);
}

#[tokio::test]
async fn test_request_destination_preview_of_an_attempt_its_gone_claim_held_asks_no_method() {
    // The user marked an attempt failed, the Dispatch no longer keeps its claim, and the
    // method now has it paid. The preview asks the method nothing about it and writes
    // nothing: it shows that the claim gone may have held a payment, and with that confirmed
    // the destination. The payment asks, and learns it was paid (Paykit spec 7.1, 7.2, 8.1).
    const DAY_MS: u64 = pubky_dispatch_core::records::DAY_MS;
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let sent = crate::paid_after_failure::undated();
    let (request, attempt) =
        crate::paid_after_failure::handed_off_with(&w, &mut wallet, &mut shop, sent).await;
    crate::paid_after_failure::user_resolved_failed(&mut wallet, attempt).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    // Renewed halfway, so the certificates are still current once the claim is gone.
    let start = w.clock.now_ms();
    w.clock.set_ms(start + 200 * DAY_MS);
    crate::paid_after_failure::renew_all(&w, &mut [("wallet", &mut wallet)], &mut shop).await;
    w.clock
        .set_ms(start + pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS + DAY_MS);
    let gone = wallet.app_mut().read_claim(&obligation).await.unwrap();
    assert!(gone.is_none());
    w.rail.settle(&attempt, true);
    let lookups = w.rail.lookups_asked(&attempt);
    let before = kept(&wallet).await;

    let refused = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap_err();
    let doubt = doubt_of(&refused);
    assert!(doubt.claim_deleted_by_age, "{doubt:?}");
    let over = PayOptions::default().with_may_be_paid_confirmed(doubt);
    let shown = only_shown(&mut wallet, &request, over).await;
    assert_eq!(shown.payload.as_str(), "lnbc1invoice");
    assert_eq!(w.rail.lookups_asked(&attempt), lookups);
    assert_eq!(kept(&wallet).await, before);

    let refused = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_request_destination_name_matching_nothing_answers_as_unnamed() {
    // No list is held: a payment naming a destination answers as one naming nothing, which
    // waits for the payee's list, asked for once (Paykit spec 8.4, No usable list).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let sent = w.bob.dispatch().entries_from(&w.alice_id());
    let named = PayOptions::default()
        .with_list_app(shop.app_id())
        .with_endpoint(endpoint(LIGHTNING))
        .with_expected_payload_hash(hash("lno1shop"))
        .with_expected_amount(btc("1"));
    let refused = wallet
        .pay_request(&request, named)
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refused:?}"
    );
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent + 1);
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_request_destination_outstanding_list_request_reads_nothing_more() {
    // A preview asked bob for a list; his answer is outstanding and the copy of the deny list
    // grows old. A preview within the day sends nothing and reads no list, keeping nothing
    // (Paykit spec 8.1, "Showing the destination"; 8.4, No usable list).
    let w = World::new();
    let (mut wallet, mut shop) = contacts_wallet_unlisted(&w).await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let waits = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(waits.refusal(), Some(Refusal::WaitingForList { .. })),
        "{waits:?}"
    );
    wallet.flush().await.unwrap();
    let sent = w.bob.dispatch().entries_from(&w.alice_id());

    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    let before = w.router.log().len();
    let stored = kept(&wallet).await;
    let waits = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(waits.refusal(), Some(Refusal::WaitingForList { .. })),
        "{waits:?}"
    );
    assert_eq!(list_reads(&w, before), 0);
    assert_eq!(kept(&wallet).await, stored);
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_request_destination_blocked_with_a_list_request_outstanding_refused() {
    // Alice asked bob for a list, then blocked him. The preview says so as the payment does,
    // from the copy of the deny list held, also once that is old: it reads no list, sends
    // nothing and keeps nothing (Paykit spec 8.1; 8.4, No usable list).
    let w = World::new();
    let (mut wallet, mut shop) = contacts_wallet_unlisted(&w).await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let waits = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(waits.refusal(), Some(Refusal::WaitingForList { .. })),
        "{waits:?}"
    );
    wallet.flush().await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let sent = w.bob.dispatch().entries_from(&w.alice_id());
    for wait in [0, paykit_sdk::LISTS_REFRESH_MS] {
        w.clock.advance_ms(wait);
        let before = w.router.log().len();
        let stored = kept(&wallet).await;
        let refused = wallet
            .request_destination_preview(&request, PayOptions::default())
            .await
            .unwrap_err();
        assert!(held_blocked(&refused), "{refused:?}");
        assert_eq!(list_reads(&w, before), 0);
        assert_eq!(kept(&wallet).await, stored);
        let refused = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap_err();
        assert!(held_blocked(&refused), "{refused:?}");
    }
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(w.rail.all_executions().is_empty());
}

/// The transfer a refusal by the transfer check shows the user.
pub(crate) fn quote_of(refused: &PaykitError) -> paykit_sdk::TransferQuote {
    match refused.refusal() {
        Some(Refusal::Transfer { quote, .. }) => (**quote).clone(),
        _ => panic!("not a transfer refusal: {refused:?}"),
    }
}

/// The doubt a refusal for a possible earlier payment shows the user.
fn doubt_of(refused: &PaykitError) -> paykit_sdk::PaymentDoubt {
    match refused.refusal() {
        Some(Refusal::MayBePaid {
            doubt: Some(doubt), ..
        }) => (**doubt).clone(),
        _ => panic!("not a doubt to confirm: {refused:?}"),
    }
}

#[tokio::test]
async fn test_request_destination_preview_shows_a_transfer_to_confirm() {
    // The request asks 1 btc; the method's invoice fixes the transfer at 3. The preview shows
    // the 3 with that transfer to confirm: the payment is refused with it until the user
    // confirms it, and then moves the 3 (Paykit spec 7.2 step 1, 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut asked = draft("1", w.clock.now_ms());
    asked.destination = RequestDestination::Endpoints(BTreeMap::from([(
        endpoint("btc-lightning-bolt11"),
        PaymentEndpointPayload::new("lnbc1?amount=3").unwrap(),
    )]));
    let request = request_from(&mut shop, w.alice_id(), asked).await;
    wallet.receive(None).await.unwrap();
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.amount, btc("3"));
    let quote = quote_of(&confirmation_of(&shown));
    let refused = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(quote_of(&refused), quote);
    let outcome = wallet
        .pay_request(&request, confirming(&shown))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(
        w.rail.paid_amount(&outcome.attempt_id()),
        Some(shown.amount)
    );
}

#[tokio::test]
async fn test_request_destination_preview_drops_a_transfer_the_method_took_back() {
    // The method first gives 3 for the 1 btc asked, then 1: the preview shows the 1 with no
    // transfer to confirm, and the payment naming it moves the 1 (Paykit spec 7.2 step 1, 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail
        .next_transfer_amounts(vec![Some(btc("3")), Some(btc("1"))]);
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.amount, btc("1"));
    assert_eq!(shown.confirmations, []);
    let outcome = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap();
    assert_eq!(
        w.rail.paid_amount(&outcome.attempt_id()),
        Some(shown.amount)
    );
}

#[tokio::test]
async fn test_request_destination_unknown_transfer_never_shown() {
    // The method can't say what the invoice transfers: there is no amount to show, so the
    // preview is refused as the payment is, and a payment naming any amount is held as
    // changed, also where the user confirms that transfer (Paykit spec 7.2 step 1, 8.1).
    let w = World::new();
    w.rail.set_transfer_amount(None);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let applied = w.alice.dispatch().applied().len();
    let refused = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap_err();
    let quote = quote_of(&refused);
    assert_eq!(quote.transfer.amount, None);
    let named = PayOptions::default()
        .with_list_app(shop.app_id())
        .with_endpoint(endpoint("btc-lightning-bolt11"))
        .with_expected_payload_hash(hash("lnbc1invoice"))
        .with_expected_amount(btc("1"))
        .with_transfer_confirmed(quote);
    let refused = wallet
        .pay_request(&request, named)
        .await
        .outcome
        .unwrap_err();
    assert!(held_changed(&refused), "{refused:?}");
    nothing_written(&w, &wallet, &request, applied).await;
}

#[tokio::test]
async fn test_request_destination_preview_of_a_removed_app_refused() {
    // Bob removes the shop, whose request carries its own endpoint: the preview refuses the
    // endpoint as the payment does, before any write (Paykit spec 4, 7.2, 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let shop_id = shop.app_id();
    let now = w.clock.now_ms();
    w.bob
        .next_doc(|body| {
            body.apps.retain(|a| a.app_id != shop_id);
            body.removed.push(pubky_dispatch_core::records::RemovedApp {
                app_id: shop_id,
                distrust_from: now,
            });
        })
        .unwrap();
    w.clock.advance_ms(1000);
    let applied = w.alice.dispatch().applied().len();
    let refused = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Destination(_))),
        "{refused:?}"
    );
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Destination(_))),
        "{refused:?}"
    );
    nothing_written(&w, &wallet, &request, applied).await;
}

#[tokio::test]
async fn test_request_destination_preview_holds_for_a_known_doubt() {
    // An attempt orphaned and resolved `unknown`: the request may be paid. The preview holds
    // for the doubt the payment holds for, and both pass once the user confirms it (Paykit
    // spec 7.1, 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("the payment is in flight");
    };
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let orphan_after_s = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt_id.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Unknown,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        RequestStatus::MayBePaid
    );
    let pay_calls = w.rail.all_pay_calls();
    let held = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap_err();
    let doubt = doubt_of(&held);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(doubt_of(&refused), doubt);
    let confirmed = PayOptions::default().with_may_be_paid_confirmed(doubt);
    let shown = only_shown(&mut wallet, &request, confirmed.clone()).await;
    assert_eq!(shown.payload.as_str(), "lnbc1invoice");
    assert_eq!(w.rail.all_pay_calls(), pay_calls);
}

#[tokio::test]
async fn test_request_destination_preview_refuses_a_short_orphan_window() {
    // An orphan window below the method's floor: the preview refuses it as the payment does,
    // before showing anything (Dispatch spec 10.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let floor = paykit_sdk::orphan_floor_s(&paykit_sdk::Rail::declaration(&*w.rail));
    let short = PayOptions::default().with_orphan_after_s(floor - 1);
    let applied = w.alice.dispatch().applied().len();
    let previewed = wallet
        .request_destination_preview(&request, short.clone())
        .await
        .unwrap_err();
    let paid = wallet
        .pay_request(&request, short)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(previewed.to_string(), paid.to_string());
    nothing_written(&w, &wallet, &request, applied).await;
    let shown = only_shown(
        &mut wallet,
        &request,
        PayOptions::default().with_orphan_after_s(floor),
    )
    .await;
    assert_eq!(shown.payload.as_str(), "lnbc1invoice");
}

#[tokio::test]
async fn test_request_destination_replaced_payload_held_before_the_method_is_asked() {
    // Bob replaces his list's payload under the shown identifier, and the method would
    // transfer another amount to the new one: the payment naming the old payload is held as
    // changed, not refused for a transfer the user never saw (Paykit spec 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 1),
        "lno1first",
    )
    .await;
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 2),
        "lno1second",
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.rail.set_transfer_amount(Some(btc("2")));
    let applied = w.alice.dispatch().applied().len();
    let refused = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap_err();
    assert!(held_changed(&refused), "{refused:?}");
    nothing_written(&w, &wallet, &request, applied).await;
}

#[tokio::test]
async fn test_request_destination_name_offered_nothing_asks_nothing() {
    // Bob's shop's list pays the request. A payment naming an app that offers nothing, as
    // one whose list was used up or never sent, is held as changed: it asks no app for a
    // list and keeps nothing, also while bob is blocked (Paykit spec 8.4).
    let w = World::new();
    let (mut wallet, _shop, request) = contacts_wallet(&w).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    let named = naming(&shown).with_list_app(wallet.app_id());
    for blocked in [false, true] {
        let mut options = named.clone();
        if blocked {
            wallet.block(&w.bob_id()).await.unwrap();
            let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
            options = options.with_blocked_confirmed(blocked_payment(&confirmation_of(&shown)));
        }
        wallet.flush().await.unwrap();
        let sent = w.bob.dispatch().entries_from(&w.alice_id());
        let applied = w.alice.dispatch().applied().len();
        let before = kept(&wallet).await;
        let refused = wallet
            .pay_request(&request, options)
            .await
            .outcome
            .unwrap_err();
        assert!(held_changed(&refused), "{refused:?}");
        assert_eq!(changed(&before, &kept(&wallet).await), Vec::<String>::new());
        wallet.flush().await.unwrap();
        assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);
        unpaid(&w, &wallet, applied).await;
    }
}

/// The payment with `options` is held as changed: it keeps nothing, asks for no list and
/// pays nothing.
async fn changed_and_unwritten(
    w: &World,
    wallet: &mut Paykit,
    request: &RequestRef,
    options: PayOptions,
) {
    wallet.flush().await.unwrap();
    let sent = w.bob.dispatch().entries_from(&w.alice_id());
    let applied = w.alice.dispatch().applied().len();
    let before = kept(wallet).await;
    let refused = wallet
        .pay_request(request, options)
        .await
        .outcome
        .unwrap_err();
    assert!(held_changed(&refused), "{refused:?}");
    assert_eq!(changed(&before, &kept(wallet).await), Vec::<String>::new());
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);
    nothing_written(w, wallet, request, applied).await;
}

/// A request from bob's shop for 10 usd that any current list of his pays, with a rate for
/// btc, received by `wallet`.
async fn priced_list_request(w: &World, shop: &mut Paykit, wallet: &mut Paykit) -> RequestRef {
    let mut draft = crate::conversion::priced(w.clock.now_ms(), &[], &[("btc", "0.0000123456")]);
    draft.destination = RequestDestination::Any;
    let request = request_from(shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    request
}

#[tokio::test]
async fn test_request_destination_priced_endpoint_replaced_by_a_plain_one_held() {
    // The user confirms the rate of the endpoint shown, then bob's list offers one of the
    // requested asset instead. The confirmation was for the old one: the payment is held as
    // changed, not refused for an endpoint no rate prices (Paykit spec 7.2 step 1, 8.4).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ACCOUNT)]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let wallets = [wallet.app_id()];
    let version = |n| list_version(1, n);
    list_of(&w, &mut shop, &wallets, version(1), LIGHTNING, "lno1shop").await;
    let request = priced_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.endpoint_id.as_str(), LIGHTNING);
    let quote = crate::conversion::priced_of(&confirmation_of(&shown));
    list_of(&w, &mut shop, &wallets, version(2), ACCOUNT, "acct-1").await;
    wallet.receive(None).await.unwrap();
    changed_and_unwritten(&w, &mut wallet, &request, confirming(&shown)).await;

    // Shown again, the new one needs no confirmation and is paid. With the old confirmation
    // still given, it is refused for that, not as changed: it is the one offered.
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.endpoint_id.as_str(), ACCOUNT);
    assert_eq!(shown.confirmations, []);
    let refused = wallet
        .pay_request(&request, naming(&shown).with_rate_authorized(quote))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::UnsupportedEndpoint(_))),
        "{refused:?}"
    );
    let outcome = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(&w, &wallet).await, "acct-1");
}

#[tokio::test]
async fn test_request_destination_replacement_needing_a_confirmation_held() {
    // Bob's list drops the endpoint shown for another identifier, which needs its rate or
    // its transfer confirmed, or which the method can't judge: the payment naming the old
    // one is held as changed, never refused for what the user wasn't shown (Paykit spec 8.4).
    let w = World::new();
    w.rail.set_endpoint_identifiers(vec![
        endpoint(LIGHTNING),
        endpoint(ONCHAIN),
        endpoint(ACCOUNT),
    ]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let wallets = [wallet.app_id()];
    let version = |n| list_version(1, n);
    list_of(&w, &mut shop, &wallets, version(1), ACCOUNT, "acct-1").await;
    let priced = priced_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &priced, PayOptions::default()).await;
    assert_eq!(shown.endpoint_id.as_str(), ACCOUNT);
    list_of(&w, &mut shop, &wallets, version(2), LIGHTNING, "lno1shop").await;
    wallet.receive(None).await.unwrap();
    changed_and_unwritten(&w, &mut wallet, &priced, naming(&shown)).await;

    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    w.rail.set_transfer_amount(Some(btc("3")));
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.endpoint_id.as_str(), LIGHTNING);
    list_of(&w, &mut shop, &wallets, version(3), ONCHAIN, "bc1qshop").await;
    wallet.receive(None).await.unwrap();
    let named = confirming(&shown);
    changed_and_unwritten(&w, &mut wallet, &request, named.clone()).await;

    w.rail
        .set_selection(|_, _| Err(RailError::Unavailable("offline".into())));
    changed_and_unwritten(&w, &mut wallet, &request, named).await;
}

#[tokio::test]
async fn test_request_destination_own_endpoint_named_under_another_app_held() {
    // The request's own endpoint is its sender's. Named under another app, with a transfer
    // of another amount, the payment is held as changed, not refused for that transfer, also
    // with the transfer confirmed (Paykit spec 8.4).
    let w = World::new();
    w.rail.set_transfer_amount(Some(btc("3")));
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    let quote = quote_of(&confirmation_of(&shown));
    let named = PayOptions::default()
        .with_list_app(wallet.app_id())
        .with_endpoint(endpoint("btc-lightning-bolt11"))
        .with_expected_payload_hash(hash("lnbc1invoice"))
        .with_expected_amount(btc("3"));
    changed_and_unwritten(&w, &mut wallet, &request, named.clone()).await;
    let named = named.with_transfer_confirmed(quote);
    changed_and_unwritten(&w, &mut wallet, &request, named).await;
}

#[tokio::test]
async fn test_request_destination_paused_list_named_held() {
    // The list of the endpoint shown is seen divergent, and another app of bob's still
    // offers one: the payment naming the paused one is held as changed, not for the paused
    // record, and asks for no list (Paykit spec 6, 8.4).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ONCHAIN)]);
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut shop = w.shop().await;
    let mut seller = w
        .join(
            &w.bob,
            "seller-wallet",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    seller.app_mut().invite(&w.alice_id()).await.unwrap();
    let wallets = [wallet.app_id()];
    lightning_list(&w, &mut shop, &wallets, list_version(1, 1), "lno1shop").await;
    crate::destinations::list_from(
        &w,
        "seller-wallet",
        wallet.app_id(),
        list_version(1, 2),
        ONCHAIN,
        "bc1qwallet",
    );
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lno1shop", "bc1qwallet"]);
    let record = crate::divergent::list_record(&w, &wallet, &shop);
    crate::divergent::set_divergent(&base, &wallet, &record, true);
    let current = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(current.app_id, seller.app_id());
    changed_and_unwritten(&w, &mut wallet, &request, naming(&shown[0])).await;
}

#[tokio::test]
async fn test_request_destination_another_amount_than_shown_held() {
    // The user is shown and confirms a transfer of 1 for a request of 3. The method then
    // quotes the 3 asked, which an unnamed payment pays without a question, another amount, or
    // none it can say: the payment naming what was shown is held as changed each time, to the
    // request's own endpoint and to a public one (Paykit spec 7.2 step 1, 8.1).
    for to_public in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let mut asked = draft("3", w.clock.now_ms());
        let mut options = PayOptions::default();
        if to_public {
            shop.app_mut().invite(&w.alice_id()).await.unwrap();
            publish_endpoints(&w, &[(LIGHTNING, "lno1tips")]);
            asked.destination = RequestDestination::Any;
            options = public();
        }
        let request = request_from(&mut shop, w.alice_id(), asked).await;
        wallet.receive(None).await.unwrap();
        w.rail.set_transfer_amount(Some(btc("1")));
        let shown = only_shown(&mut wallet, &request, options.clone()).await;
        assert_eq!(shown.amount, btc("1"));
        quote_of(&confirmation_of(&shown));
        let named = confirming(&shown).with_mode(options.mode);
        for quoted in [Some(btc("3")), Some(btc("2")), None] {
            w.rail.set_transfer_amount(quoted);
            changed_and_unwritten(&w, &mut wallet, &request, named.clone()).await;
        }
        w.rail.set_transfer_amount(Some(btc("1")));
        let outcome = wallet.pay_request(&request, named).await.outcome.unwrap();
        assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    }
}

#[tokio::test]
async fn test_request_destination_amount_changed_before_the_handoff_not_paid() {
    // The method quotes the amount shown while the payment is planned and the amount asked
    // when it is read again before the handoff: the attempt fails and nothing is paid
    // (Paykit spec 7.2 step 1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.set_transfer_amount(Some(btc("1")));
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    w.rail.set_transfer_amount(Some(btc("3")));
    w.rail.next_transfer_amounts(vec![Some(btc("1"))]);
    let refused = wallet
        .pay_request(&request, confirming(&shown))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::AttemptFailed(why))
            if matches!(**why, Refusal::Transfer { .. })),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_request_destination_priced_amount_decided_by_its_rate_first() {
    // The request's signed rate fixes the amount shown. Without the rate authorized the
    // payment naming it asks for the rate, not for a new preview; with it, that amount is
    // paid, and another amount named beside it is held as changed (Paykit spec 7.2 step 1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    lightning_list(
        &w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 1),
        "lno1shop",
    )
    .await;
    let request = priced_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    let quote = crate::conversion::priced_of(&confirmation_of(&shown));
    assert_eq!(shown.amount, quote.amount);
    let refused = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(crate::conversion::priced_of(&refused), quote);
    let named = confirming(&shown);
    let other = named.clone().with_expected_amount(btc("1"));
    changed_and_unwritten(&w, &mut wallet, &request, other).await;
    let outcome = wallet.pay_request(&request, named).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(
        w.rail.paid_amount(&outcome.attempt_id()),
        Some(shown.amount)
    );
}

#[tokio::test]
async fn test_request_destination_same_endpoint_with_an_old_rate_not_reported_changed() {
    // The account named fixes a transfer of 12 usd for the 10 asked, which the user was shown
    // and confirmed. With the rate of an earlier endpoint still given, the payment is refused
    // for that rate, not as changed: the account is the one offered (Paykit spec 8.4).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ACCOUNT)]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let wallets = [wallet.app_id()];
    let version = |n| list_version(1, n);
    list_of(&w, &mut shop, &wallets, version(1), LIGHTNING, "lno1shop").await;
    let request = priced_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    let rate = crate::conversion::priced_of(&confirmation_of(&shown));
    list_of(
        &w,
        &mut shop,
        &wallets,
        version(2),
        ACCOUNT,
        "acct-1?amount=12",
    )
    .await;
    wallet.receive(None).await.unwrap();
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    quote_of(&confirmation_of(&shown));
    let named = confirming(&shown);
    let refused = wallet
        .pay_request(&request, named.clone().with_rate_authorized(rate))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::UnsupportedEndpoint(_))),
        "{refused:?}"
    );
    let outcome = wallet.pay_request(&request, named).await.outcome.unwrap();
    assert_eq!(
        w.rail.paid_amount(&outcome.attempt_id()),
        Some(shown.amount)
    );
}

#[tokio::test]
async fn test_request_destination_preview_holds_for_a_kept_pending_attempt() {
    // A payment learned that the method still reported an attempt marked failed as pending,
    // and kept that. With the method's history and answer gone, the preview holds for the
    // same doubt the payment does, asking the method nothing (Paykit spec 7.1, 8.1).
    let w = World::new();
    let (mut wallet, request, attempt) = crate::doubtful_retry::failed_while_pending(&w).await;
    let pay = PayOptions::default;
    let learned = wallet.pay_request(&request, pay()).await.outcome;
    let doubt = crate::doubtful_retry::pending_doubt(learned, attempt);
    w.rail.forget_history(&attempt);
    w.rail.forget_handoff_answer(&attempt);
    let lookups = w.rail.lookups_asked(&attempt);
    let before = kept(&wallet).await;
    let held = wallet
        .request_destination_preview(&request, pay())
        .await
        .unwrap_err();
    assert_eq!(doubt_of(&held), doubt);
    assert_eq!(w.rail.lookups_asked(&attempt), lookups);
    assert_eq!(kept(&wallet).await, before);
    let held = wallet.pay_request(&request, pay()).await.outcome;
    assert_eq!(
        crate::doubtful_retry::pending_doubt(held, attempt),
        doubt.clone()
    );
    let confirmed = pay().with_may_be_paid_confirmed(doubt);
    let shown = only_shown(&mut wallet, &request, confirmed).await;
    assert_eq!(shown.payload.as_str(), "lnbc1invoice");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_request_destination_unnamed_payment_takes_the_first_without_confirmation() {
    // The method prefers Lightning, which needs its rate confirmed, to the account, which needs
    // nothing. The preview lists both in that order, and a payment naming nothing pays the
    // account: the first that needs no confirmation (Paykit spec 8.1).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ACCOUNT)]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let offered = [(LIGHTNING, "lno1shop"), (ACCOUNT, "acct-1")];
    let wallets = [wallet.app_id()];
    list_with(&w, &mut shop, &wallets, list_version(1, 1), &offered).await;
    let request = priced_list_request(&w, &mut shop, &mut wallet).await;
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
    assert_eq!(payloads(&shown), ["lno1shop", "acct-1"]);
    let rate = crate::conversion::priced_of(&confirmation_of(&shown[0]));
    assert_eq!(shown[0].amount, rate.amount);
    assert_eq!(shown[1].amount, crate::conversion::usd("10"));
    assert_eq!(shown[1].confirmations, []);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(&w, &wallet).await, "acct-1");
}

#[tokio::test]
async fn test_request_destination_priced_with_another_transfer_never_listed() {
    // The Lightning invoice fixes a transfer the rate doesn't give, which no confirmation lets
    // the payment make: the preview lists the account alone, and with no other endpoint it is
    // refused as the payment is (Paykit spec 7.2 step 1, 8.1).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ACCOUNT)]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let wallets = [wallet.app_id()];
    let fixed = (LIGHTNING, "lno1shop?amount=3");
    let offered = [fixed, (ACCOUNT, "acct-1")];
    list_with(&w, &mut shop, &wallets, list_version(1, 1), &offered).await;
    let request = priced_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.payload.as_str(), "acct-1");

    list_with(&w, &mut shop, &wallets, list_version(1, 2), &[fixed]).await;
    wallet.receive(None).await.unwrap();
    let previewed = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap_err();
    let rate = crate::conversion::priced_of(&previewed);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(crate::conversion::priced_of(&refused), rate);
    let authorized = PayOptions::default().with_rate_authorized(rate);
    let refused = wallet
        .pay_request(&request, authorized.clone())
        .await
        .outcome
        .unwrap_err();
    let confirmed = authorized.with_transfer_confirmed(quote_of(&refused));
    let refused = wallet
        .pay_request(&request, confirmed)
        .await
        .outcome
        .unwrap_err();
    assert_eq!(quote_of(&refused).transfer.amount, Some(btc("3")));
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_request_destination_paid_only_with_every_listed_confirmation() {
    // Bob is blocked and his Lightning endpoint is priced by a rate; his account fixes another
    // transfer than the 10 usd asked. Each is listed with its rate or transfer and its own
    // block. The payment naming one is refused with whichever is missing, writing nothing, and
    // paid with exactly those listed. The preview itself keeps no payment state (Paykit spec 7.2
    // step 1, 8.1).
    for (at, payload) in [(0, "lno1shop"), (1, "acct-1?amount=12")] {
        let w = World::new();
        w.rail
            .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ACCOUNT)]);
        let (mut wallet, mut shop, _request) = contacts_wallet(&w).await;
        let offered = [(LIGHTNING, "lno1shop"), (ACCOUNT, "acct-1?amount=12")];
        let wallets = [wallet.app_id()];
        list_with(&w, &mut shop, &wallets, list_version(1, 2), &offered).await;
        let request = priced_list_request(&w, &mut shop, &mut wallet).await;
        wallet.block(&w.bob_id()).await.unwrap();
        let before = kept(&wallet).await;
        let mut listed = wallet
            .request_destination_preview(&request, PayOptions::default())
            .await
            .unwrap();
        kept_by_preview(&changed(&before, &kept(&wallet).await), false);
        assert_eq!(payloads(&listed), ["lno1shop", "acct-1?amount=12"]);
        let shown = listed.remove(at);
        let [own, block] = shown.confirmations.as_slice() else {
            panic!("{:?}", shown.confirmations);
        };
        assert_eq!(matches!(own, Refusal::PricedByRate { .. }), at == 0);
        assert_eq!(matches!(own, Refusal::Transfer { .. }), at == 1);
        let payment = blocked_payment(&block.clone().into());
        assert_eq!(payment.amount, shown.amount);

        for missing in [own, block] {
            let mut without = shown.clone();
            without.confirmations.retain(|needed| needed != missing);
            let applied = w.alice.dispatch().applied().len();
            let refused = wallet
                .pay_request(&request, confirming(&without))
                .await
                .outcome
                .unwrap_err();
            assert_eq!(refused.refusal(), Some(missing));
            unpaid(&w, &wallet, applied).await;
        }
        let outcome = wallet
            .pay_request(&request, confirming(&shown))
            .await
            .outcome
            .unwrap();
        assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
        assert_eq!(paid_payload(&w, &wallet).await, payload);
        assert_eq!(
            w.rail.paid_amount(&outcome.attempt_id()),
            Some(shown.amount)
        );
    }
}

#[tokio::test]
async fn test_request_destination_rate_changed_since_shown_held() {
    // The amount the rate gives changes between the preview and Pay, here with the smallest
    // unit the method transfers. The payment naming what was shown, with the rate confirmed for
    // it, is held as changed before any write; a new preview shows the new amount, which its
    // payment pays (Paykit spec 7.2 step 1, 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let wallets = [wallet.app_id()];
    lightning_list(&w, &mut shop, &wallets, list_version(1, 1), "lno1shop").await;
    let request = priced_list_request(&w, &mut shop, &mut wallet).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    w.rail.set_fraction_digits(endpoint(LIGHTNING), Some(7));
    changed_and_unwritten(&w, &mut wallet, &request, confirming(&shown)).await;

    let again = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_ne!(again.amount, shown.amount);
    let outcome = wallet
        .pay_request(&request, confirming(&again))
        .await
        .outcome
        .unwrap();
    assert_eq!(
        w.rail.paid_amount(&outcome.attempt_id()),
        Some(again.amount)
    );
}

#[tokio::test]
async fn test_request_destination_with_another_ones_rate_asks_for_its_own() {
    // A rate prices both endpoints. The payment names one with the rate confirmed for the
    // other: nothing about the one named changed, so it is refused with its own rate, still
    // to confirm, and paid with that (Paykit spec 7.2 step 1, 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let wallets = [wallet.app_id()];
    let offered = [(LIGHTNING, "lno1shop"), (ONCHAIN, "bc1qshop")];
    list_with(&w, &mut shop, &wallets, list_version(1, 1), &offered).await;
    let request = priced_list_request(&w, &mut shop, &mut wallet).await;
    let listed = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
    let [named, other] = listed.as_slice() else {
        panic!("{listed:?}");
    };
    let others = crate::conversion::priced_of(&confirmation_of(other));
    let applied = w.alice.dispatch().applied().len();
    let refused = wallet
        .pay_request(&request, naming(named).with_rate_authorized(others))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&named.confirmations[0]));
    unpaid(&w, &wallet, applied).await;
    let outcome = wallet
        .pay_request(&request, confirming(named))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_request_destination_preview_refuses_a_decided_choice() {
    // A preview lists every destination with what each needs confirmed: options confirming a
    // rate, a transfer or a blocked payee are the caller's mistake, and write nothing (Paykit
    // spec 8.1).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ACCOUNT)]);
    let (mut wallet, mut shop, _request) = contacts_wallet(&w).await;
    let offered = [(LIGHTNING, "lno1shop"), (ACCOUNT, "acct-1?amount=12")];
    let wallets = [wallet.app_id()];
    list_with(&w, &mut shop, &wallets, list_version(1, 2), &offered).await;
    let request = priced_list_request(&w, &mut shop, &mut wallet).await;
    wallet.block(&w.bob_id()).await.unwrap();
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
    let [Refusal::PricedByRate { payment: rate }, Refusal::Blocked { payment: block }] =
        shown[0].confirmations.as_slice()
    else {
        panic!("{:?}", shown[0].confirmations);
    };
    let [Refusal::Transfer { quote, .. }, _] = shown[1].confirmations.as_slice() else {
        panic!("{:?}", shown[1].confirmations);
    };
    let applied = w.alice.dispatch().applied().len();
    for options in [
        PayOptions::default().with_rate_authorized((**rate).clone()),
        PayOptions::default().with_transfer_confirmed((**quote).clone()),
        PayOptions::default().with_blocked_confirmed((**block).clone()),
    ] {
        let refused = wallet
            .request_destination_preview(&request, options)
            .await
            .unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::Usage(_))),
            "{refused:?}"
        );
        unpaid(&w, &wallet, applied).await;
    }
}

/// Bob's app `app` sends alice's `wallet` a list offering `payload` under `id` until
/// `expires_at`.
pub(crate) fn list_until(
    w: &World,
    app: &str,
    wallet: [u8; 16],
    id: &str,
    payload: &str,
    expires_at: u64,
) {
    let offered = ListEndpoint {
        payload: PaymentEndpointPayload::new(payload).unwrap(),
        single_use: false,
    };
    let body = paykit_lib::bodies::PrivatePaymentList {
        version: list_version(1, 1),
        payment_endpoints: BTreeMap::from([(endpoint(id), offered)]),
        expires_at,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.bob,
        app,
        &w.alice,
        &[wallet],
        "paykit.private_payment_list",
        Vec::new(),
        body,
    );
}

/// Bob's shop and his other app, `seller-wallet`.
pub(crate) async fn two_apps(w: &World) -> (Paykit, Paykit) {
    let shop = w.shop().await;
    let scopes = paykit_sdk::AppScopes::new().request().build().unwrap();
    (shop, w.join(&w.bob, "seller-wallet", scopes).await)
}

/// Alice's wallet with a request that a list of either of bob's apps pays: the shop's, which
/// the method prefers, and the other's, which expires in a minute. Bob's Dispatch alone
/// knows that he removed the shop, and its answer comes while the method selects, which
/// takes `select_ms`.
pub(crate) async fn shop_removed_while_selecting(
    w: &World,
    select_ms: u64,
) -> (Paykit, RequestRef) {
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let (mut shop, mut seller) = two_apps(w).await;
    seller.app_mut().invite(&w.alice_id()).await.unwrap();
    // The copy of bob's identity.json the wallet read is too old to use.
    let later = w.clock.now_ms() + 11 * 60_000;
    list_until(w, "shop", app_id, LIGHTNING, "lno1shop", later + 3_600_000);
    list_until(
        w,
        "seller-wallet",
        app_id,
        ONCHAIN,
        "bc1qwallet",
        later + 60_000,
    );
    let request = any_list_request(w, &mut shop, &mut wallet).await;
    drop(wallet);
    w.clock.set_ms(later);
    change_shop_on_the_dispatch_only(w, shop_removed(w));
    let slow = held_dispatch(w);
    let (answer, clock) = (Arc::clone(&slow), Arc::clone(&w.clock));
    w.rail.set_selection(move |candidates, _| {
        answer.release();
        clock.advance_ms(select_ms);
        let mut ordered = candidates.to_vec();
        ordered.sort_by_key(|candidate| candidate.endpoint_id.as_str() != LIGHTNING);
        Ok(paykit_sdk::rail::EndpointSelection::new(
            ordered.iter().map(|candidate| candidate.id).collect(),
        ))
    });
    let wallet = w.load_with_transport(&w.alice, base, app_id, slow).await;
    (wallet, request)
}

#[tokio::test]
async fn test_request_destination_preview_leaves_out_a_refused_destination() {
    // The shop turns out removed once its endpoint was selected: the preview shows only the
    // other app's, which the payment naming it pays (Paykit spec 7.2, 8.1).
    let w = World::new();
    let (mut wallet, request) = shop_removed_while_selecting(&w, 0).await;
    let shown = only_shown(&mut wallet, &request, PayOptions::default()).await;
    assert_eq!(shown.payload.as_str(), "bc1qwallet");
    let outcome = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(&w, &wallet).await, "bc1qwallet");
}

#[tokio::test]
async fn test_request_destination_preview_of_only_refused_destinations_gives_the_first() {
    // The other app's list expires while the method selects too: with nothing left to show,
    // the preview is refused for the first destination, the removed shop's.
    let w = World::new();
    let (mut wallet, request) = shop_removed_while_selecting(&w, 60_000).await;
    let applied = w.alice.dispatch().applied().len();
    let refused = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Destination(why)) if !why.contains("expired")),
        "{refused:?}"
    );
    nothing_written(&w, &wallet, &request, applied).await;
}

/// The Homeservers, keeping the path of every read.
struct LoggedReads {
    inner: Arc<pubky_dispatch_client::testing::TestHomeserver>,
    paths: std::sync::Mutex<Vec<String>>,
}

impl pubky_dispatch_client::app::HomeserverReader for LoggedReads {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, pubky_dispatch_client::error::TransportError>,
    > {
        self.paths.lock().unwrap().push(path.clone());
        self.inner.get(identity, path, limit_ms)
    }
}

#[tokio::test]
async fn test_request_destination_public_preview_reads_each_record_once() {
    // Two of bob's apps offer public endpoints, mixed in the method's order. The answer of
    // his Dispatch, a newer identity.json, comes while the method selects: the preview lists
    // every endpoint, each app's record read once.
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let (mut shop, _seller) = two_apps(&w).await;
    let request = any_list_request(&w, &mut shop, &mut wallet).await;
    drop(wallet);
    w.clock.advance_ms(11 * 60_000);
    publish_endpoints(&w, &[(LIGHTNING, "lno1shop"), (ONCHAIN, "bc1qshop")]);
    crate::public::publish_app_at(
        &w,
        "seller-wallet",
        crate::public::one_endpoint(LIGHTNING, "lno1wallet"),
        w.clock.now_ms(),
        None,
    );
    change_shop_on_the_dispatch_only(&w, |body| body.record_max_age = Some(86_400));
    w.clock.advance_ms(1);
    let slow = held_dispatch(&w);
    let answer = Arc::clone(&slow);
    w.rail.set_selection(move |candidates, _| {
        answer.release();
        let mut ordered = candidates.to_vec();
        ordered.sort_by_key(|candidate| candidate.endpoint_id.as_str() != LIGHTNING);
        Ok(paykit_sdk::rail::EndpointSelection::new(
            ordered.iter().map(|candidate| candidate.id).collect(),
        ))
    });
    let reads = Arc::new(LoggedReads {
        inner: Arc::clone(&w.homeserver),
        paths: std::sync::Mutex::new(Vec::new()),
    });
    let mut env = w.env(&w.alice, base);
    env.homeserver = Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::app::HomeserverReader>;
    env.transport = slow;
    let mut wallet = Paykit::load(
        env,
        paykit_sdk::PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let shown = wallet
        .request_destination_preview(
            &request,
            public().with_unconfirmed_identity_confirmed(UserConfirmed::new()),
        )
        .await
        .unwrap();
    let mut shown = payloads(&shown);
    assert_eq!(shown.pop(), Some("bc1qshop"));
    shown.sort_unstable();
    assert_eq!(shown, ["lno1shop", "lno1wallet"]);
    let paths = reads.paths.lock().unwrap();
    for app in ["shop", "seller-wallet"] {
        let record = pubky_dispatch_core::records::app_record_path(
            &w.bob.identity().app_keys(app).app_id_bytes(),
        );
        assert_eq!(paths.iter().filter(|path| **path == record).count(), 1);
    }
}

#[tokio::test]
async fn test_request_destination_past_the_payment_deadline_by_the_device_clock_refused() {
    // The payment deadline has passed on the wallet's clock, not on the service's: the
    // preview and the payment are both refused before any write, and the list's single-use
    // endpoint is still there for a wallet whose clock is right (Paykit spec 7.2 step 1).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(ONCHAIN), endpoint(LIGHTNING)]);
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let version = list_version(1, 1);
    w.list_to_alice(&mut shop, &[app_id], version).await;
    let now = w.clock.now_ms();
    let mut due = draft("1", now).with_payment_deadline_ms(now + 60_000);
    due.destination = RequestDestination::Any;
    let request = request_from(&mut shop, w.alice_id(), due).await;
    wallet.receive(None).await.unwrap();
    drop(wallet);
    let ahead = w.device_clock(now + 60_001);
    let mut early = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, ahead)
        .await;
    let applied = w.alice.dispatch().applied().len();
    let previewed = early
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap_err();
    assert_eq!(previewed.refusal(), Some(&Refusal::DeadlinePassed));
    let refused = early
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::DeadlinePassed));
    nothing_written(&w, &early, &request, applied).await;
    drop(early);

    // The deadline is inclusive.
    let mut wallet = w
        .load_on_clock(&w.alice, base, app_id, w.device_clock(now + 60_000))
        .await;
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap()
        .remove(0);
    let outcome = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(&w, &wallet).await, single_use_payload(version));
}

#[tokio::test]
async fn test_request_destination_preview_past_the_deadline_reads_nothing() {
    // The deadline has passed by the service's time the wallet knows: the preview says so
    // from what it keeps, with no request to a Dispatch (Paykit spec 8.1).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let due = draft("1", now).with_payment_deadline_ms(now + 60_000);
    let request = request_from(&mut shop, w.alice_id(), due).await;
    w.clock.advance_ms(60_001);
    wallet.receive(None).await.unwrap();
    let before = w.router.log().len();
    let refused = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::DeadlinePassed));
    assert_eq!(w.router.log().len(), before);
}
