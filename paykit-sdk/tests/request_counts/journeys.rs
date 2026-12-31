//! The other journeys of a wallet, counted as the core actions are: publishing public
//! Payment Endpoints and paying one, with and without the payee's Dispatch lookup and with
//! the payer's own Dispatch unreachable; publishing a Private Payment List; an Allowance
//! proposed, accepted and paid under; Billing Periods paid by hand; the payer's follow-ups until the receipt is visible;
//! a restore; and an app's enrolment. Each runs the setup of its journey in
//! `tests/journeys/` and counts its steps on both backends, unless its `what:` line says
//! otherwise. Three more count the Homeserver calls those leave out: the join of an app that
//! publishes its app record, a payee with three apps whose public endpoints are read, then
//! paid right after, and the first receive after a load of a wallet that publishes its app
//! record.

use std::collections::{BTreeMap, BTreeSet};

use futures_util::future::join;
use paykit_lib::allowances::AllowanceTerms;
use paykit_lib::bodies::{ListEndpoint, RequestDestination};
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::identifiers::{PaymentEndpointIdentifier, PaymentEndpointPayload};
use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_lib::{Asset, Decimal, PaymentAmount, PaymentReference};
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitConfig, PaymentMode, ReceiptsOf,
    ReconcileFinish, RequestDraft, RequestRef, UnrequestedPayment,
};
use pubky_dispatch_client::app::{AppConfig, UserConfirmed};
use pubky_dispatch_core::enc::zbase32_encode;
use pubky_dispatch_core::records::app_record_path;

use crate::cache_states::warm_up;
use crate::calls::{Call, CallKind, Callee};
use crate::decorators::path_identity;
use crate::lab::{admit_each_other, on_both_backends, Lab, Parties};
use crate::many_at_once::{answers, asks_due, send_on};
use crate::report::Action;
use crate::scenarios::{invoice, paid, read_all, receive_after_load, request_received};
use crate::targets::{cost_at, Upto};
use crate::TestResult;

const SET_PUBLIC_ENDPOINTS: Action = Action {
    name: "set_public_endpoints",
    what: "the shop, which publishes its app record, sets one public Payment Endpoint (Paykit::set_public_endpoints)",
    window: false,
    store_bytes_vary: false,
};
const PAY_PUBLIC_ENDPOINT: Action = Action {
    name: "pay_public_endpoint",
    what: "the wallet pays the shop's public endpoint without a request, the user having chosen it as public; the payee's Dispatch answers the lookup of its identity.json before handoff; clock: 11 minutes after the wallet read the shop's public endpoints, so its copies of the shop's identity.json and of its own lists are older than 10 minutes",
    window: false,
    store_bytes_vary: false,
};
const PAY_PUBLIC_ENDPOINT_WITHOUT_LOOKUP: Action = Action {
    name: "pay_public_endpoint_without_lookup",
    what: "as pay_public_endpoint, but the shop's Dispatch can't be reached for the lookup of its identity.json, and the user confirms the Homeserver's copy alone (PayOptions::with_unconfirmed_identity_confirmed); clock: 11 minutes after pay_public_endpoint",
    window: false,
    store_bytes_vary: false,
};
const PAY_PUBLIC_ENDPOINT_DISPATCH_UNREACHABLE: Action = Action {
    name: "pay_public_endpoint_dispatch_unreachable",
    what: "the wallet pays the shop's public endpoint without a request while its own Dispatch can't be reached: it hands off with the deny list and identity.json copies it holds, and leaves the attempt to be recorded later (Paykit spec 8.4); clock: right after the wallet read its feed",
    window: false,
    store_bytes_vary: false,
};
const RECORD_PUBLIC_PAYMENT_LATE: Action = Action {
    name: "record_public_payment_late",
    what: "once its Dispatch can be reached again, the wallet's Paykit::resume_payments records the attempt pay_public_endpoint_dispatch_unreachable handed off, through Transport::send_before; clock: right after it",
    window: false,
    store_bytes_vary: false,
};
const PUBLISH_LIST_TO: Action = Action {
    name: "publish_list_to",
    what: "the shop publishes its Private Payment List to a payer it has sent to before (Paykit::publish_list_to)",
    window: false,
    store_bytes_vary: true,
};
const PROPOSE_ALLOWANCE: Action = Action {
    name: "propose_allowance",
    what: "the wallet proposes an Allowance it will execute to a seller it has paid before (Paykit::propose_executable_allowance)",
    window: false,
    store_bytes_vary: true,
};
const ACCEPT_ALLOWANCE: Action = Action {
    name: "accept_allowance",
    what: "the shop, having received the wallet's proposal, accepts it (Paykit::accept_allowance)",
    window: false,
    store_bytes_vary: false,
};
const PAY_UNDER_ALLOWANCE: Action = Action {
    name: "pay_under_allowance",
    what: "an automatic payment: the wallet receives a one-time request of the shop and pays it under the Allowance it executes (Paykit::pay_under_allowance), its proof in the background",
    window: false,
    store_bytes_vary: true,
};
const PAY_PERIOD_UNDER_ALLOWANCE: Action = Action {
    name: "pay_period_under_allowance",
    what: "the wallet pays the first Billing Period of an hourly subscription it accepted under the Allowance (Paykit::pay_period_under_allowance); clock: at the period's start",
    window: false,
    store_bytes_vary: true,
};
const PAY_AGAIN_UNDER_ALLOWANCE: Action = Action {
    name: "pay_again_under_allowance",
    what: "an automatic payment of a warm wallet: it pays another one-time request of the shop, already received, under the Allowance it has paid under before (Paykit::pay_under_allowance), its proof in the background",
    window: false,
    store_bytes_vary: true,
};
const PAY_LATER_PERIOD_UNDER_ALLOWANCE: Action = Action {
    name: "pay_later_period_under_allowance",
    what: "the wallet pays the second Billing Period of the subscription of pay_period_under_allowance, the first one paid (Paykit::pay_period_under_allowance); clock: at the period's start, right after the wallet paid a one-time request of the shop, so its copies are fresh",
    window: false,
    store_bytes_vary: true,
};
const PAY_FIRST_PERIOD_BY_HAND: Action = Action {
    name: "pay_first_period_by_hand",
    what: "the user pays the first Billing Period of an hourly subscription the wallet accepted from a seller it paid before (Paykit::pay_period); clock: at the period's start, right after the acceptance",
    window: false,
    store_bytes_vary: true,
};
const PAY_LATER_PERIOD_BY_HAND: Action = Action {
    name: "pay_later_period_by_hand",
    what: "the user pays the second Billing Period of the subscription of pay_first_period_by_hand, the first one paid (Paykit::pay_period); clock: at the period's start, right after the wallet paid a one-time request of the seller, so its copies are fresh",
    window: false,
    store_bytes_vary: true,
};
const PAY_OLD_PERIOD_BY_HAND: Action = Action {
    name: "pay_old_period_by_hand",
    what: "the user pays a Billing Period of the subscription of pay_first_period_by_hand that is more than 30 days old and of which the wallet has no record, while none of its records was ever moved to the Homeserver (Paykit::pay_period); clock: right after the wallet paid a one-time request of the seller, so its copies are fresh and that payment's writes are past what it has read of its feed",
    window: false,
    store_bytes_vary: true,
};
const PREVIEW_SUBSCRIPTION_DESTINATION: Action = Action {
    name: "preview_subscription_destination",
    what: "the wallet lists where the first Billing Period of an hourly subscription it received from a seller it paid before, and hasn't accepted yet, can be paid (Paykit::period_destination_preview); clock: at the period's start, right after the wallet received the request",
    window: false,
    store_bytes_vary: true,
};
const ACCEPT_SUBSCRIPTION: Action = Action {
    name: "accept_subscription",
    what: "the user accepts the subscription of preview_subscription_destination by hand (Paykit::accept_subscription); clock: right after it",
    window: false,
    store_bytes_vary: true,
};
const APPROVE_AND_PAY_FIRST_PERIOD: Action = Action {
    name: "approve_and_pay_first_period",
    what: "one approval of the user accepts an hourly subscription and pays its first Billing Period, as preview_subscription_destination, accept_subscription and then Paykit::pay_period naming the destination shown, one right after the other; as from the bindings, no call waits for its messages: the acceptance goes to the seller beside the payment, and the proof after it; clock: at the period's start, right after the wallet received the request",
    window: false,
    store_bytes_vary: true,
};
const PAY_REQUEST_UNTIL_RECEIPT_VISIBLE: Action = Action {
    name: "pay_request_until_receipt_visible",
    what: "the wallet pays a request of a seller it paid before, the shop takes the proof, verifies and confirms it, and the wallet receives the receipt: the payer's follow-ups and the payee's handling, until the receipt is visible to the payer",
    window: false,
    store_bytes_vary: true,
};
const RESTORE_AND_RECONCILE: Action = Action {
    name: "restore_and_reconcile",
    what: "the wallet, backed up holding an open request, is restored from that backup on a new handle and store (Paykit::restore), reads its feed, reconciles and ends reconciling",
    window: false,
    store_bytes_vary: false,
};
const APPROVE_APP: Action = Action {
    name: "approve_app",
    what: "enrolment, the signer's part: the payer's signer reviews and approves its new wallet app, and notes the approval delivered",
    window: false,
    store_bytes_vary: true,
};
const JOIN_APP: Action = Action {
    name: "join_app",
    what: "enrolment, the app's part: the approved wallet joins (Paykit::join) and reads its feed until its first listing is done; clock: 1 second after approve_app",
    window: false,
    store_bytes_vary: false,
};
const JOIN_PUBLISHING_APP: Action = Action {
    name: "join_publishing_app",
    what: "as join_app, but the app is the seller's shop, which holds paykit_pay, paykit_request and paykit_manage_contacts and publishes its app record on its Homeserver; clock: 1 second after its signer approved it, which is not counted",
    window: false,
    store_bytes_vary: false,
};
const READ_PUBLIC_ENDPOINTS: Action = Action {
    name: "read_public_endpoints",
    what: "the wallet reads the public Payment Endpoints of a seller with three apps holding paykit_request and paykit_manage_contacts (Paykit::public_endpoints): the shop, which publishes its app record with one endpoint, the stall, which publishes its app record with none, and the till, which publishes no app record; clock: right after the shop set its endpoint",
    window: false,
    store_bytes_vary: false,
};
const PAY_PUBLIC_ENDPOINT_SEVERAL_APPS: Action = Action {
    name: "pay_public_endpoint_several_apps",
    what: "as pay_public_endpoint, but to the seller with three apps of read_public_endpoints; clock: right after read_public_endpoints, so the wallet's copy of the seller's identity.json is fresh",
    window: false,
    store_bytes_vary: false,
};
const RECEIVE_AFTER_LOAD_PUBLISHING: Action = Action {
    name: "receive_after_load_publishing",
    what: "as receive_after_load, but the wallet publishes its app record on its Homeserver",
    window: false,
    store_bytes_vary: false,
};

