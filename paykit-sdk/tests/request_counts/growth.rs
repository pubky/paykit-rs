//! Growth with history: what the core actions cost as the wallet's history grows. A
//! wallet whose every action reads its whole history gets slower with each payment it
//! makes, so each core action is counted at a small history of N items and at 8N, on three
//! separate axes, each built before the same warm-up of one request sent, received and
//! paid between the wallet and the shop:
//!
//! - **records**: the records the app holds with another peer: a third identity's app sends
//!   each of the wallet and the shop N (or 8N) requests, which they receive and leave open.
//!   A payment to another peer is a record too, but it keeps its journal entry until 30
//!   days after its claim's deadline ([`paykit_sdk::Paykit::resume_payments`], "Journal
//!   pruning"), so payments are counted on the journal axis, with their entries;
//! - **messages sent**: the messages the app sent in the last 30 days: the third app sends
//!   each of the wallet and the shop N (or 8N) requests, which they receive and reject. They
//!   hold as many request records as on the records axis, so what this axis adds to it is
//!   the N (or 8N) rejections each sent. (A Private Payment List changed N times would send
//!   as many messages to one list record, but its stored state holds random byte arrays as
//!   JSON numbers, whose length varies from run to run, so its bytes can't be compared.)
//! - **journal entries**: the wallet and the shop each pay N (or 8N) requests of the third
//!   app. Each payment also leaves its request record, its payer record and its acceptance
//!   and proof messages: the key families say which of them an action reads.
//!
//! The actions are the warm ones of `scenarios.rs`: the shop sends the wallet a request
//! (`send_request_warm`), the wallet receives it (`receive_warm`) and pays it until money
//! can move (`pay_request_warm`), and then [`paykit_sdk::Paykit::load`] opens the wallet
//! again (`load_fresh_handle`) and resumes its payments, a second time and with none open
//! (`resume_payments_warm`). Each is counted up to the mark Paykit spec 14 judges it at.
//!
//! What is checked:
//!
//! - the requests and the rounds are the same at N and at 8N, on every axis;
//! - an action on a single record, sending, receiving or paying one request, makes the
//!   same store calls, and reads or scans the same entries in each key family, at N and at
//!   8N: its store work doesn't grow with history unrelated to that record. Where it does
//!   today, the growth is a [`GrowthGap`] in [`GROWTH_GAPS`], in the style of the targets
//!   table (`targets.rs`): the store calls and entries measured at N and at 8N, the key
//!   families that grow, and why. The check fails when the growth changes,
//!   worse or better, and when it stops, so the entry is updated or removed with the
//!   change that closed it;
//! - `Paykit::load` opens the whole wallet: it lists what the app holds to rebuild its
//!   state, so its store work grows with what it holds by design. Its file records the
//!   slope instead, the store calls, entries and bytes per item added, and a change to the
//!   slope shows in the file's diff. Its requests and rounds still may not grow.
//!
//! The check counts entries, not bytes: a value can get longer as the history grows
//! without more being read, as sequence numbers, versions and feed positions take more
//! digits, and those few bytes are no per-item cost. The bytes are in the files all the
//! same, per key family, so a value that gathers something per item, which reads the same
//! entries in more bytes, shows in the file's diff.
//!
//! Each action's N and 8N counts are kept in `observed/growth/<action>.txt` and compared
//! exactly, as the other observed files are, and written again the same way: writing needs
//! the test database here too, though the growth doesn't use it, and a run whose growth
//! fails a check writes none of the files.
//!
//! A receive that finds nothing new and has nothing due is counted apart, with no file, since
//! a Private Payment List's stored bytes differ from run to run: it makes the same store
//! calls whatever the number of contacts with a delivered list and the length of the history.
//! What it scans still holds an entry for each contact. So does a receive that a waiting call
//! cuts short while the list to each contact is still on its way, as after an import.
//!
//! N is 2: 14 more items show any per-item store call or entry at once, and building the
//! six histories, the largest 16 paid requests on each of two apps, takes about four
//! seconds on the scripted backend.
//!
//! The growth is counted on the scripted backend only, and no service world is started for
//! it. Building the six histories on the Dispatch service took 74 seconds, against the 8
//! seconds of the rest of this target, and the service also refuses more than 20 notifying
//! appends a minute from one sender to one account (Dispatch wire 9.4), so a history there
//! would have to be spread over many minutes of virtual time. What is compared is the app's
//! own work, its requests and its store, which the two backends' files show the same for
//! every other action.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use paykit_lib::allowances::{AllowanceTerms, EntryOutcome, Ledger};
use paykit_lib::Collection;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{AppScopes, MessageDelivery, PayOutcome, Paykit, PaykitConfig, WaitingCalls};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_core::enc::b64;

use crate::cache_states::warm_up;
use crate::calls::{ActionSpan, Call, CallKind, StoreMethod};
use crate::journeys::list;
use crate::lab::{admit_each_other, not_written, on_scripted_backend, Lab, Parties};
use crate::observed;
use crate::report::{marks, rounds, Action};
use crate::scenarios::{invoice, paid, read_all, request_received};
use crate::TestResult;

/// The smaller history, in items; the larger is 8 times as many.
const N: usize = 2;

/// The two history sizes.
const SIZES: [usize; 2] = [N, 8 * N];

/// One way the history grows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Records,
    Messages,
    Journal,
}

impl Axis {
    const ALL: [Axis; 3] = [Axis::Records, Axis::Messages, Axis::Journal];

    fn name(self) -> &'static str {
        match self {
            Axis::Records => "records",
            Axis::Messages => "messages",
            Axis::Journal => "journal",
        }
    }

    fn history(self) -> &'static str {
        match self {
            Axis::Records => {
                "records held: another seller sends the wallet and the shop each the items \
                 in requests, which they receive and leave open"
            }
            Axis::Messages => {
                "messages sent in the last 30 days: another seller sends the wallet and the \
                 shop each the items in requests, which they receive and reject"
            }
            Axis::Journal => {
                "payment journal entries: the wallet and the shop each pay the items in \
                 requests of another seller"
            }
        }
    }

    /// Give `app` `items` items of this history with `other`'s app.
    async fn build(self, app: &mut Paykit, other: &mut Paykit, items: usize) -> TestResult {
        for item in 0..items {
            match self {
                Axis::Records => {
                    Box::pin(request_received(app, other, &format!("held-{item}"))).await?;
                }
                Axis::Messages => {
                    let request =
                        Box::pin(request_received(app, other, &format!("declined-{item}"))).await?;
                    Box::pin(app.reject_request(&request, None)).await?;
                }
                Axis::Journal => {
                    let request =
                        Box::pin(request_received(app, other, &format!("paid-{item}"))).await?;
                    Box::pin(paid(app, &request)).await?;
                }
            }
        }
        Ok(())
    }
}

