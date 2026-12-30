//! The calls for many contacts at once, as after an import and before leaving: what adding,
//! removing, sharing a list with and taking it back from 1, 20 and 70 contacts asks of the own
//! servers, one request after the other, and how many rounds the lists and the withdrawals then
//! take to their contacts, each on its own way. Each contact's store work must not grow with the
//! number of the others. Counted on the scripted backend only, and no file is written.

use std::collections::BTreeMap;

use futures_util::future::join_all;
use paykit_sdk::{AppScopes, ListCall, ListsCall, MessageDelivery, Paykit, PeersCall};
use pubky_dispatch_client::app::PEERS_ASKED_AT_ONCE;

use crate::calls::{ActionSpan, Call, CallKind, Callee, StoreMethod};
use crate::journeys::list;
use crate::lab::{on_scripted_backend, Lab};
use crate::report::{rounds, Action};
use crate::TestResult;

/// The numbers of contacts of a call.
const SIZES: [usize; 3] = [1, 20, 70];

/// The entries a batch holds (Dispatch wire 6.4): a contact added, a list or a withdrawal.
const ENTRIES: u64 = 8;

/// The batches of contacts that go at the same time.
const AT_ONCE: u64 = 4;

const MANY: Action = Action {
    name: "many_contacts_at_once",
    what: "the wallet makes one call for many contacts",
    window: false,
    store_bytes_vary: true,
};

/// What a step cost.
#[derive(Debug)]
struct Cost {
    /// The requests to the own servers.
    own: u64,
    /// The requests to the contacts' servers.
    theirs: u64,
    rounds: u64,
    store_calls: u64,
    /// The commits to the store.
    commits: u64,
    /// How often the app looked through all entries of a kind, by their key family.
    scans: BTreeMap<String, u64>,
}

impl Cost {
    fn scans(&self, family: &str) -> u64 {
        self.scans.get(family).copied().unwrap_or(0)
    }
}

fn cost(span: &ActionSpan, calls: &[Call]) -> TestResult<Cost> {
    let end = span.end.as_ref().ok_or("the step didn't end")?;
    let mut cost = Cost {
        own: 0,
        theirs: 0,
        rounds: rounds(end.ms - span.start.ms),
        store_calls: 0,
        commits: 0,
        scans: BTreeMap::new(),
    };
    for call in calls {
        match &call.kind {
            CallKind::Net(net) => match net.callee {
                Callee::OwnDispatch | Callee::OwnHomeserver => cost.own += 1,
                _ => cost.theirs += 1,
            },
            CallKind::Store(store) => {
                cost.store_calls += 1;
                let commits = matches!(store.method, StoreMethod::Commit | StoreMethod::CommitIf);
                cost.commits += u64::from(commits);
                if store.method == StoreMethod::Scan {
                    *cost.scans.entry(store.family.clone()).or_default() += 1;
                }
            }
            _ => {}
        }
    }
    Ok(cost)
}

/// How many of `contacts` the wallet's Dispatch admits.
async fn admitted(wallet: &Paykit, contacts: &[[u8; 32]]) -> TestResult<usize> {
    let mut admitted = 0;
    for contact in contacts {
        admitted += usize::from(wallet.admits(contact).await?);
    }
    Ok(admitted)
}

/// Make every turn of `call`, and fail unless each contact is done.
async fn all_turns(wallet: &mut Paykit, mut call: PeersCall) -> TestResult {
    while !call.is_done() {
        for one in Box::pin(wallet.peers_turn(&mut call)).await? {
            one.answer?;
        }
    }
    Ok(())
}

/// Make `calls` and return their messages: each has one to send.
async fn queue(wallet: &mut Paykit, calls: Vec<ListCall>) -> TestResult<Vec<String>> {
    let (mut call, mut sent) = (ListsCall::new(calls), Vec::new());
    while !call.is_done() {
        for answer in Box::pin(wallet.lists_turn(&mut call)).await? {
            sent.push(answer.answer?.ok_or("nothing to send")?);
        }
    }
    Ok(sent)
}

/// Send what is queued, all contacts beside each other, as the bindings do.
async fn send(wallet: &mut Paykit) -> TestResult {
    wallet.flush().await?;
    let mut answered = Vec::new();
    loop {
        let mut asks = Vec::new();
        for (work, answer) in std::mem::take(&mut answered) {
            let ask = Box::pin(wallet.peer_step(&work, Some(answer))).await?;
            asks.extend(ask.map(|ask| (work, ask)));
        }
        for work in wallet.work_due() {
            let ask = Box::pin(wallet.peer_step(&work, None)).await?;
            asks.extend(ask.map(|ask| (work, ask)));
        }
        if asks.is_empty() {
            break;
        }
        let asks = asks.into_iter();
        answered = join_all(asks.map(|(work, ask)| async move { (work, ask.ask().await) })).await;
    }
    Ok(())
}

/// Each of `messages` was accepted.
async fn accepted(wallet: &Paykit, messages: &[String]) -> TestResult {
    for msg_id in messages {
        let delivery = wallet.message_delivery(msg_id).await?;
        let accepted = matches!(delivery, Some(MessageDelivery::Accepted { .. }));
        assert!(accepted, "{delivery:?}");
    }
    Ok(())
}