/// Older than the 10 minutes a copy of an `identity.json` or of the lists counts as fresh
/// (Paykit spec 7.2, 8.1).
const STALE_MS: u64 = 11 * 60_000;

#[tokio::test]
async fn test_request_counts_public_endpoint_matches_observed() -> TestResult {
    on_both_backends(public_endpoint).await
}

#[tokio::test]
async fn test_request_counts_public_endpoint_offline_matches_observed() -> TestResult {
    on_both_backends(public_endpoint_offline).await
}

#[tokio::test]
async fn test_request_counts_private_list_matches_observed() -> TestResult {
    on_both_backends(private_list).await
}

#[tokio::test]
async fn test_request_counts_allowance_matches_observed() -> TestResult {
    on_both_backends(allowance).await
}

#[tokio::test]
async fn test_request_counts_periods_by_hand_match_observed() -> TestResult {
    on_both_backends(periods_by_hand).await
}

#[tokio::test]
async fn test_request_counts_subscription_approval_steps_match_observed() -> TestResult {
    on_both_backends(approval_steps).await
}

#[tokio::test]
async fn test_request_counts_subscription_approval_matches_observed() -> TestResult {
    on_both_backends(approval).await
}

#[tokio::test]
async fn test_request_counts_follow_ups_until_receipt_match_observed() -> TestResult {
    on_both_backends(until_receipt).await
}

#[tokio::test]
async fn test_request_counts_restore_matches_observed() -> TestResult {
    on_both_backends(restore).await
}

#[tokio::test]
async fn test_request_counts_enrolment_matches_observed() -> TestResult {
    on_both_backends(enrolment).await
}

#[tokio::test]
async fn test_request_counts_publishing_join_matches_observed() -> TestResult {
    on_both_backends(publishing_join).await
}

#[tokio::test]
async fn test_request_counts_public_endpoint_several_apps_matches_observed() -> TestResult {
    on_both_backends(public_endpoint_several_apps).await
}

#[tokio::test]
async fn test_request_counts_receive_after_load_publishing_matches_observed() -> TestResult {
    on_both_backends(async |lab: &Lab| {
        Box::pin(receive_after_load(
            lab,
            &RECEIVE_AFTER_LOAD_PUBLISHING,
            publishes_record(),
        ))
        .await
    })
    .await
}

fn endpoints(
    id: &str,
    payload: &str,
) -> TestResult<BTreeMap<PaymentEndpointIdentifier, PaymentEndpointPayload>> {
    Ok([(
        PaymentEndpointIdentifier::new(id)?,
        PaymentEndpointPayload::new(payload)?,
    )]
    .into_iter()
    .collect())
}

/// The reusable endpoints of a Private Payment List.
pub fn list(
    id: &str,
    payload: &str,
) -> TestResult<BTreeMap<PaymentEndpointIdentifier, ListEndpoint>> {
    let single_use = false;
    Ok(endpoints(id, payload)?
        .into_iter()
        .map(|(id, payload)| {
            (
                id,
                ListEndpoint {
                    payload,
                    single_use,
                },
            )
        })
        .collect())
}

