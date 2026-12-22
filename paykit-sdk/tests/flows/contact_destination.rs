//! Showing where a payment to a contact goes before the user approves it, and paying only what
//! was shown, in private and in public mode (Paykit spec 8.1, "Showing the destination"; 8.4).

use std::collections::BTreeMap;
use std::sync::Arc;

use paykit_lib::bodies::{ListEndpoint, PrivatePaymentList};
use paykit_lib::{ListVersion, PaymentEndpointPayload};
use paykit_sdk::{
    HeldForUserReason, PayOptions, PayOutcome, Paykit, PaykitConfig, PaykitError, PaymentMode,
    Rail, Refusal, ShownDestination, UnrequestedPayment,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};
use pubky_dispatch_core::records::DAY_MS;

use crate::common::{btc, endpoint, list_version, single_use_payload, store, World, HOUR_MS};
use crate::request_destination::{
    blocked_payment, changed, contacts_wallet, contacts_wallet_unlisted, hash, held_blocked,
    held_changed, kept, kept_by_preview, lightning_list, list_of, list_reads, naming, paid_payload,
    public, publish_endpoints, quote_of, unpaid, LIGHTNING, ONCHAIN,
};

/// A payment of 1 btc to bob without a request, with `options`.
fn to_bob(w: &World, options: PayOptions) -> UnrequestedPayment {
    UnrequestedPayment::new(w.bob_id(), btc("1")).with_options(options)
}

/// The preview of a payment to bob with `options`.
async fn preview(
    w: &World,
    wallet: &mut Paykit,
    options: PayOptions,
) -> paykit_sdk::Result<ShownDestination> {
    wallet
        .contact_destination_preview(&to_bob(w, options))
        .await
}

/// The refusal of a preview or a payment with `options`, having paid and journaled nothing and
/// written nothing to alice's Dispatch.
async fn preview_refused(w: &World, wallet: &mut Paykit, options: PayOptions) -> PaykitError {
    let applied = w.alice.dispatch().applied().len();
    let refused = preview(w, wallet, options).await.unwrap_err();
    unpaid(w, wallet, applied).await;
    refused
}

/// As [`preview_refused`], of the payment.
async fn payment_refused(w: &World, wallet: &mut Paykit, options: PayOptions) -> PaykitError {
    let applied = w.alice.dispatch().applied().len();
    let refused = wallet
        .pay_without_request(to_bob(w, options))
        .await
        .outcome
        .unwrap_err();
    unpaid(w, wallet, applied).await;
    refused
}

/// The payment with `options` is made, to `payload`, as the wallet's only one.
async fn pays(w: &World, wallet: &mut Paykit, options: PayOptions, payload: &str) {
    let outcome = wallet
        .pay_without_request(to_bob(w, options))
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(paid_payload(w, wallet).await, payload);
}

/// Whether the Dispatch client refused the call, as it does while a restore isn't finished.
fn refused_by_the_client(error: &PaykitError) -> bool {
    matches!(
        error,
        PaykitError::Client(pubky_dispatch_client::app::AppError::Refused(_))
    )
}

fn waits(error: &PaykitError) -> bool {
    matches!(error.refusal(), Some(Refusal::WaitingForList { .. }))
}

/// Alice's wallet with the list of bob's shop offering `lno1first` under Lightning.
async fn listed(w: &World) -> (Paykit, Paykit) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    lightning_list(
        w,
        &mut shop,
        &[wallet.app_id()],
        list_version(1, 1),
        "lno1first",
    )
    .await;
    wallet.receive(None).await.unwrap();
    (wallet, shop)
}

/// Bob's shop sends `wallet` a list of `version` offering `endpoints`, expiring at
/// `expires_at`, which the wallet receives.
async fn list_until(
    w: &World,
    wallet: &mut Paykit,
    version: ListVersion,
    endpoints: BTreeMap<paykit_lib::PaymentEndpointIdentifier, ListEndpoint>,
    expires_at: u64,
) {
    let body = PrivatePaymentList {
        version,
        payment_endpoints: endpoints,
        expires_at,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[wallet.app_id()],
        "paykit.private_payment_list",
        Vec::new(),
        body,
    );
    wallet.receive(None).await.unwrap();
}

