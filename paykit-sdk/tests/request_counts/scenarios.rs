//! The scenarios: each sets up a world, measures its actions with [`Lab::measure`], and
//! checks that each action did what it is counted for. One test per scenario, each on a
//! fresh world, so that an action's state comes only from the steps before it.

use std::time::Duration;

use paykit_lib::bodies::RequestDestination;
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::identifiers::{
    PaymentEndpointIdentifier, PaymentEndpointPayload, PaymentReference,
};
use paykit_lib::{Asset, Decimal, PaymentAmount};
use paykit_sdk::{
    AppScopes, HistoryWork, MessageDelivery, PayOptions, PayOutcome, Paykit, PaykitConfig,
    RequestDraft, RequestRef, SentRequest,
};
use pubky_dispatch_client::app::{WaitPace, Woken, MAX_WAIT_SECONDS};

use crate::calls::{Call, CallKind, Callee};
use crate::lab::{admit_each_other, on_both_backends, Lab};
use crate::report::Action;
use crate::TestResult;

const SEND_REQUEST_FIRST_CONTACT: Action = Action {
    name: "send_request_first_contact",
    what: "the shop sends its first request to a payer that admitted it: its first message to a new counterparty",
    window: false,
    store_bytes_vary: false,
};
const SEND_REQUEST_FIRST_CONTACT_UNADMITTED: Action = Action {
    name: "send_request_first_contact_unadmitted",
    what: "the shop sends its first request to a payer that has not admitted it: the request waits for admission",
    window: false,
    store_bytes_vary: false,
};
const ADD_CONTACT: Action = Action {
    name: "add_contact",
    what: "the wallet adds a contact whose Dispatch admits it, and asks the contact to send what was refused before",
    window: false,
    store_bytes_vary: false,
};
const ADD_CONTACT_ADMITTED: Action = Action {
    name: "add_contact_admitted",
    what: "the wallet adds a contact it keeps already, and asks nobody",
    window: false,
    store_bytes_vary: false,
};
const SEND_REQUEST_WARM: Action = Action {
    name: "send_request_warm",
    what: "the shop sends a request to a payer it has sent to before",
    window: false,
    store_bytes_vary: false,
};
const RECEIVE_FIRST_FROM_NEW_SENDER: Action = Action {
    name: "receive_first_from_new_sender",
    what: "the wallet receives the first request of a seller it never heard from",
    window: false,
    store_bytes_vary: false,
};
const RECEIVE_WARM: Action = Action {
    name: "receive_warm",
    what: "the wallet receives a request from a seller it heard from before",
    window: false,
    store_bytes_vary: false,
};
const RECEIVE_NOTHING_WAITING: Action = Action {
    name: "receive_nothing_waiting",
    what: "the wallet reads its feed with nothing waiting",
    window: false,
    store_bytes_vary: false,
};
const PAY_REQUEST_FIRST_PAYEE: Action = Action {
    name: "pay_request_first_payee",
    what: "the wallet pays a request of a seller it never paid: its first message to that seller's Dispatch",
    window: false,
    store_bytes_vary: false,
};
const PAY_REQUEST_WARM: Action = Action {
    name: "pay_request_warm",
    what: "the wallet pays a request of a seller it paid before",
    window: false,
    store_bytes_vary: false,
};
const PAY_REQUEST_STALE_PAYEE: Action = Action {
    name: "pay_request_stale_payee",
    what: "the wallet pays a seller it paid before, 11 minutes later: its copies of the seller's identity.json and of its own deny list are older than 10 minutes (Paykit spec 7.2, 14)",
    window: false,
    store_bytes_vary: false,
};
/// The history work of a wallet and a shop none of whose records was ever moved, checked in the
/// scenario rather than filed.
const HISTORY_NOTHING_MOVED: Action = Action {
    name: "history_nothing_moved",
    what: "the wallet and the shop look for moved records, idle and before the wallet pays an old request and the shop credits a payment, while none was ever moved",
    window: false,
    store_bytes_vary: false,
};
const LOAD_FRESH_HANDLE: Action = Action {
    name: "load_fresh_handle",
    what: "Paykit::load opens the wallet again from its store, as after a cold start",
    window: false,
    store_bytes_vary: false,
};
const RECEIVE_AFTER_LOAD: Action = Action {
    name: "receive_after_load",
    what: "the wallet, closed after it received a seller's first request, is opened again from its store with Paykit::load and receives a request the seller sent while it was closed: the first receive after a load",
    window: false,
    store_bytes_vary: false,
};
/// The receive after [`RECEIVE_AFTER_LOAD`]'s, checked in the scenario rather than filed.
const RECEIVE_NEXT_AFTER_LOAD: Action = Action {
    name: "receive_next_after_load",
    what: "the loaded wallet's next receive, of a request the seller sent just after the first",
    window: false,
    store_bytes_vary: false,
};
/// The receive after a first receive after a load whose directory read the own Dispatch
/// didn't answer, checked in the scenario rather than filed.
const RECEIVE_AFTER_UNANSWERED_DIRECTORY: Action = Action {
    name: "receive_after_unanswered_directory",
    what: "the loaded wallet's next receive, after the own Dispatch didn't answer the first one's directory read",
    window: false,
    store_bytes_vary: false,
};
const IDLE_FOREGROUND_10_MINUTES: Action = Action {
    name: "idle_foreground_10_minutes",
    what: "the loaded wallet idles in the foreground for 10 minutes, on the host loop of feed waits; counted on the scripted backend only, as the service holds each wait on a real timer",
    window: true,
    store_bytes_vary: false,
};

