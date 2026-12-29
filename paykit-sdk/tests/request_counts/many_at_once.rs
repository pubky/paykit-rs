//! The calls for many contacts at once, as after an import and before leaving: what adding and
//! removing 1, 20 and 70 contacts asks of the own servers, one request after the other. Each
//! contact's store work must not grow with the number of the others. Counted on the scripted
//! backend only, and no file is written.

use paykit_sdk::{AppScopes, Paykit, PeersCall};

use crate::calls::{ActionSpan, Call, CallKind, Callee};
use crate::lab::{on_scripted_backend, Lab};
use crate::report::{rounds, Action};
use crate::TestResult;

/// The numbers of contacts of a call.
const SIZES: [usize; 3] = [1, 20, 70];

/// The entries a batch holds (Dispatch wire 6.4).
const ENTRIES: u64 = 8;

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
}

fn cost(span: &ActionSpan, calls: &[Call]) -> TestResult<Cost> {
    let end = span.end.as_ref().ok_or("the step didn't end")?;
    let mut cost = Cost {
        own: 0,
        theirs: 0,
        rounds: rounds(end.ms - span.start.ms),
        store_calls: 0,
    };
    for call in calls {
        match &call.kind {
            CallKind::Net(net) => match net.callee {
                Callee::OwnDispatch | Callee::OwnHomeserver => cost.own += 1,
                _ => cost.theirs += 1,
            },
            CallKind::Store(_) => cost.store_calls += 1,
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

/// What `count` contacts cost, one call for each step: adding them and removing them.
async fn journey(lab: &Lab, count: usize) -> TestResult<[Cost; 2]> {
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

    let call = PeersCall::remove(&contacts);
    let ((), span, calls) =
        Box::pin(lab.measure_unfiled(&MANY, all_turns(&mut wallet, call))).await?;
    let removed = cost(&span, &calls)?;
    assert_eq!(admitted(&wallet, &contacts).await?, 0);
    Ok([added, removed])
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
        let [added, removed] = &costs;
        let contacts = count as u64;
        for (cost, batches) in [
            (added, contacts.div_ceil(ENTRIES)),
            (removed, contacts.div_ceil(ENTRIES / 2)),
        ] {
            assert_eq!(cost.own, batches, "{count} contacts");
            // Every request waits for the one before it, and no contact's server is asked.
            assert_eq!((cost.rounds, cost.theirs), (cost.own, 0));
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