#[tokio::test]
async fn test_contact_destination_preview_equals_what_the_payment_pays() {
    // Two of bob's apps share lists; the method prefers Lightning, which only the shop's
    // offers. The preview shows that with the amount, and the payment naming it pays exactly
    // that.
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ONCHAIN)]);
    let (mut wallet, shop) = listed(&w).await;
    let mut seller = w
        .join(
            &w.bob,
            "seller-wallet",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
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
    wallet.receive(None).await.unwrap();

    let shown = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
    assert_eq!(shown.app_id, shop.app_id());
    assert_eq!(shown.endpoint_id.as_str(), LIGHTNING);
    assert_eq!(shown.payload.as_str(), "lno1first");
    assert_eq!(shown.payload_hash, hash("lno1first"));
    assert_eq!(shown.amount, btc("1"));
    pays(&w, &mut wallet, naming(&shown), "lno1first").await;
    let paid = wallet.payments().await.unwrap().remove(0);
    assert_eq!(paid.endpoint_id.as_str(), LIGHTNING);
    assert_eq!(w.rail.paid_amount(&paid.attempt_id), Some(shown.amount));
}

#[tokio::test]
async fn test_contact_destination_name_never_paid_to_another_destination() {
    // A name the payee never offered: another payload, identifier or app is refused as
    // changed before any write, though the list still offers what was shown.
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    let shown = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
    let own = wallet.app_id();
    for other in [
        naming(&shown).with_expected_payload_hash(hash("lno1attacker")),
        naming(&shown).with_endpoint(endpoint(ONCHAIN)),
        naming(&shown).with_list_app(own),
    ] {
        let refused = payment_refused(&w, &mut wallet, other).await;
        assert!(held_changed(&refused), "{refused:?}");
    }
    pays(&w, &mut wallet, naming(&shown), "lno1first").await;
}

#[tokio::test]
async fn test_contact_destination_preview_writes_and_sends_nothing() {
    // With a destination to show, the preview writes no payment state, asks the contact for
    // nothing and commits nothing at all to the store.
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
        "lno1first",
    )
    .await;
    wallet.receive(None).await.unwrap();
    let applied = w.alice.dispatch().applied().len();
    let sent = w.bob.dispatch().entries_from(&w.alice_id());
    // The first one may keep the payee's identity.json it reads, in the client's own state.
    let before = kept(&wallet).await;
    preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
    kept_by_preview(&changed(&before, &kept(&wallet).await), false);
    let (before, commits) = (kept(&wallet).await, observed.commits());
    preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
    assert_eq!(observed.commits(), commits);
    assert_eq!(kept(&wallet).await, before);
    unpaid(&w, &wallet, applied).await;
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);
}

#[tokio::test]
async fn test_contact_destination_public_preview_equals_what_the_payment_pays() {
    // In public mode the preview shows the payee's public endpoint, keeping only the records
    // it saw, and the payment naming it in the same mode pays exactly that.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish_endpoints(&w, &[(LIGHTNING, "lno1tips")]);
    wallet.receive(None).await.unwrap();
    let applied = w.alice.dispatch().applied().len();
    let sent = w.bob.dispatch().entries_from(&w.alice_id());
    let before = kept(&wallet).await;
    let shown = preview(&w, &mut wallet, public()).await.unwrap();
    assert_eq!(shown.app_id, shop.app_id());
    assert_eq!(shown.payload.as_str(), "lno1tips");
    assert_eq!(shown.payload_hash, hash("lno1tips"));
    assert_eq!(shown.amount, btc("1"));
    kept_by_preview(&changed(&before, &kept(&wallet).await), false);
    unpaid(&w, &wallet, applied).await;
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);
    let named = naming(&shown).with_mode(public().mode);
    pays(&w, &mut wallet, named, "lno1tips").await;
}