/// One core action counted at both history sizes.
struct Subject {
    action: Action,
    /// The mark it is counted up to.
    upto: &'static str,
    /// Whether it works on a single record, so that its store work may not grow.
    single_record: bool,
}

const SEND: Subject = Subject {
    action: Action {
        name: "send_request_warm",
        what: "the shop sends a request to a payer it has sent to before",
        window: false,
        store_bytes_vary: false,
    },
    upto: "user_sees_result",
    single_record: true,
};
const RECEIVE: Subject = Subject {
    action: Action {
        name: "receive_warm",
        what: "the wallet receives a request from a seller it heard from before",
        window: false,
        store_bytes_vary: false,
    },
    upto: "user_sees_result",
    single_record: true,
};
const PAY: Subject = Subject {
    action: Action {
        name: "pay_request_warm",
        what: "the wallet pays a request of a seller it paid before",
        window: false,
        store_bytes_vary: false,
    },
    upto: "money_can_move",
    single_record: true,
};
const LOAD: Subject = Subject {
    action: Action {
        name: "load_fresh_handle",
        what: "Paykit::load opens the wallet again from its store",
        window: false,
        store_bytes_vary: false,
    },
    upto: "user_sees_result",
    single_record: false,
};

const RESUME: Subject = Subject {
    action: Action {
        name: "resume_payments_warm",
        what: "the wallet resumes its payments, none of them open, after a resume before",
        window: false,
        store_bytes_vary: false,
    },
    upto: "user_sees_result",
    single_record: false,
};

/// The actions in the order a history runs them.
const SUBJECTS: [&Subject; 5] = [&SEND, &RECEIVE, &PAY, &LOAD, &RESUME];

/// The reads of one key family: the store calls, the entries they read or scanned, and
/// their bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reads {
    pub calls: u64,
    pub entries: u64,
    pub bytes: u64,
}

/// What one action cost up to its mark.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    pub requests: u64,
    pub rounds: u64,
    pub store_calls: u64,
    /// The entries every get and scan read.
    pub entries: u64,
    /// The bytes every scan read.
    pub scanned: u64,
    pub families: BTreeMap<String, Reads>,
}

impl Cost {
    /// The cost of `subject`'s measured `calls` in `span`, up to its mark. Fails when the
    /// calls have no such mark, as `targets::check` does: a payment that never entered the
    /// rail's `pay` has no `money_can_move`.
    fn of(subject: &Subject, span: &ActionSpan, calls: &[Call]) -> Result<Self, String> {
        let end = span.end.unwrap_or(span.start);
        let upto = marks(&subject.action, calls, span.start, end)
            .into_iter()
            .find(|(name, _)| *name == subject.upto)
            .map(|(_, at)| at)
            .ok_or_else(|| {
                format!(
                    "{}: the action has no `{}` mark",
                    subject.action.name, subject.upto
                )
            })?;
        let mut cost = Cost {
            rounds: rounds(upto.ms.saturating_sub(span.start.ms)),
            ..Cost::default()
        };
        for call in calls.iter().filter(|call| call.at.seq < upto.seq) {
            match &call.kind {
                CallKind::Net(_) => cost.requests += 1,
                CallKind::Store(store) => {
                    cost.store_calls += 1;
                    if store.method == StoreMethod::Scan {
                        cost.scanned += store.bytes;
                    }
                    if matches!(store.method, StoreMethod::Get | StoreMethod::Scan) {
                        cost.entries += store.entries;
                        let reads = cost.families.entry(store.family.clone()).or_default();
                        reads.calls += 1;
                        reads.entries += store.entries;
                        reads.bytes += store.bytes;
                    }
                }
                _ => {}
            }
        }
        Ok(cost)
    }
}

/// An action's cost on one axis, at N and at 8N.
type Pair = [Cost; 2];

/// A known growth: an action on a single record whose store work grows today with history
/// unrelated to that record.
#[derive(Clone, Copy, Debug)]
pub struct GrowthGap {
    pub action: &'static str,
    pub axis: Axis,
    /// The store calls measured at N and at 8N, exactly.
    pub store_calls: [u64; 2],
    /// The entries read or scanned at N and at 8N, exactly.
    pub entries: [u64; 2],
    /// The key families whose calls or entries grow.
    pub families: &'static [&'static str],
    /// Why it grows, in one sentence.
    pub reason: &'static str,
    /// The issue that tracks it, when one does.
    pub tracking: Option<&'static str>,
}

/// Why a receive reads every processed message.
const PROCT_ON_RECEIVE: &str = "the feed read prunes the processed message pairs by scanning \
                               them (`proct/`)";

/// Why a receive of a request reads the index of requests not yet accepted as well.
const PROCT_AND_COUNTED_ON_RECEIVE: &str = "the feed read prunes the processed message pairs by \
                                           scanning them (`proct/`), and the request is judged \
                                           by the limit on requests not yet accepted, which \
                                           reads the index of the counted requests of the last \
                                           30 days (`p/paykit/oc/`, Paykit spec 8.1), at most \
                                           128 a sender";

/// Every known growth, on the scripted backend.
pub const GROWTH_GAPS: &[GrowthGap] = &[
    GrowthGap {
        action: "receive_warm",
        axis: Axis::Records,
        store_calls: [212, 212],
        entries: [34, 62],
        families: &["p/paykit/oc/", "proct/"],
        reason: PROCT_AND_COUNTED_ON_RECEIVE,
        tracking: None,
    },
    GrowthGap {
        action: "receive_warm",
        axis: Axis::Messages,
        store_calls: [212, 212],
        entries: [34, 62],
        families: &["p/paykit/oc/", "proct/"],
        reason: PROCT_AND_COUNTED_ON_RECEIVE,
        tracking: None,
    },
    GrowthGap {
        action: "receive_warm",
        axis: Axis::Journal,
        store_calls: [212, 212],
        entries: [32, 46],
        families: &["proct/"],
        reason: PROCT_ON_RECEIVE,
        tracking: None,
    },
];

#[tokio::test]
async fn test_request_counts_growth_with_history_matches_observed() -> TestResult {
    on_scripted_backend(growth).await
}

#[tokio::test]
async fn test_request_counts_restored_allowance_reads_settled_payer_history_once() -> TestResult {
    on_scripted_backend(restored_allowance_payer_history).await
}

#[tokio::test]
async fn test_request_counts_kept_allowance_reads_payer_history_once_per_reconciliation(
) -> TestResult {
    on_scripted_backend(kept_allowance_payer_history).await
}