/// The config of an app that publishes its app record.
fn publishes_record() -> PaykitConfig {
    PaykitConfig::default().with_app(AppConfig {
        publishes_record: true,
        ..AppConfig::default()
    })
}

/// A payer's wallet and a seller's shop that publishes its app record, admitting each
/// other, as in the public endpoint journey.
fn publishing() -> TestResult<Parties> {
    Ok(Parties {
        admit: true,
        wallet: AppScopes::new().pay().manage_contacts().build()?,
        shop: AppScopes::new().request().manage_contacts().build()?,
        shop_config: publishes_record(),
    })
}

/// A payment of 0.001 btc to `seller`'s public endpoint `btc-lightning-bolt12`, which the
/// user chose as public.
fn public_payment(seller: [u8; 32], options: PayOptions) -> TestResult<UnrequestedPayment> {
    let amount = PaymentAmount {
        asset: Asset::new("btc")?,
        value: Decimal::new("0.001")?,
    };
    Ok(UnrequestedPayment::new(seller, amount).with_options(
        options
            .with_endpoint(PaymentEndpointIdentifier::new("btc-lightning-bolt12")?)
            .with_mode(PaymentMode::Public(UserConfirmed::new())),
    ))
}

/// The shop sets a public endpoint, and the wallet reads it.
async fn published(lab: &Lab, wallet: &mut Paykit, shop: &mut Paykit) -> TestResult {
    let tips = endpoints("btc-lightning-bolt12", "lno1tips")?;
    Box::pin(lab.measure(&SET_PUBLIC_ENDPOINTS, async {
        Ok(Box::pin(shop.set_public_endpoints(tips.clone(), None)).await?)
    }))
    .await?;
    assert_eq!(shop.own_public_endpoints()?, tips);
    let listed = Box::pin(wallet.public_endpoints(&shop.identity(), None)).await?;
    assert_eq!(listed.endpoints.len(), 1, "{listed:?}");
    Ok(())
}

/// The shop publishes a public endpoint; the wallet pays it with the lookup answering
/// before handoff, then again without the lookup.
async fn public_endpoint(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout_with(publishing()?)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    let seller = shop.identity();
    Box::pin(published(lab, wallet, shop)).await?;

    lab.world.advance_ms(STALE_MS);
    let outcome = Box::pin(lab.measure(&PAY_PUBLIC_ENDPOINT, async {
        let payment = public_payment(seller, PayOptions::default())?;
        Ok(Box::pin(wallet.pay_without_request(payment))
            .await
            .outcome?)
    }))
    .await?;
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    lookup_answer_taken_before_pay(lab, &seller)?;
    lookup_has_no_round_of_its_own(lab, &seller)?;
    Box::pin(shop.receive(None)).await?;
    Box::pin(wallet.receive(None)).await?;

    // The shop's Dispatch can't be reached for the lookup: the user confirms the
    // Homeserver's copy of the shop's identity.json alone (Dispatch spec 4.3).
    lab.world.advance_ms(STALE_MS);
    lab.world
        .unreachable("GET", &format!("/v1/{}/identity", zbase32_encode(&seller)));
    let outcome = Box::pin(lab.measure(&PAY_PUBLIC_ENDPOINT_WITHOUT_LOOKUP, async {
        let confirmed =
            PayOptions::default().with_unconfirmed_identity_confirmed(UserConfirmed::new());
        let payment = public_payment(seller, confirmed)?;
        Ok(Box::pin(wallet.pay_without_request(payment))
            .await
            .outcome?)
    }))
    .await?;
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(lab.world.faults_left(), 0, "the lookup was never sent");

    // Paykit spec 14 compares the sequential requests before handoff with and without the
    // lookup: it runs beside the other reads and adds none (Dispatch spec 4.3, "No added
    // latency"). Here the lookup is still sent, and fails in the round it would have been
    // answered in, so both actions hold it in the same place: this comparison shows only that
    // its answer adds no round, and `lookup_has_no_round_of_its_own` above shows that the
    // lookup itself adds none.
    let [with, without] =
        [&PAY_PUBLIC_ENDPOINT, &PAY_PUBLIC_ENDPOINT_WITHOUT_LOOKUP].map(|action| {
            lab.text_of(action.name)
                .and_then(|text| cost_at(&text, Upto::MoneyCanMove))
        });
    let (with, without) = (
        with.ok_or("pay_public_endpoint has no handoff")?,
        without.ok_or("pay_public_endpoint_without_lookup has no handoff")?,
    );
    assert!(
        with.rounds <= without.rounds,
        "the lookup's answer adds sequential requests before handoff: {with} with it, \
         {without} without"
    );
    Ok(())
}

/// Paykit spec 14, "Paying a public endpoint": the lookup adds no sequential request before
/// handoff. In `pay_public_endpoint`, the SDK sent the lookup of the shop's `identity.json`
/// at its Dispatch beside a read of the shop's Homeserver, before the rail's `pay` was
/// entered (`money_can_move`).
fn lookup_has_no_round_of_its_own(lab: &Lab, seller: &[u8; 32]) -> TestResult {
    let calls = lab
        .calls_of(PAY_PUBLIC_ENDPOINT.name)
        .ok_or("pay_public_endpoint was not measured")?;
    let lookup = format!("/v1/{}/identity", zbase32_encode(seller));
    lookup_sent_beside_a_homeserver_read(&calls, &lookup)
        .map_err(|error| format!("pay_public_endpoint: {error}").into())
}

/// Whether every lookup `GET <lookup>` at a counterparty's Dispatch in `calls` was sent
/// before the rail's `pay` was entered, at the same virtual time as a read of that
/// counterparty's Homeserver also sent before `pay`: the reads the payer makes anyway, beside
/// which the lookup runs (Dispatch spec 4.3, "No added latency"). Requests sent at one virtual
/// time share a round, so such a lookup sits in no round of its own before handoff, and at
/// least one lookup must have been sent.
///
/// What the record can't show is what each later request waited for. On the virtual clock
/// the lookup and the read beside it are answered together, so a request that waits for the
/// lookup is sent no later than one that waits for the read. That costs no round only when
/// the payment waits for that read anyway: if the read beside the lookup were one nothing
/// waits for, a request held for the lookup's answer would add a round this check can't see.
fn lookup_sent_beside_a_homeserver_read(calls: &[Call], lookup: &str) -> Result<(), String> {
    let pay = calls
        .iter()
        .find(|call| matches!(call.kind, CallKind::Rail { method: "pay", .. }))
        .ok_or("the rail's pay was never entered")?;
    let payee_files = format!("/{}/", path_identity(lookup));
    let is_lookup = |call: &&Call| {
        matches!(&call.kind, CallKind::Net(net)
            if net.callee == Callee::PeerDispatch && net.method == "GET" && net.path == lookup)
    };
    let mut lookups = calls.iter().filter(is_lookup).peekable();
    if lookups.peek().is_none() {
        return Err(format!("no lookup GET {lookup} at the payee's Dispatch"));
    }
    for sent in lookups {
        if sent.at.seq > pay.at.seq {
            return Err(format!(
                "the lookup was sent at {} ms, after the SDK entered the rail's pay at {} ms",
                sent.at.ms, pay.at.ms
            ));
        }
        let beside_a_read = calls.iter().any(|call| {
            call.at.ms == sent.at.ms
                && call.at.seq < pay.at.seq
                && matches!(&call.kind, CallKind::Net(net)
                    if net.callee == Callee::PeerHomeserver
                        && net.method == "GET"
                        && net.path.starts_with(&payee_files))
        });
        if !beside_a_read {
            return Err(format!(
                "the lookup was sent at {} ms in a round of its own: no read of the payee's \
                 Homeserver went out beside it before the rail's pay",
                sent.at.ms
            ));
        }
    }
    Ok(())
}

