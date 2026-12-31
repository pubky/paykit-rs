//! The calls for many contacts at once, as after an import and before leaving: what adding,
//! removing, sharing a list with and taking it back from 1, 20 and 70 contacts asks of the own
//! servers, up to four requests at the same time for the contacts and one after the other for the
//! lists, and how many rounds the lists and the withdrawals then take to their contacts, each on
//! its own way. Each contact's store work must not grow with the number of the others. And what an
//! app pays that takes its lists back in calls of eight, or has a few new contacts among those of a
//! call. Counted on the scripted backend only, and no file is written.

use std::collections::BTreeMap;
use std::future::Future;

use futures_util::future::join_all;
use paykit_sdk::{
    AppScopes, ListCall, ListsCall, MessageDelivery, Paykit, PeerWork, PeersCall, StepAnswer,
    StepAsk,
};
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

/// What contacts' servers answered, each with the work it was asked for.
pub type Answered = Vec<(PeerWork, StepAnswer)>;

/// What a step cost.
#[derive(Debug)]
struct Cost {
    /// The requests to the own servers.
    own: u64,
    /// The requests to the contacts' servers.
    theirs: u64,
    rounds: u64,
    store_calls: u64,
    gets: u64,
    /// The commits to the store.
    commits: u64,
    /// How often the app looked through all entries of a kind, by their key family.
    scans: BTreeMap<String, u64>,
}

impl Cost {
    fn scans(&self, family: &str) -> u64 {
        self.scans.get(family).copied().unwrap_or(0)
    }

    fn all_scans(&self) -> u64 {
        self.scans.values().sum()
    }
}