async fn restored_allowance_payer_history(lab: &Lab) -> TestResult {
    allowance_payer_history(lab, false).await
}

async fn kept_allowance_payer_history(lab: &Lab) -> TestResult {
    allowance_payer_history(lab, true).await
}

async fn allowance_payer_history(lab: &Lab, kept: bool) -> TestResult {
    let elapsed = 32 * pubky_dispatch_core::records::DAY_MS;
    let present = lab.world.now_ms();
    lab.world.clock().set_ms(
        present
            .checked_sub(elapsed)
            .ok_or("the test clock cannot hold the failed predecessor")?,
    );
    lab.world.advance_ms(0);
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
    lab.fake_rail.set_history_payer(wallet.identity());
    let proposed = Box::pin(wallet.propose_executable_allowance(
        shop.identity(),
        AllowanceTerms::from_json(&serde_json::json!({
            "asset": "btc", "lifetime_amount_limit": "100", "period_limits": [],
            "per_payment_amount": null, "active_from": null, "expires_at": null,
            "allowed_payment_endpoint_identifiers": null
        }))?,
        UserConfirmed::new(),
    ))
    .await?;
    Box::pin(read_all(shop)).await?;
    let offer = Box::pin(shop.allowances())
        .await?
        .into_iter()
        .find(|view| view.allowance_id == proposed.allowance_id)
        .ok_or("the Allowance proposal never reached the shop")?;
    Box::pin(shop.accept_allowance(&offer.record)).await?;
    Box::pin(read_all(wallet)).await?;
    let allowance = proposed.record;
    Box::pin(wallet.resume_allowance_executor(&allowance)).await?;

    let draft = invoice("0.0003", "restored-late-proof", "lnbc-restored-late-proof")?
        .with_proposal_expires_at_ms(lab.world.now_ms() + pubky_dispatch_core::records::DAY_MS);
    let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await?;
    let read = Box::pin(wallet.receive(None)).await?;
    assert!(read.applied.contains(&sent.msg_id), "{read:?}");
    let request = sent.request.ok_or("the request was not recorded")?;
    lab.fake_rail.next(Behaviour::Fail);
    let outcome = Box::pin(wallet.pay_under_allowance(&request, &allowance))
        .await
        .outcome?;
    let PayOutcome::Failed { attempt_id, .. } = outcome else {
        return Err(format!("the attempt did not fail: {outcome:?}").into());
    };
    let records = Box::pin(wallet.app().records_of(Collection::AllowanceLedgers.name())).await?;
    assert_eq!(records.len(), 1, "the fixture must hold one ledger");
    let ledger_key = records[0].key;
    let failed = Ledger::from_json(
        records[0]
            .content
            .value()
            .ok_or("the failed ledger has no value")?,
    )?;
    assert_eq!(failed.entries[0].outcome, Some(EntryOutcome::Failed));
    let failed_backup = Box::pin(wallet.backup()).await?;

    assert!(lab.fake_rail.hold_history_outcome(&attempt_id));
    lab.world.advance_ms(elapsed);
    Box::pin(read_all(wallet)).await?;
    let expired = Box::pin(wallet.app_mut().read_claim(&failed.entries[0].obligation)).await?;
    assert!(
        expired.is_none(),
        "the failed attempt's claim did not expire at {}: {expired:?}",
        lab.world.now_ms()
    );
    lab.fake_rail.complete_after_failure(&attempt_id);
    if kept {
        let payer_records =
            Box::pin(wallet.app().records_of(Collection::PayerActivity.name())).await?;
        assert_eq!(payer_records.len(), 1);
        let payer_path = format!("/records/{}", b64(&payer_records[0].key));
        let action = Action {
            name: "reconcile_kept_allowance",
            what: "an executor reconciles a late proof after a kept payer-record read",
            window: false,
            store_bytes_vary: true,
        };
        lab.world.unreachable("GET", &payer_path);
        Box::pin(wallet.resume_payments()).await?;
        let mut restored = Box::pin(lab.restore(&checkout.payer, "wallet", &failed_backup)).await?;
        for _ in 0..8 {
            if !Box::pin(restored.app_mut().list_collections()).await? {
                break;
            }
        }
        assert!(!restored.app().listing_owed().await?);
        let failed_revision = restored
            .app()
            .shared_record(&ledger_key)
            .await?
            .ok_or("the failed ledger is missing")?
            .version;
        lab.world.unreachable("GET", &payer_path);
        let first = Box::pin(measure_restored_allowance(
            lab,
            &mut restored,
            &allowance,
            &action,
            &payer_path,
        ))
        .await?;
        assert_eq!(
            first.0, 1,
            "two same-key kept reads must share one payer-record GET"
        );
        assert_eq!(
            (&first.1, first.2, first.3),
            (&"0.0003".to_owned(), 1, 0),
            "the kept proof did not stay counted"
        );
        assert_eq!(
            restored
                .app()
                .shared_record(&ledger_key)
                .await?
                .ok_or("the kept ledger is missing")?
                .version,
            failed_revision,
            "the kept reconciliation rewrote the ledger"
        );

        let second = Box::pin(measure_restored_allowance(
            lab,
            &mut restored,
            &allowance,
            &action,
            &payer_path,
        ))
        .await?;
        assert_eq!(
            second.0, 1,
            "the next reconciliation must freshly read the repaired proof once"
        );
        assert_eq!(
            (&second.1, second.2, second.3),
            (&"0.0003".to_owned(), 1, 0),
            "the fresh proof was not applied to the usage"
        );
        assert_eq!(
            restored
                .app()
                .shared_record(&ledger_key)
                .await?
                .ok_or("the reconciled ledger is missing")?
                .version,
            failed_revision,
            "reconciliation rewrote the current ledger"
        );
        return Ok(());
    }
    Box::pin(wallet.resume_payments()).await?;
    let current = wallet
        .app()
        .shared_record(&ledger_key)
        .await?
        .ok_or("the current ledger is missing")?;
    let done = Ledger::from_json(
        current
            .content
            .value()
            .ok_or("the current ledger has no value")?,
    )?;
    assert_eq!(done.entries[0].outcome, Some(EntryOutcome::Done));
    assert_eq!(done.entries[0].attempt_id, attempt_id);
    assert!(
        Box::pin(wallet.app_mut().read_claim(&failed.entries[0].obligation))
            .await?
            .is_none(),
        "the late proof recreated the expired claim"
    );
    lab.fake_rail.refresh_history_outcome(&attempt_id);
    let history = paykit_sdk::Rail::allowance_history(lab.fake_rail.as_ref(), wallet.identity())
        .await?
        .ok_or("the method history is not complete")?;
    assert!(
        history.iter().any(|handoff| {
            handoff.attempt_id == attempt_id
                && matches!(handoff.outcome, paykit_sdk::rail::RailOutcome::Paid(_))
        }),
        "the method history does not show the failed attempt paid"
    );

    let payer = &checkout.payer;
    let mut restored = Box::pin(lab.restore(payer, "wallet", &failed_backup)).await?;
    for _ in 0..8 {
        if !Box::pin(restored.app_mut().list_collections()).await? {
            break;
        }
    }
    assert!(
        !restored.app().listing_owed().await?,
        "the restored fixture's listing did not finish"
    );
    let payer_records =
        Box::pin(restored.app().records_of(Collection::PayerActivity.name())).await?;
    assert_eq!(
        payer_records.len(),
        1,
        "the restored fixture must hold one payer record"
    );
    let payer_path = format!("/records/{}", b64(&payer_records[0].key));
    let revision = restored
        .app()
        .shared_record(&ledger_key)
        .await?
        .ok_or("the restored ledger is missing")?
        .version;
    let action = Action {
        name: "reconcile_restored_allowance",
        what: "a restored executor reconciles a failed predecessor whose current ledger is done",
        window: false,
        store_bytes_vary: true,
    };
    let first = Box::pin(measure_restored_allowance(
        lab,
        &mut restored,
        &allowance,
        &action,
        &payer_path,
    ))
    .await?;
    assert_eq!(
        restored
            .app()
            .shared_record(&ledger_key)
            .await?
            .ok_or("the reconciled ledger is missing")?
            .version,
        revision,
        "reconciliation rewrote the current ledger"
    );
    let second = Box::pin(measure_restored_allowance(
        lab,
        &mut restored,
        &allowance,
        &action,
        &payer_path,
    ))
    .await?;
    assert_eq!(
        restored
            .app()
            .shared_record(&ledger_key)
            .await?
            .ok_or("the independently reconciled ledger is missing")?
            .version,
        revision,
        "independent reconciliation rewrote the current ledger"
    );
    assert_eq!(
        (&first.1, first.2, first.3),
        (&second.1, second.2, second.3),
        "independent reconciliations disagreed"
    );
    // The first reconciliation follows the ledger from the backup, so it reads the settled
    // entry's payer record once. The later ones are like any other executor's.
    assert_eq!(
        (first.0, second.0),
        (1, 0),
        "only the first reconciliation after a restore reads the settled payer record"
    );
    Ok(())
}