/// Paykit spec 14, "Paying a public endpoint": verify that the lookup answered before
/// handoff. In `pay_public_endpoint`, the SDK took the `200` answer of the lookup of the
/// shop's `identity.json` at its Dispatch before the rail's `pay` was entered
/// (`money_can_move`).
fn lookup_answer_taken_before_pay(lab: &Lab, seller: &[u8; 32]) -> TestResult {
    let calls = lab
        .calls_of(PAY_PUBLIC_ENDPOINT.name)
        .ok_or("pay_public_endpoint was not measured")?;
    let lookup = format!("/v1/{}/identity", zbase32_encode(seller));
    answer_taken_before_pay(&calls, &lookup)
        .map_err(|error| format!("pay_public_endpoint: {error}").into())
}

/// Whether the SDK took the `200` answer of every lookup `GET <lookup>` at a counterparty's
/// Dispatch in `calls` before it entered the rail's `pay`, by the order of their stamps, and
/// sent at least one. Every lookup, not only the first: a lookup sent again whose answer
/// the SDK took only after `pay` fails, as does one answered other than `200`.
///
/// What the record shows: a request runs on a task of its own, but the decorator stamps its
/// answer in the future the SDK awaits, as that future completes for the SDK, once the
/// answer is in and its round's latency has passed (`decorators.rs`). So a lookup the SDK
/// sent early but awaited only after `pay` has its answer stamped after `pay`, or never. What
/// the SDK then did with the answer it took, whether its destination check acted on it, is
/// not in the record: showing that would need a hook in the SDK itself.
fn answer_taken_before_pay(calls: &[Call], lookup: &str) -> Result<(), String> {
    let requests: Vec<_> = calls
        .iter()
        .filter_map(|call| match &call.kind {
            CallKind::Net(net)
                if net.callee == Callee::PeerDispatch
                    && net.method == "GET"
                    && net.path == lookup =>
            {
                Some(net)
            }
            _ => None,
        })
        .collect();
    if requests.is_empty() {
        return Err(format!("no lookup GET {lookup} at the payee's Dispatch"));
    }
    let pay = calls
        .iter()
        .find(|call| matches!(call.kind, CallKind::Rail { method: "pay", .. }))
        .ok_or("the rail's pay was never entered")?;
    for request in requests {
        let answer = request
            .answer
            .as_ref()
            .ok_or("the SDK never took the lookup's answer")?;
        if answer.outcome != "200" {
            return Err(format!(
                "the lookup was answered {}, not 200",
                answer.outcome
            ));
        }
        if answer.at.seq > pay.at.seq {
            return Err(format!(
                "the SDK took the lookup's answer at {} ms, after it entered the rail's pay at \
                 {} ms",
                answer.at.ms, pay.at.ms
            ));
        }
    }
    Ok(())
}

/// The wallet pays the shop's public endpoint while its own Dispatch can't be reached, and
/// records the attempt once it can.
async fn public_endpoint_offline(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout_with(publishing()?)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    let seller = shop.identity();
    Box::pin(published(lab, wallet, shop)).await?;
    // Fresh copies of the lists and of the wallet's own identity.json, which a handoff
    // without the Dispatch needs.
    Box::pin(wallet.receive(None)).await?;

    // Every request of the payment to the wallet's own Dispatch fails to connect: the
    // payment sends two, both claim reads, one before the handoff and one after it, and
    // the faults left over are checked to be none.
    let payer = zbase32_encode(&wallet.identity());
    for _ in 0..2 {
        lab.world.unreachable("GET", &format!("/v1/{payer}/"));
    }
    let outcome = Box::pin(
        lab.measure(&PAY_PUBLIC_ENDPOINT_DISPATCH_UNREACHABLE, async {
            let payment = public_payment(seller, PayOptions::default())?;
            Ok(Box::pin(wallet.pay_without_request(payment))
                .await
                .outcome?)
        }),
    )
    .await?;
    assert!(
        matches!(outcome, PayOutcome::PaidOutcomeUnwritten { .. }),
        "{outcome:?}"
    );
    assert_eq!(lab.world.faults_left(), 0);

    let outcomes = Box::pin(lab.measure(&RECORD_PUBLIC_PAYMENT_LATE, async {
        Ok(Box::pin(wallet.resume_payments()).await?)
    }))
    .await?;
    let text = lab
        .text_of(RECORD_PUBLIC_PAYMENT_LATE.name)
        .ok_or("record_public_payment_late was not measured")?;
    assert!(text.contains("(first send)"), "{outcomes:?}\n{text}");
    Ok(())
}