/// What `count` contacts cost, one call for each step: adding them, sharing a list with each,
/// sending the lists, taking all of them back, sending the withdrawals, and removing the
/// contacts.
async fn journey(lab: &Lab, count: usize) -> TestResult<[Cost; 6]> {
    let mut owner = Box::pin(lab.enroll(&format!("many-{count}"))).await?;
    let scopes = AppScopes::new().pay().request().manage_contacts().build()?;
    let (mut wallet, _) = Box::pin(lab.join(&mut owner, "wallet", scopes)).await?;
    wallet.send_apart(true);
    let mut contacts = Vec::new();
    for n in 0..count {
        let mut owner = Box::pin(lab.enroll(&format!("many-{count}-{n}"))).await?;
        let scopes = AppScopes::new().pay().manage_contacts().build()?;
        let (mut payer, _) = Box::pin(lab.join(&mut owner, "wallet", scopes)).await?;
        Box::pin(payer.keep_peer(&wallet.identity())).await?;
        contacts.push(payer.identity());
    }

    let call = PeersCall::keep(&contacts);
    let ((), span, calls) =
        Box::pin(lab.measure_unfiled(&MANY, all_turns(&mut wallet, call))).await?;
    let added = cost(&span, &calls)?;
    assert_eq!(admitted(&wallet, &contacts).await?, count);

    let mut lists = Vec::new();
    for (n, recipient) in contacts.iter().enumerate() {
        lists.push(ListCall::Publish {
            recipient: *recipient,
            endpoints: list("btc-lightning-bolt12", &format!("lno1offer{n}"))?,
        });
    }
    let queued = Box::pin(lab.measure_unfiled(&MANY, queue(&mut wallet, lists)));
    let (messages, span, calls) = queued.await?;
    let shared = cost(&span, &calls)?;
    let sent = Box::pin(lab.measure_unfiled(&MANY, send(&mut wallet)));
    let ((), span, calls) = sent.await?;
    accepted(&wallet, &messages).await?;
    let lists_sent = cost(&span, &calls)?;

    let withdraw = |recipient: &[u8; 32]| ListCall::Withdraw {
        recipient: *recipient,
    };
    let lists = contacts.iter().map(withdraw).collect();
    let queued = Box::pin(lab.measure_unfiled(&MANY, queue(&mut wallet, lists)));
    let (messages, span, calls) = queued.await?;
    let withdrawn = cost(&span, &calls)?;
    let sent = Box::pin(lab.measure_unfiled(&MANY, send(&mut wallet)));
    let ((), span, calls) = sent.await?;
    accepted(&wallet, &messages).await?;
    let withdrawals_sent = cost(&span, &calls)?;

    let call = PeersCall::remove(&contacts);
    let ((), span, calls) =
        Box::pin(lab.measure_unfiled(&MANY, all_turns(&mut wallet, call))).await?;
    let removed = cost(&span, &calls)?;
    assert_eq!(admitted(&wallet, &contacts).await?, 0);
    Ok([
        added,
        shared,
        lists_sent,
        withdrawn,
        withdrawals_sent,
        removed,
    ])
}

#[tokio::test]
async fn test_request_counts_many_contacts_take_a_request_for_each_batch() -> TestResult {
    on_scripted_backend(many_contacts).await
}

async fn many_contacts(lab: &Lab) -> TestResult {
    let mut of_each = Vec::new();
    for count in SIZES {
        let costs = Box::pin(journey(lab, count)).await?;
        println!("{count} contacts: {costs:?}");
        let [added, shared, lists_sent, withdrawn, withdrawals_sent, removed] = &costs;
        let contacts = count as u64;
        // One listing reads the counters, after the own directory; a few are read one by one.
        let counters = if count < 4 { contacts } else { 2 };
        let lists = counters + contacts.div_ceil(ENTRIES);
        let batches = contacts.div_ceil(ENTRIES);
        let turns = batches.div_ceil(AT_ONCE);
        // More than four contacts: one read of the lists, and only what is there is written.
        let read = u64::from(count > 4);
        for (cost, requests, rounds) in [
            (added, batches, turns),
            // Sharing looks at the deny list first.
            (shared, lists + 1, lists + 1),
            (withdrawn, lists, lists),
            (removed, read + batches, read + turns),
        ] {
            assert_eq!(cost.own, requests, "{count} contacts");
            // Only the batches of a turn go at the same time, and no contact's server is asked.
            assert_eq!((cost.rounds, cost.theirs), (rounds, 0));
        }
        // The batches of a turn are saved in one commit, marked as sent in one, and the messages
        // to their contacts are queued in one. Only the answers take a commit each. A payment that
        // waits for the turn waits for all of these.
        assert_eq!(added.commits, 3 * turns + batches, "{added:?}");
        // One look for each batch at the lists shared before, or at the queued messages: both
        // grow with the contacts.
        for looks in [shared.scans("p/paykit/lrec/"), withdrawn.scans("out/")] {
            assert!(
                looks <= contacts.div_ceil(ENTRIES),
                "{shared:?} {withdrawn:?}"
            );
        }
        // One request to each contact, as many at the same time as there are places. Before the
        // first message to a contact, four more look its service up.
        let turns = contacts.div_ceil(PEERS_ASKED_AT_ONCE as u64);
        for (cost, each) in [(lists_sent, 5), (withdrawals_sent, 1)] {
            assert_eq!((cost.own, cost.theirs), (0, each * contacts));
            assert!(cost.rounds <= each * turns, "{count} contacts: {cost:?}");
        }
        of_each.push(costs.map(|cost| cost.store_calls / contacts));
    }
    let [_, some, many] = &of_each[..] else {
        return Err("three sizes are counted".into());
    };
    for (step, (some, many)) in some.iter().zip(many).enumerate() {
        assert!(many <= some, "step {step}: {some} store calls, then {many}");
    }
    Ok(())
}