/// The length of the idle window.
const IDLE_WINDOW_MS: u64 = 10 * 60_000;

#[tokio::test]
async fn test_request_counts_sending_and_receiving_match_observed() -> TestResult {
    on_both_backends(sending_and_receiving).await
}

#[tokio::test]
async fn test_request_counts_first_contact_unadmitted_matches_observed() -> TestResult {
    on_both_backends(first_contact_unadmitted).await
}

#[tokio::test]
async fn test_request_counts_adding_a_contact_matches_observed() -> TestResult {
    on_both_backends(adding_a_contact).await
}

#[tokio::test]
async fn test_request_counts_paying_requests_matches_observed() -> TestResult {
    on_both_backends(paying_requests).await
}

#[tokio::test]
async fn test_request_counts_loading_and_idling_match_observed() -> TestResult {
    on_both_backends(loading_and_idling).await
}

#[tokio::test]
async fn test_request_counts_receive_after_load_matches_observed() -> TestResult {
    on_both_backends(async |lab: &Lab| {
        Box::pin(receive_after_load(
            lab,
            &RECEIVE_AFTER_LOAD,
            PaykitConfig::default(),
        ))
        .await
    })
    .await
}

#[tokio::test]
async fn test_request_counts_unanswered_directory_after_load_is_read_again() -> TestResult {
    on_both_backends(directory_unanswered_after_load).await
}

/// The shop's first request to the payer, received; a second, received; and a read with
/// nothing waiting.
async fn sending_and_receiving(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(true)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    let payer_id = wallet.identity();

    let draft = invoice("0.00025", "order-1", "lnbc-1")?;
    let first = Box::pin(send_measured(
        lab,
        &SEND_REQUEST_FIRST_CONTACT,
        shop,
        payer_id,
        draft,
    ))
    .await?;
    Box::pin(receive_measured(
        lab,
        &RECEIVE_FIRST_FROM_NEW_SENDER,
        wallet,
        &first,
    ))
    .await?;

    let draft = invoice("0.0003", "order-2", "lnbc-2")?;
    let second = Box::pin(send_measured(
        lab,
        &SEND_REQUEST_WARM,
        shop,
        payer_id,
        draft,
    ))
    .await?;
    Box::pin(receive_measured(lab, &RECEIVE_WARM, wallet, &second)).await?;

    let read = Box::pin(lab.measure(&RECEIVE_NOTHING_WAITING, async {
        Ok(Box::pin(wallet.receive(None)).await?)
    }))
    .await?;
    assert!(read.applied.is_empty(), "{read:?}");
    Ok(())
}

/// The shop's first request to a payer that hasn't admitted it.
async fn first_contact_unadmitted(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(false)).await?;
    let payer_id = checkout.wallet.identity();
    let draft = invoice("0.001", "first", "lnbc-first")?;
    let sent = Box::pin(lab.measure(&SEND_REQUEST_FIRST_CONTACT_UNADMITTED, async {
        Ok(Box::pin(checkout.shop.send_request(payer_id, draft)).await?)
    }))
    .await?;
    assert!(
        matches!(sent.delivery, MessageDelivery::WaitingForAdmission { .. }),
        "{sent:?}"
    );
    Ok(())
}

/// The wallet adds the shop as a contact, which admits the wallet already; then once more.
async fn adding_a_contact(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(false)).await?;
    let (payer, seller) = (checkout.wallet.identity(), checkout.shop.identity());
    Box::pin(checkout.shop.app_mut().keep_peer(&payer)).await?;
    for action in [&ADD_CONTACT, &ADD_CONTACT_ADMITTED] {
        Box::pin(lab.measure(action, async {
            Ok(Box::pin(checkout.wallet.keep_peer(&seller)).await?)
        }))
        .await?;
    }
    Ok(())
}