async fn measure_restored_allowance(
    lab: &Lab,
    restored: &mut Paykit,
    allowance: &[u8; 32],
    action: &Action,
    payer_path: &str,
) -> TestResult<(usize, String, u64, u64)> {
    let (usage, _, calls) = Box::pin(lab.measure_unfiled(action, async {
        Ok(Box::pin(restored.reconcile_allowance(allowance))
            .await?
            .ok_or("the restored Allowance did not reconcile")?)
    }))
    .await?;
    let reads = calls
        .iter()
        .filter(|call| {
            matches!(&call.kind, CallKind::Net(net)
                if net.method == "GET" && net.path.ends_with(payer_path))
        })
        .count();
    Ok((
        reads,
        usage.lifetime().as_str().to_owned(),
        usage.spent(),
        usage.released(),
    ))
}

const IDLE_RECEIVE: Subject = Subject {
    action: Action {
        name: "receive_idle",
        what: "the wallet receives with nothing new in its feed and nothing due",
        window: false,
        store_bytes_vary: true,
    },
    upto: "background_done",
    single_record: false,
};

#[tokio::test]
async fn test_request_counts_idle_receive_makes_the_same_store_calls_at_any_size() -> TestResult {
    on_scripted_backend(idle_receives).await
}

async fn idle_receives(lab: &Lab) -> TestResult {
    let small = Box::pin(idle_receive(lab, SIZES[0], SIZES[0])).await?;
    for (contacts, items) in [(SIZES[1], SIZES[0]), (SIZES[0], SIZES[1])] {
        let large = Box::pin(idle_receive(lab, contacts, items)).await?;
        let with = format!("{contacts} contacts and {items} paid requests");
        assert_same_calls(&[small.clone(), large], &with);
    }
    Ok(())
}

/// Fail unless both of `pair` make the same number of requests and store calls, the second one
/// `with` more.
fn assert_same_calls(pair: &Pair, with: &str) {
    let grown: Vec<_> = families(pair)
        .into_iter()
        .filter(|family| reads(&pair[0], family).calls != reads(&pair[1], family).calls)
        .collect();
    let [small, large] = pair;
    assert_eq!(
        (small.requests, small.store_calls),
        (large.requests, large.store_calls),
        "requests and store calls with {with}, growing in {grown:?}"
    );
}

/// What an idle receive costs a wallet that shares a delivered list with each of `contacts`
/// contacts, all received, and has paid `items` requests of the first.
async fn idle_receive(lab: &Lab, contacts: usize, items: usize) -> TestResult<Cost> {
    // Each at a Dispatch of its own.
    let own = |number: usize| format!("idle-{contacts}-{items}-{number}");
    let mut owner = Box::pin(lab.enroll(&own(0))).await?;
    let scopes = || AppScopes::new().request().pay().manage_contacts().build();
    let (mut wallet, _) = Box::pin(lab.join(&mut owner, "wallet", scopes()?)).await?;
    for number in 1..=contacts {
        let mut owner = Box::pin(lab.enroll(&own(number))).await?;
        let (mut contact, _) = Box::pin(lab.join(&mut owner, "contact", scopes()?)).await?;
        Box::pin(admit_each_other(&mut wallet, &mut contact)).await?;
        let offer = list("btc-lightning-bolt12", "lno1wallet")?;
        Box::pin(wallet.publish_list_to(contact.identity(), offer)).await?;
        let read = Box::pin(contact.receive(None)).await?;
        assert!(!read.applied.is_empty(), "{read:?}");
        if number == 1 {
            Box::pin(Axis::Journal.build(&mut wallet, &mut contact, items)).await?;
        }
    }
    Box::pin(read_all(&mut wallet)).await?;
    Box::pin(wallet.flush()).await?;
    Box::pin(read_all(&mut wallet)).await?;
    let (read, span, calls) = Box::pin(lab.measure_unfiled(&IDLE_RECEIVE.action, async {
        Ok(Box::pin(wallet.receive(None)).await?)
    }))
    .await?;
    assert!(read.applied.is_empty(), "{read:?}");
    Ok(Cost::of(&IDLE_RECEIVE, &span, &calls)?)
}