#[tokio::test]
async fn test_contact_destination_public_replaced_or_withdrawn_refused() {
    // The public endpoint shown is replaced, then withdrawn for another: the payment naming it
    // is refused before any write each time, and a new preview shows the current one.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish_endpoints(&w, &[(LIGHTNING, "lno1tips")]);
    wallet.receive(None).await.unwrap();
    let shown = preview(&w, &mut wallet, public()).await.unwrap();
    let named = naming(&shown).with_mode(public().mode);

    w.clock.advance_ms(1);
    publish_endpoints(&w, &[(LIGHTNING, "lno1replaced")]);
    let refused = payment_refused(&w, &mut wallet, named.clone()).await;
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::HeldForUser(
                HeldForUserReason::PublicEndpointChanged
            ))
        ),
        "{refused:?}"
    );
    w.clock.advance_ms(1);
    publish_endpoints(&w, &[(ONCHAIN, "bc1qtips")]);
    let refused = payment_refused(&w, &mut wallet, named).await;
    assert!(
        matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
        "{refused:?}"
    );
    let again = preview(&w, &mut wallet, public()).await.unwrap();
    assert_eq!(again.payload.as_str(), "bc1qtips");
    let named = naming(&again).with_mode(public().mode);
    pays(&w, &mut wallet, named, "bc1qtips").await;
}

#[tokio::test]
async fn test_contact_destination_public_endpoint_no_longer_payable_held() {
    // The method stops paying the public endpoint shown, and would pay bob's other one: the
    // payment naming it is refused as changed before any write, and a new preview shows the
    // other. With neither payable, it is refused for that (Paykit spec 8.4).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ONCHAIN)]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish_endpoints(&w, &[(LIGHTNING, "lno1tips"), (ONCHAIN, "bc1qtips")]);
    wallet.receive(None).await.unwrap();
    let shown = preview(&w, &mut wallet, public()).await.unwrap();
    assert_eq!(shown.payload.as_str(), "lno1tips");
    let named = naming(&shown).with_mode(public().mode);

    w.rail.set_endpoint_identifiers(vec![endpoint(ONCHAIN)]);
    let refused = payment_refused(&w, &mut wallet, named.clone()).await;
    assert!(held_changed(&refused), "{refused:?}");

    w.rail
        .set_endpoint_identifiers(vec![endpoint("btc-lightning-bolt11")]);
    let refused = payment_refused(&w, &mut wallet, named).await;
    assert!(
        matches!(refused.refusal(), Some(Refusal::UnsupportedEndpoint(_))),
        "{refused:?}"
    );

    w.rail.set_endpoint_identifiers(vec![endpoint(ONCHAIN)]);
    let again = preview(&w, &mut wallet, public()).await.unwrap();
    assert_eq!(again.payload.as_str(), "bc1qtips");
    let named = naming(&again).with_mode(public().mode);
    pays(&w, &mut wallet, named, "bc1qtips").await;
}

#[tokio::test]
async fn test_contact_destination_public_paid_as_shown_without_the_own_dispatch() {
    // Alice's Dispatch is unreachable: the public preview still answers, and the payment
    // naming what it showed is made as shown (Paykit spec 8.4, "Without the dispatch").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = crate::offline_public::shop_with_endpoint(&w).await;
    wallet.receive(None).await.unwrap();
    w.router.remove(w.alice.origin());
    let shown = preview(&w, &mut wallet, public()).await.unwrap();
    assert_eq!(shown.payload.as_str(), "lno1tips");
    let named = naming(&shown).with_mode(public().mode);
    // Paid, with its record still to be written once her Dispatch answers.
    let outcome = wallet
        .pay_without_request(to_bob(&w, named))
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(outcome, PayOutcome::PaidOutcomeUnwritten { .. }),
        "{outcome:?}"
    );
    assert_eq!(paid_payload(&w, &wallet).await, "lno1tips");
}