/// The wallet pays the shop's first request, its first payment to the shop; then a second
/// request; then a third, received and then paid 11 minutes later.
async fn paying_requests(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(true)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    let first = Box::pin(request_received(wallet, shop, "order-1")).await?;
    let second = Box::pin(request_received(wallet, shop, "order-2")).await?;

    Box::pin(pay_measured(lab, &PAY_REQUEST_FIRST_PAYEE, wallet, &first)).await?;
    // The seller takes the acceptance and the proof, and the wallet what comes back.
    Box::pin(shop.receive(None)).await?;
    Box::pin(wallet.receive(None)).await?;

    Box::pin(pay_measured(lab, &PAY_REQUEST_WARM, wallet, &second)).await?;
    Box::pin(shop.receive(None)).await?;
    Box::pin(wallet.receive(None)).await?;

    let third = Box::pin(request_received(wallet, shop, "order-3")).await?;
    lab.world.advance_ms(11 * 60_000);
    Box::pin(pay_measured(lab, &PAY_REQUEST_STALE_PAYEE, wallet, &third)).await?;

    // While no record was ever moved, the history work has nothing to ask, idle and before the
    // payment of an old request alike (Paykit spec 6.1).
    let old = Box::pin(request_received(wallet, shop, "order-4")).await?;
    lab.world.advance_ms(MOVED_AFTER_MS + 1);
    let (_, _, calls) = Box::pin(lab.measure_unfiled(&HISTORY_NOTHING_MOVED, async {
        for mut work in [HistoryWork::idle(), HistoryWork::before(old, None)] {
            let step = Box::pin(wallet.next_history_step(&mut work)).await?;
            assert!(step.is_none(), "nothing to do at the Homeserver");
        }
        // Nor has the shop's, idle and before it credits a payment.
        let sold = Box::pin(shop.payee_activity()).await?;
        for mut work in [
            HistoryWork::idle(),
            HistoryWork::before_credit(&sold[0].record),
        ] {
            let step = Box::pin(shop.next_history_step(&mut work)).await?;
            assert!(step.is_none(), "nothing to do at the Homeserver");
        }
        Ok(())
    }))
    .await?;
    assert_eq!(net_requests(&calls), []);
    Ok(())
}

/// The wallet, holding a received request, is opened again from its store, and then idles
/// in the foreground.
async fn loading_and_idling(lab: &Lab) -> TestResult {
    let checkout = Box::pin(lab.checkout(true)).await?;
    let (mut wallet, mut shop) = (checkout.wallet, checkout.shop);
    Box::pin(request_received(&mut wallet, &mut shop, "order-1")).await?;
    let app_id = wallet.app_id();
    drop(wallet);

    let store = checkout.wallet_store;
    let mut wallet = Box::pin(lab.measure(&LOAD_FRESH_HANDLE, async {
        Box::pin(lab.load(&checkout.payer, "wallet", app_id, store)).await
    }))
    .await?;

    // The foreground loop waits on feed reads the Dispatch holds, which the service holds on
    // a real timer the virtual clock can't move, up to 25 s each (Dispatch wire 7.4.4): the
    // idle window would take 10 minutes of wall time there, so it is counted on the scripted
    // backend only (see virtual_time.rs, "Requests in flight").
    if !lab.counts(&IDLE_FOREGROUND_10_MINUTES) {
        return Ok(());
    }
    // The loop settles first: a loaded app reads at once and catches up.
    Box::pin(read_all(&mut wallet)).await?;
    Box::pin(foreground(lab, &mut wallet, None)).await?;
    let until = lab.clock.now_ms() + IDLE_WINDOW_MS;
    Box::pin(lab.measure(&IDLE_FOREGROUND_10_MINUTES, async {
        Box::pin(foreground(lab, &mut wallet, Some(until))).await
    }))
    .await?;
    Ok(())
}