const CUT_RECEIVE: Subject = Subject {
    action: Action {
        name: "receive_cut_short",
        what: "the wallet receives one of the messages in its feed while a call waits, with a list to each contact still on its way",
        window: false,
        store_bytes_vary: true,
    },
    upto: "background_done",
    single_record: false,
};

#[tokio::test]
async fn test_request_counts_cut_receive_makes_the_same_store_calls_with_many_lists_on_their_way(
) -> TestResult {
    on_scripted_backend(cut_receives).await
}

async fn cut_receives(lab: &Lab) -> TestResult {
    let small = Box::pin(cut_receive(lab, SIZES[0])).await?;
    let large = Box::pin(cut_receive(lab, SIZES[1])).await?;
    assert_same_calls(&[small, large], "more lists on their way");
    Ok(())
}

/// What a receive costs that ends after its first message for a call that waits, in a wallet
/// whose list to each of `contacts` contacts is still on its way: they have no app that takes one.
async fn cut_receive(lab: &Lab, contacts: usize) -> TestResult<Cost> {
    let own = |number: usize| format!("cut-{contacts}-{number}");
    let mut owner = Box::pin(lab.enroll(&own(0))).await?;
    let scopes = AppScopes::new().request().pay().manage_contacts().build()?;
    let (mut wallet, _) = Box::pin(lab.join(&mut owner, "wallet", scopes)).await?;
    let offer = || list("btc-lightning-bolt12", "lno1offer");
    let mut senders = Vec::new();
    for number in 1..=contacts {
        let mut owner = Box::pin(lab.enroll(&own(number))).await?;
        let scopes = AppScopes::new().request().manage_contacts().build()?;
        let (mut contact, _) = Box::pin(lab.join(&mut owner, "contact", scopes)).await?;
        Box::pin(admit_each_other(&mut wallet, &mut contact)).await?;
        Box::pin(wallet.publish_list_to(contact.identity(), offer()?)).await?;
        senders.push(contact);
    }
    Box::pin(read_all(&mut wallet)).await?;
    for contact in senders.iter_mut().take(SIZES[0]) {
        Box::pin(contact.publish_list_to(wallet.identity(), offer()?)).await?;
    }
    let waiting = WaitingCalls::default();
    let _call = waiting.add();
    let (read, span, calls) = Box::pin(lab.measure_unfiled(&CUT_RECEIVE.action, async {
        Ok(Box::pin(wallet.receive_until_called(&waiting)).await?)
    }))
    .await?;
    assert!(read.report.more && read.applied.len() == 1, "{read:?}");
    Ok(Cost::of(&CUT_RECEIVE, &span, &calls)?)
}

/// Count every subject on every axis at both sizes, then check each subject's file and its
/// growth.
async fn growth(lab: &Lab) -> TestResult {
    // By subject, then by axis.
    let mut costs: Vec<Vec<Pair>> = vec![Vec::new(); SUBJECTS.len()];
    for axis in Axis::ALL {
        let mut pairs: Vec<Pair> = vec![Pair::default(); SUBJECTS.len()];
        for (size, items) in SIZES.into_iter().enumerate() {
            let measured = Box::pin(history(lab, axis, items)).await?;
            for (pair, cost) in pairs.iter_mut().zip(measured) {
                pair[size] = cost;
            }
        }
        for (of_subject, pair) in costs.iter_mut().zip(pairs) {
            of_subject.push(pair);
        }
    }
    // Each subject's file name, its text and its growth failures. Every growth is judged
    // before any file is written: a run that fails writes no file, as in `Lab::finish`.
    let judged: Vec<(String, String, Vec<String>)> = SUBJECTS
        .iter()
        .zip(&costs)
        .map(|(subject, pairs)| {
            let misses = Axis::ALL
                .into_iter()
                .zip(pairs)
                .filter_map(|(axis, pair)| judge(subject, axis, pair, GROWTH_GAPS).err())
                .collect();
            (
                format!("growth/{}", subject.action.name),
                render(subject, pairs),
                misses,
            )
        })
        .collect();
    let files_checked = checks_files(
        observed::writing(),
        judged.iter().all(|(_, _, misses)| misses.is_empty()),
    );
    let mut failures = Vec::new();
    for (name, text, misses) in judged {
        if files_checked {
            if let Err(mismatch) = observed::check(lab.world.backend(), &name, &text) {
                failures.push(format!("{name}: {mismatch}"));
            }
        }
        failures.extend(misses);
    }
    if !files_checked {
        failures.push(not_written());
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n\n").into())
    }
}

/// Whether the growth files are compared, or written while `writing`: a run whose growth
/// failed a judge (`judged_well` false) writes none.
fn checks_files(writing: bool, judged_well: bool) -> bool {
    !writing || judged_well
}

/// On identities of their own, `items` items of `axis` history, the warm-up, and each
/// subject counted once, in order.
async fn history(lab: &Lab, axis: Axis, items: usize) -> TestResult<Vec<Cost>> {
    let names = ["payer", "seller", "other"].map(|role| format!("{role}-{}{items}", axis.name()));
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut owners = Box::pin(lab.enroll_on_one_dispatch(&names)).await?;
    // Each app both sells and pays, so that each axis builds on both.
    let scopes = || AppScopes::new().request().pay().manage_contacts().build();
    let (mut wallet, wallet_store) =
        Box::pin(lab.join(&mut owners[0], "wallet", scopes()?)).await?;
    let (mut shop, _) = Box::pin(lab.join(&mut owners[1], "shop", scopes()?)).await?;
    let (mut other, _) = Box::pin(lab.join(&mut owners[2], "stall", scopes()?)).await?;
    Box::pin(admit_each_other(&mut wallet, &mut shop)).await?;
    Box::pin(admit_each_other(&mut wallet, &mut other)).await?;
    Box::pin(admit_each_other(&mut shop, &mut other)).await?;
    Box::pin(axis.build(&mut wallet, &mut other, items)).await?;
    Box::pin(axis.build(&mut shop, &mut other, items)).await?;
    Box::pin(warm_up(&mut wallet, &mut shop)).await?;

    let mut costs = Vec::with_capacity(SUBJECTS.len());
    let payer_id = wallet.identity();
    let draft = invoice("0.0003", "order-2", "lnbc-2")?;
    let (sent, span, calls) = Box::pin(lab.measure_unfiled(&SEND.action, async {
        Ok(Box::pin(shop.send_request(payer_id, draft)).await?)
    }))
    .await?;
    assert!(
        matches!(sent.delivery, MessageDelivery::Accepted { .. }),
        "{sent:?}"
    );
    costs.push(Cost::of(&SEND, &span, &calls)?);

    let (read, span, calls) = Box::pin(lab.measure_unfiled(&RECEIVE.action, async {
        Ok(Box::pin(wallet.receive(None)).await?)
    }))
    .await?;
    assert!(read.applied.contains(&sent.msg_id), "{read:?}");
    costs.push(Cost::of(&RECEIVE, &span, &calls)?);

    let request = sent.request.ok_or("the request was not recorded")?;
    let ((), span, calls) =
        Box::pin(lab.measure_unfiled(&PAY.action, paid(&mut wallet, &request))).await?;
    costs.push(Cost::of(&PAY, &span, &calls)?);

    let app_id = wallet.app_id();
    drop(wallet);
    let (mut wallet, span, calls) = Box::pin(lab.measure_unfiled(
        &LOAD.action,
        lab.load(&owners[0], "wallet", app_id, wallet_store),
    ))
    .await?;
    costs.push(Cost::of(&LOAD, &span, &calls)?);

    Box::pin(wallet.resume_payments()).await?;
    let (_, span, calls) = Box::pin(lab.measure_unfiled(&RESUME.action, async {
        Ok(Box::pin(wallet.resume_payments()).await?)
    }))
    .await?;
    costs.push(Cost::of(&RESUME, &span, &calls)?);
    Ok(costs)
}