/// A seller with three apps, of which one publishes a public endpoint: the wallet reads its
/// public endpoints, then pays that endpoint right after.
async fn public_endpoint_several_apps(lab: &Lab) -> TestResult {
    let mut payer = Box::pin(lab.enroll("payer")).await?;
    let mut seller = Box::pin(lab.enroll("seller")).await?;
    let wallet_scopes = AppScopes::new().pay().manage_contacts().build()?;
    let (mut wallet, _) = Box::pin(lab.join(&mut payer, "wallet", wallet_scopes)).await?;
    let mut apps = Vec::new();
    for (app, config) in [
        ("shop", publishes_record()),
        ("stall", publishes_record()),
        ("till", PaykitConfig::default()),
    ] {
        let scopes = AppScopes::new().request().manage_contacts().build()?;
        let (joined, _) = Box::pin(lab.join_with(&mut seller, app, scopes, config)).await?;
        apps.push(joined);
    }
    let shop = apps.first_mut().ok_or("the seller has no shop")?;
    Box::pin(admit_each_other(&mut wallet, shop)).await?;
    let tips = endpoints("btc-lightning-bolt12", "lno1tips")?;
    Box::pin(shop.set_public_endpoints(tips.clone(), None)).await?;
    let (seller_id, shop_app) = (shop.identity(), shop.app_id());

    let listed = Box::pin(lab.measure(&READ_PUBLIC_ENDPOINTS, async {
        Ok(Box::pin(wallet.public_endpoints(&seller_id, None)).await?)
    }))
    .await?;
    // The stall's record is usable and lists no endpoints, and the till has no record, so no
    // app fails and the one endpoint is the shop's (Paykit spec 4).
    assert!(listed.failures.is_empty(), "{listed:?}");
    assert_eq!(listed.endpoints.len(), 1, "{listed:?}");
    let shop_tips: BTreeMap<_, _> = listed
        .endpoints
        .iter()
        .filter(|endpoint| endpoint.app_id == shop_app)
        .map(|endpoint| (endpoint.endpoint_id.clone(), endpoint.payload.clone()))
        .collect();
    assert_eq!(shop_tips, tips, "{listed:?}");
    // One read of each app record the seller's identity.json lists. Only the reads of the
    // seller's app records count: an own-record upkeep the wallet runs is not this read.
    let calls = lab
        .calls_of(READ_PUBLIC_ENDPOINTS.name)
        .ok_or("read_public_endpoints was not measured")?;
    // Each app's record path (Dispatch spec 3.4) and the answer its read should get.
    let expected: BTreeMap<String, &str> = apps
        .iter()
        .zip(["found", "found", "missing"])
        .map(|(app, outcome)| {
            let path = format!(
                "/{}{}",
                zbase32_encode(&seller_id),
                app_record_path(&app.app_id())
            );
            (path, outcome)
        })
        .collect();
    let reads: Vec<(&str, &str)> = calls
        .iter()
        .filter_map(|call| match &call.kind {
            CallKind::Net(net)
                if net.callee == Callee::PeerHomeserver
                    && net.method == "GET"
                    && expected.contains_key(&net.path) =>
            {
                let outcome = net
                    .answer
                    .as_ref()
                    .map_or("unanswered", |answer| answer.outcome.as_str());
                Some((net.path.as_str(), outcome))
            }
            _ => None,
        })
        .collect();
    let distinct: BTreeSet<&str> = reads.iter().map(|(path, _)| *path).collect();
    assert_eq!(
        (reads.len(), distinct.len()),
        (apps.len(), apps.len()),
        "read_public_endpoints read the seller's app records {} times, {} of them distinct, \
         for {} apps",
        reads.len(),
        distinct.len(),
        apps.len()
    );
    // An empty record and a missing one both give no endpoint and no failure, so only the
    // reads tell the stall's published record from the till's absent one.
    let answered: BTreeMap<String, &str> = reads
        .iter()
        .map(|(path, outcome)| ((*path).to_owned(), *outcome))
        .collect();
    assert_eq!(
        answered, expected,
        "read_public_endpoints: the shop's and the stall's app records are found, the till's \
         is missing"
    );

    let outcome = Box::pin(lab.measure(&PAY_PUBLIC_ENDPOINT_SEVERAL_APPS, async {
        let payment = public_payment(seller_id, PayOptions::default())?;
        Ok(Box::pin(wallet.pay_without_request(payment))
            .await
            .outcome?)
    }))
    .await?;
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    // Paykit spec 14, "Paying a public endpoint": the lookup answered before handoff. The
    // pay holds a fresh copy of the seller's identity.json, whose lookup read_public_endpoints
    // sent, so the check runs over the calls of both actions.
    let lookup = format!("/v1/{}/identity", zbase32_encode(&seller_id));
    let mut both = calls;
    both.extend(
        lab.calls_of(PAY_PUBLIC_ENDPOINT_SEVERAL_APPS.name)
            .ok_or("pay_public_endpoint_several_apps was not measured")?,
    );
    answer_taken_before_pay(&both, &lookup)
        .map_err(|error| format!("pay_public_endpoint_several_apps: {error}"))?;
    Ok(())
}

/// The shop publishes its Private Payment List to a payer it has sent to before.
async fn private_list(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(true)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    Box::pin(warm_up(wallet, shop)).await?;
    let payer = wallet.identity();
    Box::pin(lab.measure(&PUBLISH_LIST_TO, async {
        Ok(
            Box::pin(shop.publish_list_to(payer, list("btc-lightning-bolt12", "lno1shop")?))
                .await?,
        )
    }))
    .await?;
    let read = Box::pin(wallet.receive(None)).await?;
    assert!(!read.applied.is_empty(), "{read:?}");
    Ok(())
}

/// Allowance terms in btc: 0.001 in all, 0.0001 to 0.0005 a payment, no period limits.
fn terms() -> TestResult<AllowanceTerms> {
    Ok(AllowanceTerms::from_json(&serde_json::json!({
        "asset": "btc",
        "lifetime_amount_limit": "0.001",
        "per_payment_amount": { "minimum": "0.0001", "maximum": "0.0005" },
        "period_limits": [],
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))?)
}

/// An hourly request for 0.00025 btc from now, and its first three Billing Periods.
fn hourly(lab: &Lab) -> TestResult<(RequestDraft, [PeriodRef; 3])> {
    const DAY_MS: u64 = 86_400_000;
    let start = lab.world.now_ms() / 1000 * 1000;
    let recurrence = Recurrence::new(AnchoredRule::new(start, 1, Unit::Hour)?, start, None)?;
    let periods: Vec<PeriodRef> = recurrence
        .periods(3)?
        .into_iter()
        .map(PeriodRef::from)
        .collect();
    let periods = periods
        .try_into()
        .map_err(|_| "the recurrence has no three periods")?;
    let draft = RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("0.00025")?,
        },
        PaymentReference::new("hourly-subscription")?,
        RequestDestination::Endpoints(endpoints("btc-lightning-bolt11", "lnbc-subscription")?),
    )
    .with_proposal_expires_at_ms(start + DAY_MS)
    .with_recurrence(recurrence);
    Ok((draft, periods))
}