/// Measure `action`: the wallet, on `config`, received the shop's first request and was
/// closed; the shop sent a second while it was closed; the wallet is opened again from its
/// store, and its first receive takes that second request.
pub async fn receive_after_load(lab: &Lab, action: &Action, config: PaykitConfig) -> TestResult {
    let (mut wallet, mut shop, sent) = Box::pin(loaded_with_request_waiting(lab, config)).await?;
    let payer_id = wallet.identity();
    let read =
        Box::pin(lab.measure(action, async { Ok(Box::pin(wallet.receive(None)).await?) })).await?;
    assert!(
        read.applied.contains(&sent.msg_id),
        "{}: {read:?}",
        action.name
    );
    // The counts pinned are those of an upkeep of the app record that went through: an
    // upkeep that fails leaves the receive standing and only reports the record owed.
    assert_eq!(read.app_record_owed, None, "{}: {read:?}", action.name);

    // The directory read after a load is made once (Dispatch spec 4.2, "The base after a
    // load"), and a publishing app checks its Homeserver copy at most once per 10 minutes:
    // the next receive, moments later, makes only a warm receive's feed read and batch.
    let draft = invoice("0.0003", "order-3", "lnbc-order-3")?;
    let sent = Box::pin(shop.send_request(payer_id, draft)).await?;
    let (read, _, calls) = Box::pin(lab.measure_unfiled(&RECEIVE_NEXT_AFTER_LOAD, async {
        Ok(Box::pin(wallet.receive(None)).await?)
    }))
    .await?;
    assert!(
        read.applied.contains(&sent.msg_id),
        "{}: {read:?}",
        action.name
    );
    assert_eq!(
        net_requests(&calls),
        [
            (Callee::OwnDispatch, "GET", "feed"),
            (Callee::OwnDispatch, "POST", "ops"),
        ],
        "{}: the next receive after a load",
        action.name
    );
    Ok(())
}

/// The own Dispatch doesn't answer the directory read before the first write after a load
/// (Dispatch spec 3.6, "Another copy of the app"): that receive writes nothing and fails with
/// the read, and the next one reads the directory again, takes everything waiting and brings
/// the record up to date.
async fn directory_unanswered_after_load(lab: &Lab) -> TestResult {
    let (mut wallet, mut shop, first) =
        Box::pin(loaded_with_request_waiting(lab, PaykitConfig::default())).await?;
    let payer_id = wallet.identity();
    lab.world.unreachable("GET", "/directory");
    let read = Box::pin(wallet.receive(None)).await;
    assert_eq!(
        lab.world.faults_left(),
        0,
        "the first receive after a load read no directory"
    );
    assert!(read.is_err(), "{read:?}");

    let draft = invoice("0.0003", "order-3", "lnbc-order-3")?;
    let sent = Box::pin(shop.send_request(payer_id, draft)).await?;
    let (read, _, calls) = Box::pin(
        lab.measure_unfiled(&RECEIVE_AFTER_UNANSWERED_DIRECTORY, async {
            Ok(Box::pin(wallet.receive(None)).await?)
        }),
    )
    .await?;
    for sent in [&first, &sent] {
        assert!(read.applied.contains(&sent.msg_id), "{read:?}");
    }
    assert_eq!(read.app_record_owed, None, "{read:?}");
    assert!(
        net_requests(&calls).contains(&(Callee::OwnDispatch, "GET", "directory")),
        "the next receive read no directory: {calls:?}"
    );
    Ok(())
}

/// The wallet, on `config`, received the shop's first request and was closed; the shop sent
/// a second while it was closed; the wallet is opened again from its store. Returns the
/// loaded wallet, the shop, and the second request, waiting for the wallet's receive.
async fn loaded_with_request_waiting(
    lab: &Lab,
    config: PaykitConfig,
) -> TestResult<(Paykit, Paykit, SentRequest)> {
    let mut payer = Box::pin(lab.enroll("payer")).await?;
    let mut seller = Box::pin(lab.enroll("seller")).await?;
    let (mut wallet, wallet_store) = Box::pin(lab.join_with(
        &mut payer,
        "wallet",
        AppScopes::new().pay().manage_contacts().build()?,
        config.clone(),
    ))
    .await?;
    let (mut shop, _) = Box::pin(lab.join(
        &mut seller,
        "shop",
        AppScopes::new().request().manage_contacts().build()?,
    ))
    .await?;
    Box::pin(admit_each_other(&mut wallet, &mut shop)).await?;
    Box::pin(request_received(&mut wallet, &mut shop, "order-1")).await?;
    let payer_id = wallet.identity();
    let app_id = wallet.app_id();
    drop(wallet);

    let draft = invoice("0.0003", "order-2", "lnbc-order-2")?;
    let sent = Box::pin(shop.send_request(payer_id, draft)).await?;
    let wallet = Box::pin(lab.load_with(&payer, "wallet", app_id, wallet_store, config)).await?;
    Ok((wallet, shop, sent))
}