/// The payments the wallet made before each count of its full journal checks.
const PAST_PAYMENTS: [usize; 2] = [5, 50];

/// The journal entries an action checked in full, its messages' signatures included
/// ([`paykit_sdk::Paykit::journal_checks`]): as many however many payments the wallet made
/// before. Counted as calls of the check, which no request or store call shows.
#[tokio::test]
async fn test_request_counts_full_journal_checks_do_not_grow_with_payments() -> TestResult {
    on_scripted_backend(full_journal_checks).await
}

async fn full_journal_checks(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(true)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    let mut made = 0;
    let mut counts = Vec::new();
    for past in PAST_PAYMENTS {
        while made < past {
            let request = Box::pin(request_received(wallet, shop, &format!("past-{made}"))).await?;
            Box::pin(paid(wallet, &request)).await?;
            made += 1;
        }
        let request = Box::pin(request_received(wallet, shop, &format!("past-{made}"))).await?;
        let start = wallet.journal_checks();
        Box::pin(paid(wallet, &request)).await?;
        made += 1;
        let pay_request = wallet.journal_checks() - start;
        // The first list of a handle verifies every entry it shows, later ones what changed.
        Box::pin(wallet.payments()).await?;
        let start = wallet.journal_checks();
        Box::pin(wallet.payments()).await?;
        let payments = wallet.journal_checks() - start;
        let start = wallet.journal_checks();
        Box::pin(wallet.resume_payments()).await?;
        let resume_payments = wallet.journal_checks() - start;
        let start = wallet.journal_checks();
        Box::pin(wallet.requests()).await?;
        let requests = wallet.journal_checks() - start;
        counts.push([
            ("pay_request", pay_request),
            ("payments", payments),
            ("resume_payments", resume_payments),
            ("requests", requests),
        ]);
    }
    assert_eq!(counts[0], counts[1], "after {PAST_PAYMENTS:?} payments");
    Ok(())
}

/// `values` at N and at 8N.
fn both(values: [u64; 2]) -> String {
    format!("{} at N, {} at 8N", values[0], values[1])
}

/// The text of `subject`'s growth file: each axis's counts at N and at 8N, and what they
/// show.
fn render(subject: &Subject, pairs: &[Pair]) -> String {
    let mut out = format!(
        "# Growth with history of one action (request_counts/growth.rs): written by\n\
         # `cargo test -p paykit-sdk --test request_counts`. Update it only for an intended\n\
         # change, with PAYKIT_WRITE_REQUEST_COUNTS=1, and explain the change in the pull\n\
         # request.\n\n\
         action: {}\nwhat: {}\ncounted up to: {}\nhistory: N = {}, 8N = {} items\n",
        subject.action.name, subject.action.what, subject.upto, SIZES[0], SIZES[1]
    );
    for (axis, pair) in Axis::ALL.into_iter().zip(pairs) {
        let of = |value: fn(&Cost) -> u64| both([value(&pair[0]), value(&pair[1])]);
        let _ = write!(
            out,
            "\naxis: {}\n  history: {}\n  requests: {}\n  rounds: {}\n  store calls: {}\n  \
             entries read or scanned: {}\n  store bytes scanned: {}\n  \
             reads by key family (calls; entries; bytes):\n",
            axis.name(),
            axis.history(),
            of(|cost| cost.requests),
            of(|cost| cost.rounds),
            of(|cost| cost.store_calls),
            of(|cost| cost.entries),
            of(|cost| cost.scanned),
        );
        for family in families(pair) {
            let [n, n8] = [0, 1].map(|size| reads(&pair[size], family));
            let shown = if family.is_empty() {
                "(all keys)"
            } else {
                family
            };
            let _ = writeln!(
                out,
                "    {shown}: {}; {}; {}",
                both([n.calls, n8.calls]),
                both([n.entries, n8.entries]),
                both([n.bytes, n8.bytes])
            );
        }
        let _ = writeln!(
            out,
            "  verdict: {}",
            verdict(subject, axis, pair, GROWTH_GAPS)
        );
    }
    out
}

/// Every key family either size read.
fn families(pair: &Pair) -> BTreeSet<&str> {
    pair.iter()
        .flat_map(|cost| cost.families.keys().map(String::as_str))
        .collect()
}

fn reads(cost: &Cost, family: &str) -> Reads {
    cost.families.get(family).copied().unwrap_or_default()
}

/// The key families whose calls or entries differ between N and 8N.
fn growing_families(pair: &Pair) -> Vec<&str> {
    families(pair)
        .into_iter()
        .filter(|family| {
            let [n, n8] = [reads(&pair[0], family), reads(&pair[1], family)];
            (n.calls, n.entries) != (n8.calls, n8.entries)
        })
        .collect()
}

/// Whether the store work, in calls and entries, differs between N and 8N.
fn store_grows(pair: &Pair) -> bool {
    pair[0].store_calls != pair[1].store_calls || !growing_families(pair).is_empty()
}

/// `to - from` per item added between N and 8N, to a tenth, negative where the work
/// shrinks: `-0.0` is a shrink of less than a tenth per item.
fn per_item(from: u64, to: u64) -> String {
    let added = (SIZES[1] - SIZES[0]) as u64;
    let sign = if to < from { "-" } else { "" };
    let tenths = to.abs_diff(from) * 10 / added;
    format!("{sign}{}.{}", tenths / 10, tenths % 10)
}