fn cost(span: &ActionSpan, calls: &[Call]) -> TestResult<Cost> {
    let end = span.end.as_ref().ok_or("the step didn't end")?;
    let mut cost = Cost {
        own: 0,
        theirs: 0,
        rounds: rounds(end.ms - span.start.ms),
        store_calls: 0,
        gets: 0,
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
                match store.method {
                    StoreMethod::Scan => {
                        *cost.scans.entry(store.family.clone()).or_default() += 1;
                    }
                    StoreMethod::Commit | StoreMethod::CommitIf => cost.commits += 1,
                    StoreMethod::Get => cost.gets += 1,
                    StoreMethod::Acquire => {}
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
    send_on(wallet, Vec::new()).await
}

/// Take what contacts' servers `answered` and go on until nothing is left to send.
pub async fn send_on(wallet: &mut Paykit, mut answered: Answered) -> TestResult {
    loop {
        let asks = asks_due(wallet, answered).await?;
        if asks.is_empty() {
            return Ok(());
        }
        answered = answers(asks).await;
    }
}

/// What to ask contacts' servers next, once they `answered` what was asked before.
pub async fn asks_due(
    wallet: &mut Paykit,
    answered: Answered,
) -> TestResult<Vec<(PeerWork, StepAsk)>> {
    let mut asks = Vec::new();
    for (work, answer) in answered {
        let ask = Box::pin(wallet.peer_step(&work, Some(answer))).await?;
        asks.extend(ask.map(|ask| (work, ask)));
    }
    for work in wallet.work_due() {
        let ask = Box::pin(wallet.peer_step(&work, None)).await?;
        asks.extend(ask.map(|ask| (work, ask)));
    }
    Ok(asks)
}

/// Ask all of `asks` at the same time, which needs no wallet.
pub async fn answers(asks: Vec<(PeerWork, StepAsk)>) -> Answered {
    let asks = asks.into_iter();
    join_all(asks.map(|(work, ask)| async move { (work, ask.ask().await) })).await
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

/// Make `step` and count what it costs.
async fn measured<T>(
    lab: &Lab,
    step: impl Future<Output = TestResult<T>>,
) -> TestResult<(T, Cost)> {
    let (made, span, calls) = Box::pin(lab.measure_unfiled(&MANY, step)).await?;
    Ok((made, cost(&span, &calls)?))
}

/// A wallet called `name`, and `count` others that keep it as a contact.
async fn wallet_and_contacts(
    lab: &Lab,
    name: &str,
    count: usize,
) -> TestResult<(Paykit, Vec<[u8; 32]>)> {
    let mut owner = Box::pin(lab.enroll(name)).await?;
    let scopes = AppScopes::new().pay().request().manage_contacts().build()?;
    let (mut wallet, _) = Box::pin(lab.join(&mut owner, "wallet", scopes)).await?;
    wallet.send_apart(true);
    let mut contacts = Vec::new();
    for n in 0..count {
        let mut owner = Box::pin(lab.enroll(&format!("{name}-{n}"))).await?;
        let scopes = AppScopes::new().pay().manage_contacts().build()?;
        let (mut payer, _) = Box::pin(lab.join(&mut owner, "wallet", scopes)).await?;
        Box::pin(payer.keep_peer(&wallet.identity())).await?;
        contacts.push(payer.identity());
    }
    Ok((wallet, contacts))
}

/// A list for each of `contacts`, each with a payload of its own.
fn lists_for(contacts: &[[u8; 32]]) -> TestResult<Vec<ListCall>> {
    let mut lists = Vec::new();
    for (n, recipient) in contacts.iter().enumerate() {
        lists.push(ListCall::Publish {
            recipient: *recipient,
            endpoints: list("btc-lightning-bolt12", &format!("lno1offer{n}"))?,
        });
    }
    Ok(lists)
}

fn withdrawals_from(contacts: &[[u8; 32]]) -> Vec<ListCall> {
    let withdraw = |recipient: &[u8; 32]| ListCall::Withdraw {
        recipient: *recipient,
    };
    contacts.iter().map(withdraw).collect()
}

/// What `count` contacts cost, one call for each step: adding them, sharing a list with each,
/// sending the lists, taking all of them back, sending the withdrawals, and removing the
/// contacts.
async fn journey(lab: &Lab, count: usize) -> TestResult<[Cost; 6]> {
    let name = format!("many-{count}");
    let (mut wallet, contacts) = wallet_and_contacts(lab, &name, count).await?;

    let call = PeersCall::keep(&contacts);
    let ((), added) = measured(lab, all_turns(&mut wallet, call)).await?;
    assert_eq!(admitted(&wallet, &contacts).await?, count);

    let lists = lists_for(&contacts)?;
    let (messages, shared) = measured(lab, queue(&mut wallet, lists)).await?;
    let ((), lists_sent) = measured(lab, send(&mut wallet)).await?;
    accepted(&wallet, &messages).await?;

    let lists = withdrawals_from(&contacts);
    let (messages, withdrawn) = measured(lab, queue(&mut wallet, lists)).await?;
    let ((), withdrawals_sent) = measured(lab, send(&mut wallet)).await?;
    accepted(&wallet, &messages).await?;

    let call = PeersCall::remove(&contacts);
    let ((), removed) = measured(lab, all_turns(&mut wallet, call)).await?;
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
        // The app holds the listed counters of the lists it takes back.
        let read_again = if count < 4 { contacts } else { 0 };
        let batches = contacts.div_ceil(ENTRIES);
        let turns = batches.div_ceil(AT_ONCE);
        // More than four contacts: one read of the lists, and only what is there is written.
        let read = u64::from(count > 4);
        // Sharing looks at the deny list first.
        let (share, withdraw) = (counters + batches + 1, read_again + batches);
        for (cost, requests, rounds) in [
            (added, batches, turns),
            (shared, share, share),
            (withdrawn, withdraw, withdraw),
            (removed, read + batches, read + turns),
        ] {
            assert_eq!(cost.own, requests, "{count} contacts");
            // Only the batches of a turn go at the same time, and no contact's server is asked.
            assert_eq!((cost.rounds, cost.theirs), (rounds, 0));
        }
        // A batch of lists stores its choices, which of the lists it replaces arrived, itself, its
        // answer and what follows in one commit each, however many lists it has.
        assert_eq!(shared.commits, 4 * batches + counters, "{count} contacts");
        let commits = 6 * batches + read_again;
        assert_eq!(withdrawn.commits, commits, "{count} contacts");
        // The batches of a turn are saved in one commit, marked as sent in one, and the messages
        // to their contacts are queued in one. Only the answers take a commit each. A payment that
        // waits for the turn waits for all of these.
        assert_eq!(added.commits, 3 * turns + batches, "{added:?}");
        // One look for each batch at the lists shared before, or at the queued messages: both
        // grow with the contacts.
        for looks in [shared.scans("p/paykit/lrec/"), withdrawn.scans("out/")] {
            assert!(looks <= batches, "{shared:?} {withdrawn:?}");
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

/// What taking back the lists of `count` contacts costs, each call for eight of them, and the first
/// receive after those.
async fn taken_back(lab: &Lab, count: usize) -> TestResult<(Vec<Cost>, Cost)> {
    let name = format!("back-{count}");
    let (mut wallet, contacts) = wallet_and_contacts(lab, &name, count).await?;
    all_turns(&mut wallet, PeersCall::keep(&contacts)).await?;
    queue(&mut wallet, lists_for(&contacts)?).await?;
    send(&mut wallet).await?;
    Box::pin(wallet.receive(None)).await?;
    let mut calls = Vec::new();
    for eight in contacts.chunks(8) {
        let lists = withdrawals_from(eight);
        calls.push(measured(lab, queue(&mut wallet, lists)).await?.1);
    }
    send(&mut wallet).await?;
    let receive = async {
        Box::pin(wallet.receive(None)).await?;
        Ok(())
    };
    let ((), received) = measured(lab, receive).await?;
    Ok((calls, received))
}

#[tokio::test]
async fn test_request_counts_lists_taken_back_in_calls_of_eight() -> TestResult {
    on_scripted_backend(calls_of_eight).await
}

/// An app that takes its lists back in calls of eight pays the same for each, however many lists
/// it holds, and its next receive notes that all of them arrived, eight in one commit.
async fn calls_of_eight(lab: &Lab) -> TestResult {
    let (few, received_few) = Box::pin(taken_back(lab, 16)).await?;
    let (many, received_many) = Box::pin(taken_back(lab, 56)).await?;
    println!("a call: {:?}", few[0]);
    println!("receives: {received_few:?} {received_many:?}");
    let of_call = |cost: &Cost| (cost.own, cost.gets, cost.all_scans(), cost.commits);
    for cost in few.iter().chain(&many) {
        assert_eq!(of_call(cost), of_call(&few[0]), "{cost:?}");
        // The counters were listed when the lists were shared, so only the batch is sent.
        assert_eq!((cost.own, cost.scans("ocert/")), (1, 8), "{cost:?}");
        // The publications kept for a contact are looked through once, and the batches that wait
        // for an answer not once for each list.
        assert_eq!(cost.scans("p/paykit/lp/"), 8, "{cost:?}");
        assert!(cost.scans("opq/") < 8, "{cost:?}");
    }
    // The feed shows the app its own writes, and the client looks for the certificate of each.
    // Nothing else is looked through for each list.
    let of_receive = |cost: &Cost| (cost.own, cost.all_scans() - cost.scans("ocert/"));
    assert_eq!(of_receive(&received_few), of_receive(&received_many));
    let more = (56 - 16) / ENTRIES;
    assert_eq!(received_many.commits, received_few.commits + more);
    Ok(())
}

#[tokio::test]
async fn test_request_counts_lists_for_known_and_new_contacts_take_one_listing() -> TestResult {
    on_scripted_backend(known_and_new).await
}

/// A call that changes the lists of known contacts and shares one with new ones, three among each
/// eight, reads the counters of all of them at once, however many turns it takes. So does one whose
/// first eight are known, and whose later known ones keep the list they have.
async fn known_and_new(lab: &Lab) -> TestResult {
    for (count, every_turn) in [(16, true), (40, true), (24, false), (40, false)] {
        let name = format!("mixed-{count}-{every_turn}");
        let (mut wallet, contacts) = wallet_and_contacts(lab, &name, count).await?;
        all_turns(&mut wallet, PeersCall::keep(&contacts)).await?;
        let (mut shared, mut lists) = (Vec::new(), Vec::new());
        for (n, shared_first) in lists_for(&contacts)?.into_iter().enumerate() {
            let new = n % 8 < 3 && (every_turn || n >= 8);
            if !new {
                shared.push(shared_first.clone());
            }
            lists.push(if !new && (every_turn || n < 8) {
                ListCall::Publish {
                    recipient: contacts[n],
                    endpoints: list("btc-lightning-bolt12", &format!("lno1changed{n}"))?,
                }
            } else {
                shared_first
            });
        }
        queue(&mut wallet, shared).await?;
        send(&mut wallet).await?;
        let (messages, cost) = measured(lab, queue(&mut wallet, lists)).await?;
        println!("{count} known and new, {every_turn}: {cost:?}");
        assert_eq!(messages.len(), count);
        // One listing reads the counters, after the own directory.
        let batches = (count as u64).div_ceil(ENTRIES);
        assert_eq!(cost.own, 2 + batches, "{cost:?}");
    }
    Ok(())
}

#[tokio::test]
async fn test_request_counts_remove_packs_present_contacts_across_absent_ones() -> TestResult {
    on_scripted_backend(remove_packs_across_absent).await
}

/// Removing present contacts interleaved with absent ones packs present contacts into full
/// batches of eight instead of sending sparse batches split by the absent entries, while
/// all-absent removals send no write batches and keep each turn bounded.
async fn remove_packs_across_absent(lab: &Lab) -> TestResult {
    let (mut wallet, contacts) = wallet_and_contacts(lab, "pack-absent", 8).await?;
    all_turns(&mut wallet, PeersCall::keep(&contacts)).await?;
    assert_eq!(admitted(&wallet, &contacts).await?, 8);

    let mut mixed = Vec::with_capacity(32);
    for (i, contact) in contacts.iter().enumerate() {
        mixed.push(*contact);
        for j in 0..3u8 {
            let mut absent = [0xA0u8.wrapping_add(j); 32];
            absent[0] = u8::try_from(i).unwrap();
            mixed.push(absent);
        }
    }
    let ((), removed) = measured(lab, all_turns(&mut wallet, PeersCall::remove(&mixed))).await?;
    println!("mixed 8 present + 24 absent: {removed:?}");
    assert_eq!(admitted(&wallet, &contacts).await?, 0);
    // One read of the lists plus a single batch of eight present contacts (2 rounds total).
    assert_eq!(
        (removed.own, removed.rounds, removed.theirs),
        (2, 2, 0),
        "{removed:?}"
    );

    // Repeating removal with 40 absent contacts sends only the allow-list read, submits no write
    // batches, and bounds local work to at most 32 contacts per turn.
    let mut all_absent = Vec::with_capacity(40);
    for i in 0..40u8 {
        let mut absent = [0xB0u8; 32];
        absent[0] = i;
        all_absent.push(absent);
    }
    let (turn_counts, absent_only) = measured(lab, async {
        let mut call = PeersCall::remove(&all_absent);
        let mut counts = Vec::new();
        while !call.is_done() {
            let answers = wallet.peers_turn(&mut call).await?;
            for one in &answers {
                one.answer.as_ref().map_err(Clone::clone)?;
            }
            counts.push(answers.len());
        }
        Ok(counts)
    })
    .await?;
    println!("all-absent 40: turns={turn_counts:?} {absent_only:?}");
    assert_eq!(turn_counts, [0, 32, 8]);
    assert_eq!(
        (absent_only.own, absent_only.rounds, absent_only.theirs),
        (1, 1, 0),
        "{absent_only:?}"
    );
    Ok(())
}

#[tokio::test]
async fn test_request_counts_remove_trailing_absent_after_full_batch_matches_turns() -> TestResult {
    on_scripted_backend(remove_trailing_absent_after_full_batch).await
}

/// When a full batch of two-reason removals is immediately followed by absent contacts before the
/// 32-contact turn cap, those absent entries are answered in the same turn so the following 32
/// present contacts still fit in one more turn (1 list read + 8 writes in 3 rounds).
async fn remove_trailing_absent_after_full_batch(lab: &Lab) -> TestResult {
    let (mut wallet, contacts) = wallet_and_contacts(lab, "trailing-absent-64", 60).await?;
    all_turns(&mut wallet, PeersCall::keep(&contacts)).await?;
    for contact in &contacts[24..28] {
        Box::pin(wallet.app_mut().invite(contact)).await?;
    }
    assert_eq!(admitted(&wallet, &contacts).await?, 60);

    let mut list = Vec::with_capacity(64);
    list.extend_from_slice(&contacts[..28]);
    for i in 0..4u8 {
        let mut absent = [0xC0u8; 32];
        absent[0] = i;
        list.push(absent);
    }
    list.extend_from_slice(&contacts[28..60]);
    assert_eq!(list.len(), 64);

    let (turn_counts, removed) = measured(lab, async {
        let mut call = PeersCall::remove(&list);
        let mut counts = Vec::new();
        while !call.is_done() {
            let answers = Box::pin(wallet.peers_turn(&mut call)).await?;
            for one in &answers {
                one.answer.as_ref().map_err(Clone::clone)?;
            }
            counts.push(answers.len());
        }
        Ok(counts)
    })
    .await?;
    println!("64-contact trailing absent boundary: turns={turn_counts:?} {removed:?}");
    assert_eq!(admitted(&wallet, &contacts).await?, 0);
    // Turn 1 reads allow lists (0); Turn 2 sends 4 full batches (24 single + 4 double) and answers
    // the 4 trailing absent contacts (32); Turn 3 sends the remaining 32 in 4 full batches (32).
    assert_eq!(turn_counts, [0, 32, 32]);
    assert_eq!(
        (removed.own, removed.rounds, removed.theirs),
        (9, 3, 0),
        "{removed:?}"
    );
    Ok(())
}