#[tokio::test]
async fn test_contact_destination_private_never_shows_or_pays_a_public_endpoint() {
    // Bob publishes a public endpoint and shares no list, then withdraws the one he shares.
    // The private preview and the private payment never use the public one, not even when the
    // payment names it: only a public preview shows it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish_endpoints(&w, &[(LIGHTNING, "lno1tips")]);
    wallet.receive(None).await.unwrap();
    let refused = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    let shown = preview(&w, &mut wallet, public()).await.unwrap();
    assert_eq!(shown.payload.as_str(), "lno1tips");
    let refused = payment_refused(&w, &mut wallet, naming(&shown)).await;
    assert!(waits(&refused), "{refused:?}");

    let month = w.clock.now_ms() + 30 * DAY_MS;
    list_until(&w, &mut wallet, list_version(1, 1), BTreeMap::new(), month).await;
    for named in [PayOptions::default(), naming(&shown)] {
        let refused = payment_refused(&w, &mut wallet, named).await;
        assert!(
            matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
            "{refused:?}"
        );
    }
    let refused = preview_refused(&w, &mut wallet, PayOptions::default()).await;
    assert!(
        matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_contact_destination_list_replaced_held() {
    // Bob replaces his list between the preview and Pay, and the method would transfer another
    // amount to the new payload: the payment is held as changed, not refused for a transfer
    // the user never saw. A new preview shows the new payload, which its payment pays.
    let w = World::new();
    let (mut wallet, mut shop) = listed(&w).await;
    let shown = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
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
    let refused = payment_refused(&w, &mut wallet, naming(&shown)).await;
    assert!(held_changed(&refused), "{refused:?}");

    w.rail.set_transfer_amount(Some(btc("1")));
    let again = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
    assert_eq!(again.payload.as_str(), "lno1second");
    pays(&w, &mut wallet, naming(&again), "lno1second").await;
}

#[tokio::test]
async fn test_contact_destination_moved_to_another_identifier_held() {
    // Bob's next list offers another identifier only: the payment naming the old one is held
    // as changed, and the new one is not paid in its place.
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(LIGHTNING), endpoint(ONCHAIN)]);
    let (mut wallet, mut shop) = listed(&w).await;
    let shown = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
    let wallets = [wallet.app_id()];
    let next = list_version(1, 2);
    list_of(&w, &mut shop, &wallets, next, ONCHAIN, "bc1qnext").await;
    wallet.receive(None).await.unwrap();
    let sent = w.bob.dispatch().entries_from(&w.alice_id());
    let refused = payment_refused(&w, &mut wallet, naming(&shown)).await;
    assert!(held_changed(&refused), "{refused:?}");
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);
}

#[tokio::test]
async fn test_contact_destination_list_withdrawn_refused_without_asking() {
    // Bob withdraws his list between the preview and Pay: the payment and a new preview have
    // no destination, and he isn't asked for another list (Paykit spec 8.4, No usable list).
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    let shown = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
    let month = w.clock.now_ms() + 30 * DAY_MS;
    list_until(&w, &mut wallet, list_version(1, 2), BTreeMap::new(), month).await;
    let sent = w.bob.dispatch().entries_from(&w.alice_id());
    let paid = payment_refused(&w, &mut wallet, naming(&shown)).await;
    let shown = preview_refused(&w, &mut wallet, PayOptions::default()).await;
    for refused in [paid, shown] {
        assert!(
            matches!(refused.refusal(), Some(Refusal::NoDestination(_))),
            "{refused:?}"
        );
    }
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);
}