/// What the counts on `axis` show, for the file. A growth of an action on a single record is
/// called a known gap only when `gaps` has an entry for its action and axis; [`judge`] says
/// whether the growth matches that entry.
fn verdict(subject: &Subject, axis: Axis, pair: &Pair, gaps: &[GrowthGap]) -> String {
    let [n, n8] = pair;
    if n.requests != n8.requests || n.rounds != n8.rounds {
        return "the requests or rounds grow with history".to_owned();
    }
    if !store_grows(pair) {
        return "flat".to_owned();
    }
    if !subject.single_record {
        return format!(
            "slope of {} store calls, {} entries and {} bytes scanned per item added",
            per_item(n.store_calls, n8.store_calls),
            per_item(n.entries, n8.entries),
            per_item(n.scanned, n8.scanned)
        );
    }
    let families = growing_families(pair).join(", ");
    if gaps
        .iter()
        .any(|gap| gap.action == subject.action.name && gap.axis == axis)
    {
        format!("known gap: the store work grows with unrelated history, in {families}")
    } else {
        format!(
            "the store work grows with unrelated history, not recorded as a known gap, in \
             {families}"
        )
    }
}

/// Judge `subject`'s `pair` on `axis` against `gaps`.
fn judge(subject: &Subject, axis: Axis, pair: &Pair, gaps: &[GrowthGap]) -> Result<(), String> {
    let action = subject.action.name;
    let at = format!("{action}, axis {}", axis.name());
    let [n, n8] = pair;
    if n.requests != n8.requests || n.rounds != n8.rounds {
        return Err(format!(
            "{at}: the requests or rounds grow with history: {} requests in {} rounds at N, \
             {} in {} at 8N. An action's requests and rounds stay the same whatever the \
             wallet holds.",
            n.requests, n.rounds, n8.requests, n8.rounds
        ));
    }
    if !subject.single_record {
        return Ok(());
    }
    let grows = store_grows(pair);
    let measured = format!(
        "store calls {}, entries {}, growing in [{}]",
        both([n.store_calls, n8.store_calls]),
        both([n.entries, n8.entries]),
        growing_families(pair).join(", ")
    );
    match gaps
        .iter()
        .find(|gap| gap.action == action && gap.axis == axis)
    {
        None if !grows => Ok(()),
        None => Err(format!(
            "{at}: an action on a single record does more store work as unrelated history \
             grows: {measured}. Fix the code that reads the history: no growth \
             is added to GROWTH_GAPS (request_counts/growth.rs)."
        )),
        Some(_) if !grows => Err(format!(
            "{at}: the growth stopped: the store calls and entries are the same at N and at \
             8N. Remove its entry from GROWTH_GAPS in the same pull request."
        )),
        Some(gap) => {
            // In the order the measured families come in, whatever the entry's order.
            let mut families = gap.families.to_vec();
            families.sort_unstable();
            let recorded = format!(
                "store calls {}, entries {}, growing in [{}]",
                both(gap.store_calls),
                both(gap.entries),
                families.join(", ")
            );
            if recorded == measured {
                return Ok(());
            }
            let tracked = gap
                .tracking
                .map_or_else(String::new, |issue| format!(", tracked in {issue}"));
            Err(format!(
                "{at}: the growth changed: {measured}, against the {recorded} its entry \
                 records ({}{tracked}). If N and 8N are further apart now, fix the code \
                 that reads the history. Otherwise update the entry in GROWTH_GAPS in the same \
                 pull request.",
                gap.reason
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::Stamp;

    /// A cost of `store_calls` calls, reading `entries` journal entries.
    fn cost(store_calls: u64, entries: u64) -> Cost {
        let reads = Reads {
            calls: 1,
            entries,
            bytes: entries * 100,
        };
        Cost {
            requests: 6,
            rounds: 6,
            store_calls,
            entries,
            scanned: reads.bytes,
            families: [("p/paykit/j/".to_owned(), reads)].into_iter().collect(),
        }
    }

    const GAP: GrowthGap = GrowthGap {
        action: "pay_request_warm",
        axis: Axis::Journal,
        store_calls: [10, 10],
        entries: [5, 33],
        families: &["p/paykit/j/"],
        reason: "it reads the whole journal",
        tracking: None,
    };

    /// An action from 0 ms to 160 ms whose only call is the rail's `pay`, entered at 80 ms
    /// and returned at 120 ms, if `paid`.
    fn span_and_calls(paid: bool) -> (ActionSpan, Vec<Call>) {
        let span = ActionSpan {
            start: Stamp { seq: 0, ms: 0 },
            end: Some(Stamp { seq: 3, ms: 160 }),
        };
        let pay = Call {
            action: Some(0),
            at: Stamp { seq: 1, ms: 80 },
            kind: CallKind::Rail {
                method: "pay",
                returned: Some(Stamp { seq: 2, ms: 120 }),
            },
        };
        (span, if paid { vec![pay] } else { Vec::new() })
    }

    #[test]
    fn test_request_counts_growth_counts_up_to_the_mark() {
        let (span, calls) = span_and_calls(true);
        assert_eq!(Cost::of(&PAY, &span, &calls).map(|cost| cost.rounds), Ok(1));
    }

    #[test]
    fn test_request_counts_growth_refuses_a_missing_mark() {
        // A payment that never entered the rail's pay has no money_can_move mark.
        let (span, calls) = span_and_calls(false);
        let error = Cost::of(&PAY, &span, &calls).expect_err("a missing mark passed");
        assert_eq!(
            error,
            "pay_request_warm: the action has no `money_can_move` mark"
        );
        // An action judged when the user sees the result always has that mark.
        assert!(Cost::of(&SEND, &span, &calls).is_ok());
    }

    #[test]
    fn test_request_counts_growth_accepts_flat_store_work() {
        let pair = [cost(10, 5), cost(10, 5)];
        assert_eq!(judge(&PAY, Axis::Journal, &pair, &[]), Ok(()));
        assert_eq!(verdict(&PAY, Axis::Journal, &pair, &[]), "flat");
    }

    #[test]
    fn test_request_counts_growth_counts_entries_not_longer_values() {
        // The same entries in more bytes: a sequence number took another digit.
        let mut longer = cost(10, 5);
        longer.scanned += 3;
        if let Some(reads) = longer.families.get_mut("p/paykit/j/") {
            reads.bytes += 3;
        }
        assert_eq!(
            judge(&PAY, Axis::Records, &[cost(10, 5), longer], &[]),
            Ok(())
        );
    }

    #[test]
    fn test_request_counts_growth_refuses_growing_requests() {
        let mut more = cost(10, 5);
        more.rounds = 7;
        let error =
            judge(&PAY, Axis::Records, &[cost(10, 5), more], &[]).expect_err("more rounds passed");
        assert!(
            error.contains("the requests or rounds grow with history"),
            "{error}"
        );
        // Not even a load may add requests or rounds.
        let mut more = cost(10, 5);
        more.requests = 7;
        assert!(judge(&LOAD, Axis::Records, &[cost(10, 5), more], &[]).is_err());
    }

    #[test]
    fn test_request_counts_growth_refuses_unknown_store_growth() {
        let pair = [cost(10, 5), cost(10, 33)];
        let error = judge(&PAY, Axis::Journal, &pair, &[]).expect_err("a growth passed");
        assert!(error.contains("growing in [p/paykit/j/]"), "{error}");
    }

    #[test]
    fn test_request_counts_growth_accepts_a_known_gap_as_recorded() {
        let pair = [cost(10, 5), cost(10, 33)];
        assert_eq!(judge(&PAY, Axis::Journal, &pair, &[GAP]), Ok(()));
        // The entry is of its own axis only.
        assert!(judge(&PAY, Axis::Records, &pair, &[GAP]).is_err());
    }

    #[test]
    fn test_request_counts_growth_accepts_a_known_gap_in_any_family_order() {
        // Two families grow: the journal and the sent messages.
        let grown = |entries: u64| {
            let mut cost = cost(10, entries);
            let reads = Reads {
                calls: 1,
                entries,
                bytes: entries * 100,
            };
            cost.entries += entries;
            cost.families.insert("sent/".to_owned(), reads);
            cost
        };
        let pair = [grown(5), grown(33)];
        let gap = GrowthGap {
            entries: [10, 66],
            families: &["sent/", "p/paykit/j/"],
            ..GAP
        };
        assert_eq!(judge(&PAY, Axis::Journal, &pair, &[gap]), Ok(()));
        // A family missing from the entry is still a change.
        let gap = GrowthGap {
            families: &["sent/"],
            ..gap
        };
        let error = judge(&PAY, Axis::Journal, &pair, &[gap]).expect_err("a change passed");
        assert!(error.contains("the growth changed"), "{error}");
    }

    #[test]
    fn test_request_counts_growth_refuses_a_known_gap_that_changed() {
        for pair in [
            [cost(10, 5), cost(10, 61)],
            [cost(10, 5), cost(10, 20)],
            [cost(10, 5), cost(11, 33)],
        ] {
            let error = judge(&PAY, Axis::Journal, &pair, &[GAP]).expect_err("a change passed");
            assert!(error.contains("the growth changed"), "{error}");
        }
    }

    #[test]
    fn test_request_counts_growth_verdict_calls_only_a_recorded_growth_a_known_gap() {
        let pair = [cost(10, 5), cost(10, 33)];
        assert_eq!(
            verdict(&PAY, Axis::Journal, &pair, &[GAP]),
            "known gap: the store work grows with unrelated history, in p/paykit/j/"
        );
        let unrecorded = "the store work grows with unrelated history, not recorded as a known \
                          gap, in p/paykit/j/";
        assert_eq!(verdict(&PAY, Axis::Journal, &pair, &[]), unrecorded);
        // The entry is of its own axis only.
        assert_eq!(verdict(&PAY, Axis::Records, &pair, &[GAP]), unrecorded);
    }

    #[test]
    fn test_request_counts_growth_refuses_a_known_gap_that_stopped() {
        let pair = [cost(10, 5), cost(10, 5)];
        let error = judge(&PAY, Axis::Journal, &pair, &[GAP]).expect_err("a stop passed");
        assert!(error.contains("the growth stopped"), "{error}");
    }

    #[test]
    fn test_request_counts_growth_records_the_slope_of_a_load() {
        // One store call and two entries more for each item added.
        let added = (SIZES[1] - SIZES[0]) as u64;
        let pair = [cost(40, 10), cost(40 + added, 10 + 2 * added)];
        assert_eq!(judge(&LOAD, Axis::Records, &pair, &[]), Ok(()));
        assert_eq!(
            verdict(&LOAD, Axis::Records, &pair, &[]),
            "slope of 1.0 store calls, 2.0 entries and 200.0 bytes scanned per item added"
        );
    }

    #[test]
    fn test_request_counts_growth_records_a_shrinking_slope_as_negative() {
        let added = (SIZES[1] - SIZES[0]) as u64;
        // One store call fewer for each item added, one entry fewer in all, less than a
        // tenth per item, and its 100 bytes.
        let pair = [cost(40 + added, 10), cost(40, 9)];
        assert_eq!(
            verdict(&LOAD, Axis::Records, &pair, &[]),
            "slope of -1.0 store calls, -0.0 entries and -7.1 bytes scanned per item added"
        );
        assert_eq!(per_item(10, 10), "0.0");
        assert_eq!(per_item(10 + 3 * added, 10), "-3.0");
    }

    #[test]
    fn test_request_counts_growth_writes_no_file_after_a_failed_judge() {
        assert!(checks_files(true, true));
        assert!(!checks_files(true, false));
        // Comparing, the files are checked whatever the judges say.
        assert!(checks_files(false, false));
        assert!(checks_files(false, true));
    }

    #[test]
    fn test_request_counts_growth_gaps_are_consistent() {
        for (at, gap) in GROWTH_GAPS.iter().enumerate() {
            assert!(
                GROWTH_GAPS[..at]
                    .iter()
                    .all(|other| (other.action, other.axis) != (gap.action, gap.axis)),
                "{} has two entries on one axis",
                gap.action
            );
            let subject = SUBJECTS
                .iter()
                .find(|subject| subject.action.name == gap.action);
            assert!(
                subject.is_some_and(|subject| subject.single_record),
                "{} is no counted action on a single record",
                gap.action
            );
            assert!(
                !gap.families.is_empty() && !gap.reason.is_empty(),
                "{}",
                gap.action
            );
            // While writing, a new growth file may not be in place yet: another test writes
            // it.
            assert!(
                observed::writing()
                    || observed::shared_path(&format!("growth/{}", gap.action)).is_file(),
                "{} has no growth file",
                gap.action
            );
        }
    }

    #[test]
    fn test_request_counts_growth_files_are_of_subjects_only() -> std::io::Result<()> {
        for name in observed::committed("growth")? {
            assert!(
                SUBJECTS
                    .iter()
                    .any(|subject| name == format!("{}.txt", subject.action.name)),
                "observed/growth/{name} is the file of no subject counted here: remove it"
            );
        }
        Ok(())
    }
}