/// Each network request of `calls`, in order: its callee, its method, and the last segment
/// of its path.
fn net_requests(calls: &[Call]) -> Vec<(Callee, &str, &str)> {
    calls
        .iter()
        .filter_map(|call| match &call.kind {
            CallKind::Net(net) => Some((
                net.callee,
                net.method.as_str(),
                net.path.rsplit('/').next().unwrap_or_default(),
            )),
            _ => None,
        })
        .collect()
}

/// Measure `action`: the shop sends `draft` to `payer`, whose inbox accepts it.
pub async fn send_measured(
    lab: &Lab,
    action: &Action,
    shop: &mut Paykit,
    payer: [u8; 32],
    draft: RequestDraft,
) -> TestResult<SentRequest> {
    let sent = Box::pin(lab.measure(action, async {
        Ok(Box::pin(shop.send_request(payer, draft)).await?)
    }))
    .await?;
    assert!(
        matches!(sent.delivery, MessageDelivery::Accepted { .. }),
        "{}: {sent:?}",
        action.name
    );
    Ok(sent)
}

/// Measure `action`: the wallet receives, and applies the request `sent`.
pub async fn receive_measured(
    lab: &Lab,
    action: &Action,
    wallet: &mut Paykit,
    sent: &SentRequest,
) -> TestResult {
    let read =
        Box::pin(lab.measure(action, async { Ok(Box::pin(wallet.receive(None)).await?) })).await?;
    assert!(
        read.applied.contains(&sent.msg_id),
        "{}: {read:?}",
        action.name
    );
    Ok(())
}

/// Measure `action`: the wallet pays `request`, as its user taps Pay.
pub async fn pay_measured(
    lab: &Lab,
    action: &Action,
    wallet: &mut Paykit,
    request: &RequestRef,
) -> TestResult {
    Box::pin(lab.measure(action, paid(wallet, request))).await
}

/// The wallet pays `request`, as its user taps Pay, and the payment is made.
pub async fn paid(wallet: &mut Paykit, request: &RequestRef) -> TestResult {
    let outcome = Box::pin(wallet.pay_request(request, PayOptions::default()))
        .await
        .outcome?;
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    Ok(())
}

/// The shop sends `wallet` a request under `reference`, and the wallet receives it.
pub async fn request_received(
    wallet: &mut Paykit,
    shop: &mut Paykit,
    reference: &str,
) -> TestResult<RequestRef> {
    let draft = invoice("0.0003", reference, &format!("lnbc-{reference}"))?;
    let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await?;
    let read = Box::pin(wallet.receive(None)).await?;
    assert!(read.applied.contains(&sent.msg_id), "{read:?}");
    Ok(sent.request.ok_or("the request was not recorded")?)
}

/// Read until a read says there is no more to read.
pub async fn read_all(wallet: &mut Paykit) -> TestResult {
    while Box::pin(wallet.receive(None)).await?.report.more {}
    Ok(())
}

/// The host's foreground loop after a read, as `pubky_dispatch_client::app::FeedWait`
/// describes it: wait on the feed, paced by [`WaitPace`], and read when a wait wakes with
/// something to read. With `until`, it stops before starting a wait at that clock time or
/// later; without it, at the first quiet wait.
async fn foreground(lab: &Lab, wallet: &mut Paykit, until: Option<u64>) -> TestResult {
    let mut pace = WaitPace::new();
    loop {
        if until.is_some_and(|until| lab.clock.now_ms() >= until) {
            return Ok(());
        }
        let wait = wallet.app().feed_wait(MAX_WAIT_SECONDS);
        let asked = wait.seconds();
        let started = lab.clock.now_ms();
        let woken = wait.wait().await;
        let took = Duration::from_millis(lab.clock.now_ms().saturating_sub(started));
        if let Some(pause) = pace.after_wait(woken, asked, took) {
            let pause = u64::try_from(pause.as_millis()).unwrap_or(u64::MAX);
            lab.clock.sleep(pause).await;
        }
        match (woken, until) {
            (Woken::Quiet, None) => return Ok(()),
            (Woken::Quiet, Some(_)) => {}
            _ => Box::pin(read_all(wallet)).await?,
        }
    }
}

/// A draft request for `value` bitcoin under `reference`, paid to the Lightning `invoice`.
pub fn invoice(value: &str, reference: &str, invoice: &str) -> TestResult<RequestDraft> {
    let endpoints = [(
        PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
        PaymentEndpointPayload::new(invoice)?,
    )]
    .into_iter()
    .collect();
    Ok(RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new(value)?,
        },
        PaymentReference::new(reference)?,
        RequestDestination::Endpoints(endpoints),
    ))
}
