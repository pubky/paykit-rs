//! Showing a request's destination before the user approves its payment, and paying only
//! what was shown (Paykit spec 8.1, "Showing the destination"; 8.4, "The payload reviewed").

use std::collections::BTreeMap;
use std::sync::Arc;

use paykit_lib::bodies::{ListEndpoint, RequestDestination};
use paykit_lib::PaymentEndpointPayload;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    HeldForUserReason, PayOptions, PayOutcome, Paykit, PaykitError, RequestRef, RequestStatus,
    ShownDestination,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};

use crate::common::{
    btc, draft, endpoint, list_version, request_from, single_use_payload, store, World,
};

const LIGHTNING: &str = "btc-lightning-bolt12";
const ONCHAIN: &str = "btc-bitcoin-p2wpkh";

/// Bob's shop sends alice's `wallets` a list of `version` offering `payload` under the
/// reusable Lightning identifier.
async fn lightning_list(
    w: &World,
    shop: &mut Paykit,
    wallets: &[[u8; 16]],
    version: paykit_lib::ListVersion,
    payload: &str,
) {
    let mut endpoints = BTreeMap::new();
    endpoints.insert(
        endpoint(LIGHTNING),
        ListEndpoint {
            payload: PaymentEndpointPayload::new(payload).unwrap(),
            single_use: false,
        },
    );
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
fn naming(shown: &ShownDestination) -> PayOptions {
    PayOptions::default()
        .with_list_app(shown.app_id)
        .with_endpoint(shown.endpoint_id.clone())
        .with_expected_payload_hash(shown.payload_hash)
}

fn hash(payload: &str) -> [u8; 32] {
    pubky_dispatch_core::enc::hash(payload.as_bytes())
}

fn held_changed(error: &PaykitError) -> bool {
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

/// The payload money moved to for the wallet's only payment.
async fn paid_payload(w: &World, wallet: &Paykit) -> String {
    let payments = wallet.payments().await.unwrap();
    assert_eq!(payments.len(), 1);
    w.rail.paid_payload(&payments[0].attempt_id).unwrap()
}

#[tokio::test]
async fn test_request_destination_preview_equals_what_the_payment_pays() {
    // Two of bob's apps share lists; the method prefers Lightning, which only the shop's
    // offers. The preview shows that, and the payment naming it pays exactly that.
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
    assert_eq!(shown.app_id, shop.app_id());
    assert_eq!(shown.endpoint_id.as_str(), LIGHTNING);
    assert_eq!(shown.payload.as_str(), "lno1shop");
    assert_eq!(shown.payload_hash, hash("lno1shop"));
    assert_eq!(shown.amount, btc("1"));

    let outcome = wallet
        .pay_request(&request, naming(&shown))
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
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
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
async fn test_request_destination_preview_writes_nothing() {
    // "Writes nothing" means no Paykit write: no journal entry, no attempt, no activity
    // record, no outbox entry, nothing sent. The first preview may still keep the signed
    // copies and the claim view it read fresh (Paykit spec 4), so the store isn't compared
    // byte for byte there; a second preview, with nothing new to read, commits nothing.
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

    wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
    nothing_written(&w, &wallet, &request, applied).await;
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);

    let commits = observed.commits();
    let kept = wallet.app().protocol_scan("paykit", b"").await.unwrap();
    wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
    assert_eq!(observed.commits(), commits);
    assert_eq!(
        wallet.app().protocol_scan("paykit", b"").await.unwrap(),
        kept
    );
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
    for asked in [1, 1] {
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
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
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

    let again = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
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
        .unwrap();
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
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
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
async fn test_request_destination_name_without_app_or_endpoint_refused() {
    // A shown payload is one app's under one identifier: a hash alone is the caller's
    // mistake (Paykit spec 8.4).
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
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
    let applied = w.alice.dispatch().applied().len();
    for options in [
        PayOptions::default()
            .with_list_app(shown.app_id)
            .with_expected_payload_hash(shown.payload_hash),
        PayOptions::default()
            .with_endpoint(shown.endpoint_id.clone())
            .with_expected_payload_hash(shown.payload_hash),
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
    // Nor does a preview take a name: it shows the payment's own choice.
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
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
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

#[tokio::test]
async fn test_request_destination_blocked_payee_shown_and_payment_refused() {
    // The preview doesn't read the deny list, which a read may act on by writing: a blocked
    // payee's destination is shown, and the payment naming it is refused as blocked, writing
    // nothing (Paykit spec 8.1).
    let w = World::new();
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
    wallet.block(&w.bob_id()).await.unwrap();
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
    assert_eq!(shown.payload.as_str(), "lno1shop");
    let applied = w.alice.dispatch().applied().len();
    let refused = wallet
        .pay_request(&request, naming(&shown))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(paykit_sdk::Refusal::Blocked { .. })),
        "{refused:?}"
    );
    assert!(wallet.payments().await.unwrap().is_empty());
    assert_eq!(w.alice.dispatch().applied().len(), applied);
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
    let shown = wallet
        .request_destination_preview(&request, PayOptions::default())
        .await
        .unwrap();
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
        .unwrap();
    assert_eq!(shown.endpoint_id.as_str(), LIGHTNING);
    w.rail.next(Behaviour::LoseAnswer);
    let first = wallet.pay_request(&request, naming(&shown)).await.outcome;
    assert!(matches!(first, Ok(PayOutcome::Pending { .. })), "{first:?}");

    let other = PayOptions::default()
        .with_list_app(shop.app_id())
        .with_endpoint(endpoint(ONCHAIN))
        .with_expected_payload_hash(hash(&single_use_payload(list_version(1, 1))));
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