#[tokio::test]
async fn test_contact_destination_list_expired_waits() {
    // Bob's list expires between the preview and Pay: the payment asks him for a new list and
    // waits; a preview after it waits too, without asking again.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let offered = BTreeMap::from([(
        endpoint(LIGHTNING),
        ListEndpoint {
            payload: PaymentEndpointPayload::new("lno1first").unwrap(),
            single_use: false,
        },
    )]);
    let soon = w.clock.now_ms() + HOUR_MS;
    list_until(&w, &mut wallet, list_version(1, 1), offered, soon).await;
    let shown = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
    assert_eq!(shown.payload.as_str(), "lno1first");
    w.clock.advance_ms(2 * HOUR_MS);
    let sent = w.bob.dispatch().entries_from(&w.alice_id());
    let refused = wallet
        .pay_without_request(to_bob(&w, naming(&shown)))
        .await
        .outcome
        .unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    let refused = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent + 1);
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_contact_destination_used_single_use_never_paid_again() {
    // Another of alice's apps uses the single-use endpoint shown: the payment naming it waits
    // for a new list, and once that comes is held as changed. The preview alone reserved
    // nothing (Paykit spec 8.4).
    let w = World::new();
    w.rail
        .set_endpoint_identifiers(vec![endpoint(ONCHAIN), endpoint(LIGHTNING)]);
    let mut wallet = w.wallet("wallet").await;
    let mut other = w.wallet("other").await;
    let mut shop = w.shop().await;
    let wallets = [wallet.app_id(), other.app_id()];
    w.list_to_alice(&mut shop, &wallets, list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    other.receive(None).await.unwrap();
    let shown = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
    assert_eq!(
        shown.payload.as_str(),
        single_use_payload(list_version(1, 1))
    );
    pays(&w, &mut other, naming(&shown), shown.payload.as_str()).await;
    let executions = w.rail.all_executions();
    wallet.receive(None).await.unwrap();
    let refused = wallet
        .pay_without_request(to_bob(&w, naming(&shown)))
        .await
        .outcome
        .unwrap_err();
    assert!(waits(&refused), "{refused:?}");

    w.list_to_alice(&mut shop, &wallets, list_version(1, 2))
        .await;
    wallet.receive(None).await.unwrap();
    let refused = wallet
        .pay_without_request(to_bob(&w, naming(&shown)))
        .await
        .outcome
        .unwrap_err();
    assert!(held_changed(&refused), "{refused:?}");
    assert!(wallet.payments().await.unwrap().is_empty());
    assert_eq!(w.rail.all_executions(), executions);
}

#[tokio::test]
async fn test_contact_destination_blocked_after_the_preview_refused() {
    // Alice blocks bob between the preview and Pay: the payment is refused with the payment
    // shown, a new preview refuses the same, and both pass once she confirms it (Paykit spec
    // 8.1).
    let w = World::new();
    let (mut wallet, _shop, _request) = contacts_wallet(&w).await;
    let shown = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let refused = payment_refused(&w, &mut wallet, naming(&shown)).await;
    let payment = blocked_payment(&refused);
    assert_eq!((payment.request, &payment.amount), (None, &btc("1")));
    let refused = preview_refused(&w, &mut wallet, PayOptions::default()).await;
    assert_eq!(blocked_payment(&refused), payment);
    let confirmed = PayOptions::default().with_blocked_confirmed(payment.clone());
    let again = preview(&w, &mut wallet, confirmed).await.unwrap();
    assert_eq!(again, shown);
    let confirmed = naming(&again).with_blocked_confirmed(payment);
    pays(&w, &mut wallet, confirmed, "lno1shop").await;
}

#[tokio::test]
async fn test_contact_destination_preview_asks_for_a_list_once_a_day() {
    // No list is held: the preview asks bob for one as the payment would, and says it waits.
    // Neither a second preview nor the payment asks again within the day, and a preview with
    // none due keeps nothing; after a day one is due again (Paykit spec 8.4, No usable list).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    let sent = w.bob.dispatch().entries_from(&w.alice_id());
    let mut asked = Vec::new();
    for wait in [0, HOUR_MS, DAY_MS] {
        w.clock.advance_ms(wait);
        let before = kept(&wallet).await;
        let refused = preview(&w, &mut wallet, PayOptions::default())
            .await
            .unwrap_err();
        assert!(waits(&refused), "{refused:?}");
        let keys = changed(&before, &kept(&wallet).await);
        kept_by_preview(&keys, wait != HOUR_MS);
        assert_eq!(keys.is_empty(), wait == HOUR_MS, "{keys:?}");
        let refused = wallet
            .pay_without_request(to_bob(&w, PayOptions::default()))
            .await
            .outcome
            .unwrap_err();
        assert!(waits(&refused), "{refused:?}");
        wallet.flush().await.unwrap();
        asked.push(w.bob.dispatch().entries_from(&w.alice_id()) - sent);
    }
    assert_eq!(asked, [1, 1, 2]);
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_contact_destination_blocked_with_a_list_request_outstanding_refused() {
    // Alice asked bob for a list, then blocked him. The preview says so as the payment does,
    // from the copy of the deny list held, also once that is old: it reads no list, sends
    // nothing and keeps nothing (Paykit spec 8.1; 8.4, No usable list).
    let w = World::new();
    let (mut wallet, mut shop) = contacts_wallet_unlisted(&w).await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    let refused = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    wallet.flush().await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let sent = w.bob.dispatch().entries_from(&w.alice_id());
    for wait in [0, paykit_sdk::LISTS_REFRESH_MS] {
        w.clock.advance_ms(wait);
        let before = w.router.log().len();
        let stored = kept(&wallet).await;
        let refused = preview_refused(&w, &mut wallet, PayOptions::default()).await;
        assert!(held_blocked(&refused), "{refused:?}");
        assert_eq!(list_reads(&w, before), 0);
        assert_eq!(kept(&wallet).await, stored);
        let refused = payment_refused(&w, &mut wallet, PayOptions::default()).await;
        assert!(held_blocked(&refused), "{refused:?}");
    }
    wallet.flush().await.unwrap();
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), sent);
}