/// The wallet proposes an Allowance and the shop accepts it; the wallet then pays a
/// one-time request under it, and a Billing Period of a subscription accepted under it, and
/// then another of each. The five payments come to the Allowance's whole lifetime limit.
async fn allowance(lab: &Lab) -> TestResult {
    let parties = Parties {
        admit: true,
        wallet: AppScopes::new()
            .pay()
            .allowance_execute()
            .manage_contacts()
            .build()?,
        shop: AppScopes::new()
            .request()
            .allowance()
            .manage_contacts()
            .build()?,
        shop_config: PaykitConfig::default(),
    };
    let mut checkout = Box::pin(lab.checkout_with(parties)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    // The method's history answers for the payer's account, which an executor reads
    // before it pays under an Allowance (Paykit spec 8.3).
    lab.fake_rail.set_history_payer(wallet.identity());
    Box::pin(warm_up(wallet, shop)).await?;

    let seller = shop.identity();
    let proposed = Box::pin(lab.measure(&PROPOSE_ALLOWANCE, async {
        Ok(
            Box::pin(wallet.propose_executable_allowance(seller, terms()?, UserConfirmed::new()))
                .await?,
        )
    }))
    .await?;
    Box::pin(read_all(shop)).await?;
    let offer = Box::pin(shop.allowances())
        .await?
        .into_iter()
        .find(|view| view.allowance_id == proposed.allowance_id)
        .ok_or("the proposal never reached the shop")?;
    Box::pin(lab.measure(&ACCEPT_ALLOWANCE, async {
        Ok(Box::pin(shop.accept_allowance(&offer.record)).await?)
    }))
    .await?;
    Box::pin(read_all(wallet)).await?;
    let key = proposed.record;
    Box::pin(wallet.resume_allowance_executor(&key)).await?;

    let draft = invoice("0.0003", "automatic", "lnbc-automatic")?
        .with_proposal_expires_at_ms(lab.world.now_ms() + 7 * 86_400_000);
    let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await?;
    let request = sent.request.ok_or("the request was not recorded")?;
    let outcome = Box::pin(lab.measure(&PAY_UNDER_ALLOWANCE, async {
        Box::pin(wallet.receive(None)).await?;
        Ok(Box::pin(wallet.pay_under_allowance(&request, &key))
            .await
            .outcome?)
    }))
    .await?;
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    Box::pin(shop.receive(None)).await?;
    Box::pin(wallet.receive(None)).await?;

    let (draft, [first, second, _]) = hourly(lab)?;
    let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await?;
    let subscription = sent.request.ok_or("the request was not recorded")?;
    Box::pin(wallet.receive(None)).await?;
    Box::pin(wallet.accept_subscription_under_allowance(&subscription, &key)).await?;
    Box::pin(shop.receive(None)).await?;
    Box::pin(lab.measure(
        &PAY_PERIOD_UNDER_ALLOWANCE,
        period_paid_under(wallet, &subscription, &first),
    ))
    .await?;

    let request = Box::pin(small_request_received(lab, wallet, shop, "automatic-2")).await?;
    Box::pin(lab.measure(
        &PAY_AGAIN_UNDER_ALLOWANCE,
        paid_under(wallet, &request, &key),
    ))
    .await?;

    lab.world
        .advance_ms(second.starts_at.saturating_sub(first.starts_at));
    let request = Box::pin(small_request_received(lab, wallet, shop, "automatic-3")).await?;
    Box::pin(paid_under(wallet, &request, &key)).await?;
    Box::pin(shop.receive(None)).await?;
    Box::pin(wallet.receive(None)).await?;
    Box::pin(lab.measure(
        &PAY_LATER_PERIOD_UNDER_ALLOWANCE,
        period_paid_under(wallet, &subscription, &second),
    ))
    .await
}

/// The shop takes what the wallet sent it, then sends a request of the least amount the
/// Allowance of [`terms`] pays, and the wallet receives it.
async fn small_request_received(
    lab: &Lab,
    wallet: &mut Paykit,
    shop: &mut Paykit,
    reference: &str,
) -> TestResult<RequestRef> {
    Box::pin(shop.receive(None)).await?;
    let draft = invoice("0.0001", reference, "lnbc-automatic")?
        .with_proposal_expires_at_ms(lab.world.now_ms() + 7 * 86_400_000);
    let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await?;
    Box::pin(wallet.receive(None)).await?;
    Ok(sent.request.ok_or("the request was not recorded")?)
}

/// The wallet pays the one-time `request` under the Allowance whose record is `allowance`.
async fn paid_under(wallet: &mut Paykit, request: &RequestRef, allowance: &[u8; 32]) -> TestResult {
    let outcome = Box::pin(wallet.pay_under_allowance(request, allowance))
        .await
        .outcome?;
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    Ok(())
}

/// The wallet pays `period` of `subscription` under the Allowance it was accepted under.
async fn period_paid_under(
    wallet: &mut Paykit,
    subscription: &RequestRef,
    period: &PeriodRef,
) -> TestResult {
    let outcome = Box::pin(wallet.pay_period_under_allowance(subscription, period))
        .await
        .outcome?;
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    Ok(())
}

/// The user pays the first two Billing Periods of a subscription by hand, each at its start, and
/// the third more than 30 days later.
async fn periods_by_hand(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(true)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    Box::pin(warm_up(wallet, shop)).await?;
    let (draft, [first, second, third]) = hourly(lab)?;
    let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await?;
    let request = sent.request.ok_or("the request was not recorded")?;
    Box::pin(wallet.receive(None)).await?;
    Box::pin(wallet.accept_subscription(&request)).await?;
    Box::pin(shop.receive(None)).await?;
    Box::pin(lab.measure(
        &PAY_FIRST_PERIOD_BY_HAND,
        period_paid(wallet, &request, &first),
    ))
    .await?;
    Box::pin(shop.receive(None)).await?;
    Box::pin(wallet.receive(None)).await?;

    lab.world
        .advance_ms(second.starts_at.saturating_sub(first.starts_at));
    let other = Box::pin(request_received(wallet, shop, "order-2")).await?;
    Box::pin(paid(wallet, &other)).await?;
    Box::pin(shop.receive(None)).await?;
    Box::pin(wallet.receive(None)).await?;
    Box::pin(lab.measure(
        &PAY_LATER_PERIOD_BY_HAND,
        period_paid(wallet, &request, &second),
    ))
    .await?;

    lab.world
        .advance_ms(MOVED_AFTER_MS + 2 * (second.starts_at - first.starts_at));
    // What each app keeps up over a month is done before the wallet's copies are made fresh.
    Box::pin(shop.receive(None)).await?;
    let other = Box::pin(request_received(wallet, shop, "order-3")).await?;
    // The wallet's own writes are past what it has read of its feed, and the period is old enough
    // that its record may have moved since: it reads the history record too, once for the whole
    // payment (Paykit spec 6.1).
    Box::pin(paid(wallet, &other)).await?;
    Box::pin(lab.measure(
        &PAY_OLD_PERIOD_BY_HAND,
        period_paid(wallet, &request, &third),
    ))
    .await
}

/// The shop sends an hourly subscription to a warm wallet, which receives it: the request
/// and its first Billing Period.
async fn subscription_received(
    lab: &Lab,
    wallet: &mut Paykit,
    shop: &mut Paykit,
) -> TestResult<(RequestRef, PeriodRef)> {
    Box::pin(warm_up(wallet, shop)).await?;
    let (draft, [first, ..]) = hourly(lab)?;
    let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await?;
    let request = sent.request.ok_or("the request was not recorded")?;
    Box::pin(wallet.receive(None)).await?;
    Ok((request, first))
}

/// The user looks at where the first Billing Period of a new subscription can be paid, then
/// accepts it, each counted on its own.
async fn approval_steps(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(true)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    let (request, first) = Box::pin(subscription_received(lab, wallet, shop)).await?;
    let shown = Box::pin(lab.measure(&PREVIEW_SUBSCRIPTION_DESTINATION, async {
        Ok(
            Box::pin(wallet.period_destination_preview(&request, &first, PayOptions::default()))
                .await?,
        )
    }))
    .await?;
    assert_eq!(shown.len(), 1, "{shown:?}");
    Box::pin(lab.measure(&ACCEPT_SUBSCRIPTION, async {
        Ok(Box::pin(wallet.accept_subscription(&request)).await?)
    }))
    .await?;
    Ok(())
}

/// The user previews, accepts and pays the first Billing Period of a new subscription with one
/// approval: the three calls, counted as one action, their messages sent beside them.
async fn approval(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(true)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    let (request, first) = Box::pin(subscription_received(lab, wallet, shop)).await?;
    wallet.send_apart(true);
    Box::pin(lab.measure(&APPROVE_AND_PAY_FIRST_PERIOD, async {
        let shown =
            Box::pin(wallet.period_destination_preview(&request, &first, PayOptions::default()))
                .await?;
        let shown = shown.first().ok_or("nothing to pay was shown")?;
        Box::pin(wallet.accept_subscription(&request)).await?;
        let options = PayOptions::default()
            .with_list_app(shown.app_id)
            .with_endpoint(shown.endpoint_id.clone())
            .with_expected_payload_hash(shown.payload_hash)
            .with_expected_amount(shown.amount.clone());
        let acceptance = asks_due(wallet, Vec::new()).await?;
        assert_eq!(acceptance.len(), 1);
        let payment = Box::pin(wallet.pay_period(&request, &first, options));
        let (paid, answered) = join(payment, answers(acceptance)).await;
        let outcome = paid.outcome?;
        assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
        send_on(wallet, answered).await
    }))
    .await?;
    // Both messages arrived, whichever call they were noted by.
    Box::pin(shop.receive(None)).await?;
    let sales = Box::pin(shop.payee_activity()).await?;
    let sale = sales
        .iter()
        .find(|sale| sale.request_hash == Some(request.request_hash))
        .ok_or("the shop has no record of the subscription")?;
    assert_eq!(sale.status, PayeeStatus::Accepted, "{sale:?}");
    assert!(sale.periods.iter().all(|period| period.paid) && sale.periods.len() == 1);
    Ok(())
}

/// The wallet pays `period` of the subscription `request`, as its user taps Pay.
async fn period_paid(wallet: &mut Paykit, request: &RequestRef, period: &PeriodRef) -> TestResult {
    let outcome = Box::pin(wallet.pay_period(request, period, PayOptions::default()))
        .await
        .outcome?;
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    Ok(())
}

/// The wallet pays a request; the shop takes the proof, verifies and confirms it; the wallet
/// receives the receipt.
async fn until_receipt(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(true)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    Box::pin(warm_up(wallet, shop)).await?;
    let request = Box::pin(request_received(wallet, shop, "order-2")).await?;
    Box::pin(lab.measure(&PAY_REQUEST_UNTIL_RECEIPT_VISIBLE, async {
        Box::pin(paid(wallet, &request)).await?;
        Box::pin(shop.receive(None)).await?;
        let sale = Box::pin(shop.payee_activity())
            .await?
            .into_iter()
            .find(|sale| sale.request_hash == Some(request.request_hash))
            .ok_or("the shop has no record of the payment")?;
        assert!(Box::pin(shop.verify_payment(&sale.record)).await?.is_some());
        Box::pin(shop.confirm_payment(&sale.record))
            .await?
            .ok_or("the shop could not confirm the payment")?;
        Box::pin(wallet.receive(None)).await?;
        Ok(())
    }))
    .await?;
    let receipts = Box::pin(wallet.receipts(ReceiptsOf::Request(request))).await?;
    assert_eq!(receipts.len(), 1, "{receipts:?}");
    Ok(())
}

/// The wallet, backed up holding an open request, is restored on a new handle and
/// reconciles.
async fn restore(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(true)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    Box::pin(request_received(wallet, shop, "order-restore")).await?;
    let backup = Box::pin(wallet.backup()).await?;
    let payer = &checkout.payer;
    Box::pin(lab.measure(&RESTORE_AND_RECONCILE, async {
        let mut restored = Box::pin(lab.restore(payer, "wallet", &backup)).await?;
        // In reconcile mode a read that got to the end of the feed also reads the store's mark
        // of an owed listing: a finish counts only a read that owes none (Dispatch spec 8.2).
        for _ in 0..8 {
            Box::pin(restored.receive(None)).await?;
            if let ReconcileFinish::Done(report) = Box::pin(restored.finish_reconcile()).await? {
                let report = report.ok_or("nothing was to finish")?;
                assert!(report.doubtful.is_empty(), "{report:?}");
                return Ok(());
            }
        }
        Err("the restored wallet's reconciliation never finished".into())
    }))
    .await
}

/// The payer's signer approves a new wallet app, which then joins.
async fn enrolment(lab: &Lab) -> TestResult {
    let mut payer = Box::pin(lab.enroll_with_recorded_signer("payer")).await?;
    let scopes = AppScopes::new().pay().manage_contacts().build()?;
    let approval =
        Box::pin(lab.measure(&APPROVE_APP, lab.approve(&mut payer, "wallet", scopes))).await?;
    lab.world.advance_ms(1_000);
    let (wallet, _) = Box::pin(lab.measure(
        &JOIN_APP,
        lab.join_approved(&payer, approval, PaykitConfig::default()),
    ))
    .await?;
    assert_eq!(wallet.identity(), lab.world.identity("payer")?.public());
    Ok(())
}

/// The seller's signer approves a shop that pays, requests and publishes its app record,
/// which then joins.
async fn publishing_join(lab: &Lab) -> TestResult {
    let mut seller = Box::pin(lab.enroll("seller")).await?;
    let scopes = AppScopes::new().pay().request().manage_contacts().build()?;
    let approval = Box::pin(lab.approve(&mut seller, "shop", scopes)).await?;
    lab.world.advance_ms(1_000);
    let (shop, _) = Box::pin(lab.measure(
        &JOIN_PUBLISHING_APP,
        lab.join_approved(&seller, approval, publishes_record()),
    ))
    .await?;
    // The join publishes the record on the app's own Homeserver (Dispatch spec 12.1): a
    // read alone, or a write that failed, is not a publish.
    let calls = lab
        .calls_of(JOIN_PUBLISHING_APP.name)
        .ok_or("join_publishing_app was not measured")?;
    let record = format!(
        "/{}{}",
        zbase32_encode(&shop.identity()),
        app_record_path(&shop.app_id())
    );
    let published = calls.iter().any(|call| {
        matches!(&call.kind, CallKind::Net(net)
            if net.callee == Callee::OwnHomeserver
                && net.method == "PUT"
                && net.path == record
                && net.answer.as_ref().is_some_and(|answer| answer.outcome == "written"))
    });
    assert!(
        published,
        "join_publishing_app wrote no app record to the shop's own Homeserver"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::{NetAnswer, NetCall, Stamp};

    const LOOKUP: &str = "/v1/sellerpubkyid/identity";

    /// The lookup, sent at seq 1, its answer `outcome` taken at seq `answered`, if it was
    /// taken, and the rail's `pay` entered at seq 5.
    fn payment(answered: Option<u64>, outcome: &str) -> Vec<Call> {
        let lookup = Call {
            action: Some(0),
            at: Stamp { seq: 1, ms: 0 },
            kind: CallKind::Net(NetCall {
                caller: "wallet".into(),
                callee: Callee::PeerDispatch,
                method: "GET".into(),
                path: LOOKUP.into(),
                query: String::new(),
                long_poll_s: None,
                first_send: false,
                up: 0,
                answer: answered.map(|seq| NetAnswer {
                    at: Stamp { seq, ms: seq * 40 },
                    outcome: outcome.into(),
                    down: 800,
                }),
            }),
        };
        let pay = Call {
            action: Some(0),
            at: Stamp { seq: 5, ms: 200 },
            kind: CallKind::Rail {
                method: "pay",
                returned: Some(Stamp { seq: 6, ms: 200 }),
            },
        };
        vec![lookup, pay]
    }

    #[test]
    fn test_request_counts_lookup_answer_taken_before_pay_passes() {
        assert_eq!(
            answer_taken_before_pay(&payment(Some(3), "200"), LOOKUP),
            Ok(())
        );
    }

    #[test]
    fn test_request_counts_lookup_answer_taken_after_pay_fails() {
        // Sent early and answered on the clock in time, but taken only after pay.
        let error = answer_taken_before_pay(&payment(Some(7), "200"), LOOKUP)
            .expect_err("an answer taken after pay passed");
        assert!(error.contains("after it entered the rail's pay"), "{error}");
    }

    #[test]
    fn test_request_counts_lookup_answer_never_taken_fails() {
        let error = answer_taken_before_pay(&payment(None, "200"), LOOKUP)
            .expect_err("an answer never taken passed");
        assert!(error.contains("never took the lookup's answer"), "{error}");
    }

    #[test]
    fn test_request_counts_lookup_answer_refused_fails() {
        let error = answer_taken_before_pay(&payment(Some(3), "failed"), LOOKUP)
            .expect_err("a failed lookup passed");
        assert!(error.contains("answered failed, not 200"), "{error}");
    }

    /// [`payment`], with the lookup sent again at seq 2 and its `200` answer taken at seq
    /// `answered`.
    fn payment_with_a_second_lookup(answered: u64) -> Vec<Call> {
        let mut calls = payment(Some(3), "200");
        let mut again = calls[0].clone();
        again.at = Stamp { seq: 2, ms: 40 };
        if let CallKind::Net(net) = &mut again.kind {
            net.answer = Some(NetAnswer {
                at: Stamp {
                    seq: answered,
                    ms: answered * 40,
                },
                outcome: "200".into(),
                down: 800,
            });
        }
        calls.insert(1, again);
        calls
    }

    #[test]
    fn test_request_counts_lookup_answers_both_taken_before_pay_pass() {
        assert_eq!(
            answer_taken_before_pay(&payment_with_a_second_lookup(4), LOOKUP),
            Ok(())
        );
    }

    #[test]
    fn test_request_counts_lookup_second_answer_taken_after_pay_fails() {
        // The first lookup's answer was taken before pay, the second's only after it.
        let error = answer_taken_before_pay(&payment_with_a_second_lookup(7), LOOKUP)
            .expect_err("a second answer taken after pay passed");
        assert!(error.contains("after it entered the rail's pay"), "{error}");
    }

    #[test]
    fn test_request_counts_lookup_answer_without_lookup_or_pay_fails() {
        let calls = payment(Some(3), "200");
        assert!(answer_taken_before_pay(&calls, "/v1/otherpubkyid/identity").is_err());
        assert!(answer_taken_before_pay(&calls[..1], LOOKUP).is_err());
    }

    /// The payee's `identity.json` and its app record on its Homeserver.
    const IDENTITY: &str = "/sellerpubkyid/pub/pubky-dispatch/v1/identity.json";
    const RECORD: &str = "/sellerpubkyid/pub/pubky-dispatch/v1/apps/shop.json";

    /// A request to `callee` at `path`, sent at seq `seq` and `ms` on the virtual clock.
    fn sent(seq: u64, ms: u64, callee: Callee, path: &str) -> Call {
        Call {
            action: Some(0),
            at: Stamp { seq, ms },
            kind: CallKind::Net(NetCall {
                caller: "wallet".into(),
                callee,
                method: "GET".into(),
                path: path.into(),
                query: String::new(),
                long_poll_s: None,
                first_send: false,
                up: 0,
                answer: None,
            }),
        }
    }

    /// The rail's `pay`, entered at seq `seq` and `ms`.
    fn pay_entered(seq: u64, ms: u64) -> Call {
        Call {
            action: Some(0),
            at: Stamp { seq, ms },
            kind: CallKind::Rail {
                method: "pay",
                returned: None,
            },
        }
    }

    #[test]
    fn test_request_counts_lookup_beside_the_record_read_passes() {
        let calls = [
            sent(1, 80, Callee::PeerHomeserver, IDENTITY),
            sent(2, 160, Callee::PeerDispatch, LOOKUP),
            sent(3, 160, Callee::PeerHomeserver, RECORD),
            pay_entered(9, 480),
        ];
        assert_eq!(lookup_sent_beside_a_homeserver_read(&calls, LOOKUP), Ok(()));
    }

    #[test]
    fn test_request_counts_lookup_in_a_round_of_its_own_fails() {
        // The SDK waits for the lookup before it reads the app record.
        let calls = [
            sent(1, 80, Callee::PeerHomeserver, IDENTITY),
            sent(2, 160, Callee::PeerDispatch, LOOKUP),
            sent(3, 240, Callee::PeerHomeserver, RECORD),
            pay_entered(9, 560),
        ];
        let error = lookup_sent_beside_a_homeserver_read(&calls, LOOKUP)
            .expect_err("a lookup in a round of its own passed");
        assert!(error.contains("in a round of its own"), "{error}");
    }

    #[test]
    fn test_request_counts_lookup_sent_after_pay_fails() {
        // Beside a read of the payee's Homeserver, but only once the rail's pay was entered.
        let calls = [
            sent(1, 80, Callee::PeerHomeserver, IDENTITY),
            sent(2, 160, Callee::PeerHomeserver, RECORD),
            pay_entered(5, 480),
            sent(6, 480, Callee::PeerDispatch, LOOKUP),
            sent(7, 480, Callee::PeerHomeserver, RECORD),
        ];
        let error = lookup_sent_beside_a_homeserver_read(&calls, LOOKUP)
            .expect_err("a lookup sent after pay passed");
        assert!(
            error.contains("after the SDK entered the rail's pay"),
            "{error}"
        );
    }

    #[test]
    fn test_request_counts_lookup_beside_other_requests_only_fails() {
        // Beside a Dispatch request and a read of the payer's own Homeserver, none of them a
        // read of the payee's Homeserver.
        let calls = [
            sent(1, 80, Callee::PeerHomeserver, IDENTITY),
            sent(2, 160, Callee::PeerDispatch, LOOKUP),
            sent(3, 160, Callee::OwnDispatch, "/v1/payerpubkyid/claims/id1"),
            sent(
                4,
                160,
                Callee::OwnHomeserver,
                "/payerpubkyid/pub/identity.json",
            ),
            sent(5, 240, Callee::PeerHomeserver, RECORD),
            pay_entered(9, 480),
        ];
        let error = lookup_sent_beside_a_homeserver_read(&calls, LOOKUP)
            .expect_err("a lookup beside no read of the payee's Homeserver passed");
        assert!(error.contains("in a round of its own"), "{error}");
        // No lookup, or no pay.
        assert!(lookup_sent_beside_a_homeserver_read(&calls, "/v1/otherpubkyid/identity").is_err());
        assert!(lookup_sent_beside_a_homeserver_read(&calls[..5], LOOKUP).is_err());
    }
}