#[tokio::test]
async fn test_contact_destination_preview_refused_in_reconcile_mode() {
    // A restored wallet: until its first read, and then in reconcile mode, the preview is
    // refused, writing nothing, and in reconcile mode as the payment is. Once a reconcile ends
    // it, the preview shows the destination and the payment pays it (Dispatch spec 12.4).
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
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
    let before = kept(&wallet).await;
    let refused = preview_refused(&w, &mut wallet, PayOptions::default()).await;
    assert!(refused_by_the_client(&refused), "{refused:?}");
    assert_eq!(kept(&wallet).await, before);

    wallet.receive(None).await.unwrap();
    assert!(wallet.app().reconcile_mode());
    let before = kept(&wallet).await;
    let previewed = preview_refused(&w, &mut wallet, PayOptions::default()).await;
    assert_eq!(kept(&wallet).await, before);
    let paid = payment_refused(&w, &mut wallet, PayOptions::default()).await;
    assert!(refused_by_the_client(&previewed), "{previewed:?}");
    assert_eq!(previewed.to_string(), paid.to_string());

    wallet.reconcile().await.unwrap();
    wallet.end_reconcile(UserConfirmed::new()).await.unwrap();
    let shown = preview(&w, &mut wallet, PayOptions::default())
        .await
        .unwrap();
    pays(&w, &mut wallet, naming(&shown), "lno1first").await;
}

#[tokio::test]
async fn test_contact_destination_incomplete_name_or_named_preview_refused() {
    // A shown payload is one app's under one identifier, for one amount: a name without one of
    // them is the caller's mistake, and so is a preview naming any of them. Only a public
    // endpoint may be named without an amount, as one chosen without a preview is (Paykit spec
    // 8.1, 8.4).
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    publish_endpoints(&w, &[(LIGHTNING, "lno1tips")]);
    for mode in [PayOptions::default(), public()] {
        let shown = preview(&w, &mut wallet, mode.clone()).await.unwrap();
        let private = matches!(mode.mode, PaymentMode::Private);
        let full = naming(&shown).with_mode(mode.mode);
        let mut incomplete = vec![full.clone(), full.clone(), full.clone()];
        incomplete[0].list_app = None;
        incomplete[1].endpoint = None;
        incomplete[2].expected_payload_hash = None;
        if private {
            let mut unpriced = full.clone();
            unpriced.expected_amount = None;
            incomplete.push(unpriced);
        }
        for options in incomplete {
            let refused = payment_refused(&w, &mut wallet, options).await;
            assert!(
                matches!(refused.refusal(), Some(Refusal::Usage(_))),
                "{refused:?}"
            );
        }
        for named in [
            mode.clone().with_list_app(shown.app_id),
            mode.clone().with_endpoint(shown.endpoint_id.clone()),
            mode.clone().with_expected_payload_hash(shown.payload_hash),
            mode.clone().with_expected_amount(shown.amount.clone()),
        ] {
            let refused = preview_refused(&w, &mut wallet, named).await;
            assert!(
                matches!(refused.refusal(), Some(Refusal::Usage(_))),
                "{refused:?}"
            );
        }
        if !private {
            let mut chosen = full;
            chosen.expected_amount = None;
            pays(&w, &mut wallet, chosen, "lno1tips").await;
        }
    }
}

#[tokio::test]
async fn test_contact_destination_another_amount_than_shown_held() {
    // The user confirms and is shown a transfer of 3 for the 1 they entered. The method then
    // quotes the 1, which an unnamed payment makes without a question, another amount, or none
    // it can say: the payment naming what was shown is held as changed each time, to a private
    // endpoint and to a public one (Paykit spec 7.2 step 1, 8.1).
    for mode in [PayOptions::default(), public()] {
        let w = World::new();
        let (mut wallet, _shop) = listed(&w).await;
        publish_endpoints(&w, &[(LIGHTNING, "lno1tips")]);
        w.rail.set_transfer_amount(Some(btc("3")));
        let refused = preview(&w, &mut wallet, mode.clone()).await.unwrap_err();
        let quote = quote_of(&refused);
        let confirmed = mode.clone().with_transfer_confirmed(quote.clone());
        let shown = preview(&w, &mut wallet, confirmed).await.unwrap();
        assert_eq!(shown.amount, btc("3"));
        let named = naming(&shown)
            .with_mode(mode.mode)
            .with_transfer_confirmed(quote);
        for quoted in [Some(btc("1")), Some(btc("2")), None] {
            w.rail.set_transfer_amount(quoted);
            let refused = payment_refused(&w, &mut wallet, named.clone()).await;
            assert!(held_changed(&refused), "{refused:?}");
        }
        w.rail.set_transfer_amount(Some(btc("3")));
        pays(&w, &mut wallet, named, shown.payload.as_str()).await;
    }
}

#[tokio::test]
async fn test_contact_destination_amount_changed_before_the_handoff_not_paid() {
    // The method quotes the amount shown while the payment is planned and the amount asked
    // when it is read again before the handoff: the attempt fails and nothing is paid (Paykit
    // spec 7.2 step 1).
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    w.rail.set_transfer_amount(Some(btc("3")));
    let refused = preview_refused(&w, &mut wallet, PayOptions::default()).await;
    let quote = quote_of(&refused);
    let confirmed = PayOptions::default().with_transfer_confirmed(quote.clone());
    let shown = preview(&w, &mut wallet, confirmed).await.unwrap();
    w.rail.set_transfer_amount(Some(btc("1")));
    w.rail.next_transfer_amounts(vec![Some(btc("3"))]);
    let refused = wallet
        .pay_without_request(to_bob(&w, naming(&shown).with_transfer_confirmed(quote)))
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
async fn test_contact_destination_preview_shows_the_confirmed_transfer() {
    // The method would transfer 3 btc where 1 was asked: the preview refuses as the payment
    // does, shows the 3 once the user confirms them, and the payment moves them. A transfer
    // whose amount the method can't say is never shown (Paykit spec 7.2 step 1, 8.1).
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    w.rail.set_transfer_amount(None);
    let refused = preview_refused(&w, &mut wallet, PayOptions::default()).await;
    let unknown = PayOptions::default().with_transfer_confirmed(quote_of(&refused));
    let refused = preview_refused(&w, &mut wallet, unknown).await;
    assert!(
        matches!(refused.refusal(), Some(Refusal::Destination(_))),
        "{refused:?}"
    );

    w.rail.set_transfer_amount(Some(btc("3")));
    let refused = preview_refused(&w, &mut wallet, PayOptions::default()).await;
    let quote = quote_of(&refused);
    let confirmed = PayOptions::default().with_transfer_confirmed(quote.clone());
    let shown = preview(&w, &mut wallet, confirmed).await.unwrap();
    assert_eq!(shown.amount, btc("3"));
    let refused = payment_refused(&w, &mut wallet, naming(&shown)).await;
    assert_eq!(quote_of(&refused), quote);
    let confirmed = naming(&shown).with_transfer_confirmed(quote);
    pays(&w, &mut wallet, confirmed, "lno1first").await;
}

#[tokio::test]
async fn test_contact_destination_preview_refuses_a_short_orphan_window() {
    // An orphan window below the method's floor: the preview refuses it as the payment does
    // (Dispatch spec 10.2).
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    let floor = paykit_sdk::orphan_floor_s(&Rail::declaration(&*w.rail));
    let short = PayOptions::default().with_orphan_after_s(floor - 1);
    let previewed = preview_refused(&w, &mut wallet, short.clone()).await;
    let paid = payment_refused(&w, &mut wallet, short).await;
    assert_eq!(previewed.to_string(), paid.to_string());
    let enough = PayOptions::default().with_orphan_after_s(floor);
    let shown = preview(&w, &mut wallet, enough).await.unwrap();
    assert_eq!(shown.payload.as_str(), "lno1first");
}
