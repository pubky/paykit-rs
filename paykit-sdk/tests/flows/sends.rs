//! Sending apart from the calls of the wallet, as a host does (`Paykit::work_due`,
//! `Paykit::peer_step`): each contact's messages go in steps of their own, and only the
//! contact's own servers hold them up (Dispatch spec 11).

use crate::cancelled_request::uninviting_wallet;
use crate::common::{
    draft, over_hold, request_from, store, World, ALICE_ORIGIN, BOB_ORIGIN, HOUR_MS,
};
use crate::period_payments::monthly;
use crate::publishing::{contacts_shop, lists_signed_to, offered, pays, queued, version};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, MessageDelivery, PayOutcome, PayeeStatus, Paykit, PaykitConfig, PaykitError,
    PeerWork, Refusal, RequestDraft, RequestRef, RequestStatus, ResendSelection, StepAnswer,
    StepAsk, LISTS_REFRESH_MS,
};
use pubky_dispatch_client::app::{
    AppError, AppEvent, Delivery, RecoveryStep, Refusal as ClientRefusal, DOC_CACHE_MS,
    PEERS_ASKED_AT_ONCE, UNDELIVERABLE_QUICK_MS,
};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use pubky_dispatch_core::http::ErrorCode;
use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;

const MINUTE_MS: u64 = 60_000;

/// The one contact whose servers are to be asked for something.
pub(crate) fn due(app: &Paykit) -> PeerWork {
    let [work] = app.work_due().try_into().unwrap();
    work
}

/// The first request to the one contact whose servers are to be asked for something.
pub(crate) async fn asking(app: &mut Paykit) -> (PeerWork, StepAsk) {
    let work = due(app);
    let ask = app.peer_step(&work, None).await.unwrap().unwrap();
    (work, ask)
}

/// The first request to `to`, which is to be asked now.
async fn asking_of(app: &mut Paykit, to: [u8; 32]) -> (PeerWork, StepAsk) {
    let work = app.work_due().into_iter().find(|work| work.contact() == to);
    let work = work.unwrap();
    let ask = app.peer_step(&work, None).await.unwrap().unwrap();
    (work, ask)
}

/// Drive `work` to its end, from the answer to its last request.
pub(crate) async fn finish(app: &mut Paykit, work: &PeerWork, answer: Option<StepAnswer>) {
    let mut next = app.peer_step(work, answer).await.unwrap();
    while let Some(ask) = next {
        next = app.peer_step(work, Some(ask.ask().await)).await.unwrap();
    }
}

/// Bob's shop, which sends apart, and alice's wallet, which admits it and whose
/// `identity.json` the shop has to read again.
async fn apart(w: &World) -> (Paykit, Paykit) {
    let wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(w, store()).await;
    shop.send_apart(true);
    w.clock.advance_ms(DOC_CACHE_MS);
    (shop, wallet)
}

/// Queue a request from the shop to `to`. Returns its message ID.
pub(crate) async fn queue(w: &World, shop: &mut Paykit, to: [u8; 32], value: &str) -> String {
    let sent = shop.send_request(to, draft(value, w.clock.now_ms())).await;
    let sent = sent.unwrap();
    let untried = matches!(sent.delivery, MessageDelivery::Queued { tries: 0, .. });
    assert!(untried, "{:?}", sent.delivery);
    assert!(shop.messages_to_send().contains(&sent.msg_id));
    sent.msg_id
}

/// The requests that reached `wallet` since it last read, in their order.
pub(crate) async fn received(wallet: &mut Paykit) -> Vec<String> {
    let read = wallet.receive(None).await.unwrap().report;
    let requests = read.events.into_iter().filter_map(|event| match event {
        AppEvent::MessageReceived { kind, msg_id, .. } => {
            (kind == paykit_lib::Kind::PaymentRequest.as_str()).then_some(msg_id)
        }
        _ => None,
    });
    requests.collect()
}

/// How often `part` was asked for since the log had `from` entries.
pub(crate) fn asked(w: &World, from: usize, part: &str) -> usize {
    let log = w.router.log();
    log[from..]
        .iter()
        .filter(|made| made.contains(part))
        .count()
}

/// A contact that published no `identity.json`.
pub(crate) fn nobody(w: &World, name: &str) -> [u8; 32] {
    let signer = w.signer(name, &format!("https://{name}.example"));
    signer.identity().public()
}

#[tokio::test]
async fn test_sends_contact_that_cannot_be_reached_holds_up_no_other() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let (away, to) = (nobody(&w, "away"), wallet.identity());
    let unsent = queue(&w, &mut shop, away, "1").await;
    let (first, ask) = asking(&mut shop).await;
    assert!(first.contact() == away && !first.unreached());
    // Another call answers while the contact is asked, and its message goes.
    let sent = queue(&w, &mut shop, to, "2").await;
    let next = due(&shop);
    assert_eq!(next.contact(), to);
    finish(&mut shop, &next, None).await;
    assert_eq!(received(&mut wallet).await, [sent]);
    // The other stays queued, its contact known as one that couldn't be reached.
    assert!(shop.messages_to_send().contains(&unsent));
    finish(&mut shop, &first, Some(ask.ask().await)).await;
    assert!(shop.work_due().is_empty() && shop.messages_to_send().is_empty());
    let left = shop.app().delivery(&unsent).await.unwrap();
    assert!(matches!(left, Some(Delivery::Queued { tries: 1, .. })));
    shop.flush().await.unwrap();
    let next = due(&shop);
    assert!(next.contact() == away && next.unreached());
}

/// As many contacts are being asked as there are places. What the wallet sends by itself waits for
/// one, and what the user sends doesn't.
#[tokio::test]
async fn test_sends_what_the_user_sends_waits_for_no_place() {
    let w = World::new();
    let (mut shop, _wallet) = apart(&w).await;
    let by_itself = ResendSelection::default()
        .with_msg_ids(vec![pubky_dispatch_core::message::new_msg_id().unwrap()]);
    let mut asks = Vec::new();
    for n in 0..PEERS_ASKED_AT_ONCE {
        let to = nobody(&w, &format!("away-{n}"));
        shop.request_resend(to, by_itself.clone()).await.unwrap();
        asks.push(asking_of(&mut shop, to).await);
    }
    let (waits, goes) = (nobody(&w, "waits"), nobody(&w, "goes"));
    shop.request_resend(waits, by_itself).await.unwrap();
    queue(&w, &mut shop, goes, "1").await;
    let due = |shop: &Paykit| -> Vec<[u8; 32]> {
        let all = shop.work_due().into_iter().map(|work| work.contact());
        all.filter(|to| [waits, goes].contains(to)).collect()
    };
    assert_eq!(due(&shop), [goes]);
    // Two of the others end, as the one that went at once counts as well.
    for (work, ask) in asks.drain(..2) {
        finish(&mut shop, &work, Some(ask.ask().await)).await;
    }
    assert_eq!(
        BTreeSet::from_iter(due(&shop)),
        BTreeSet::from([waits, goes])
    );
}

/// A contact's Dispatch asks for a wait of a minute. Until it is over no flush and no receive has
/// their message sent, and one the user sends goes all the same. The first receive after it leaves
/// the waiting one to send, without a flush (Dispatch spec 11).
#[tokio::test]
async fn test_sends_that_waited_for_a_rate_limit_go_on_after_a_receive() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let to = wallet.identity();
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::RateLimited,
        current: serde_json::Value::Null,
    });
    let waits = queue(&w, &mut shop, to, "1").await;
    let work = due(&shop);
    finish(&mut shop, &work, None).await;
    let left = shop.app().delivery(&waits).await.unwrap();
    assert!(matches!(left, Some(Delivery::Queued { tries: 1, .. })));
    shop.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop.work_due().is_empty());

    let goes = queue(&w, &mut shop, to, "2").await;
    let work = due(&shop);
    finish(&mut shop, &work, None).await;
    assert_eq!(received(&mut wallet).await, [goes]);
    assert!(shop.work_due().is_empty());

    w.clock.advance_ms(MINUTE_MS);
    shop.receive(None).await.unwrap();
    let work = due(&shop);
    finish(&mut shop, &work, None).await;
    assert_eq!(received(&mut wallet).await, [waits]);
}

/// Bob's Dispatch refuses a message of alice's wallet, asking for a wait of a minute.
async fn rate_limited(w: &World, wallet: &mut Paykit) {
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::RateLimited,
        current: serde_json::Value::Null,
    });
    let selection = ResendSelection::default()
        .with_msg_ids(vec![pubky_dispatch_core::message::new_msg_id().unwrap()]);
    wallet.request_resend(w.bob_id(), selection).await.unwrap();
    let work = due(wallet);
    finish(wallet, &work, None).await;
    assert!(wallet.work_due().is_empty());
}

/// What the last call left to send isn't tried: its turn ends without a request to bob's inbox.
async fn waits_untried(w: &World, wallet: &mut Paykit) {
    assert!(!wallet.messages_to_send().is_empty());
    let from = w.router.log().len();
    let work = due(wallet);
    finish(wallet, &work, None).await;
    assert_eq!(asked(w, from, "/inbox"), 0);
    assert!(wallet.work_due().is_empty());
}

/// Alice's Dispatch refuses the next batch of her wallet for a full limit.
fn limit_is_full(w: &World) {
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: ErrorCode::QuotaExceeded,
        current: serde_json::json!({ "limit": "storage" }),
    });
}

/// Alice's wallet, which sends apart and holds a request of bob's shop for one payment.
async fn asked_to_pay(w: &World) -> (Paykit, Paykit, RequestRef) {
    asked_for(w, draft("1", w.clock.now_ms())).await
}

/// The same for the request `asked`.
async fn asked_for(w: &World, asked: RequestDraft) -> (Paykit, Paykit, RequestRef) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), asked).await;
    wallet.receive(None).await.unwrap();
    wallet.send_apart(true);
    (wallet, shop, request)
}

/// The method reported the user's payment failed, and a resume finds it made after all. The proof
/// is the wallet's to send: it waits for the payee's rate limit, and goes after it (Dispatch spec
/// 11).
#[tokio::test]
async fn test_sends_proof_a_resume_sends_waits_for_a_rate_limit() {
    let w = World::new();
    let (mut wallet, mut shop, request) = asked_to_pay(&w).await;
    w.rail.next(Behaviour::Fail);
    let options = over_hold(&wallet, &request).await;
    let failed = wallet.pay_request(&request, options).await.outcome;
    let Ok(PayOutcome::Failed { attempt_id, .. }) = failed else {
        panic!("{failed:?}");
    };
    rate_limited(&w, &mut wallet).await;

    w.rail.complete_after_failure(&attempt_id);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(matches!(resumed[..], [PayOutcome::Paid { .. }]));
    waits_untried(&w, &mut wallet).await;

    w.clock.advance_ms(MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let work = due(&wallet);
    finish(&mut wallet, &work, None).await;
    shop.receive(None).await.unwrap();
    let sold = shop.payee_activity().await.unwrap();
    assert_eq!(sold[0].status, PayeeStatus::ProofReceived);
}

/// The user's rejection, which a full limit of the own Dispatch refused, is the wallet's to send
/// once a receive records it: it waits for the payee's rate limit, and goes after it (Dispatch
/// spec 11).
#[tokio::test]
async fn test_sends_answer_a_receive_records_waits_for_a_rate_limit() {
    let w = World::new();
    let (mut wallet, mut shop, request) = asked_to_pay(&w).await;
    rate_limited(&w, &mut wallet).await;

    limit_is_full(&w);
    let refused = wallet.reject_request(&request, None).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::QuotaExceeded));
    wallet.receive(None).await.unwrap();
    let view = wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Rejected);
    waits_untried(&w, &mut wallet).await;

    w.clock.advance_ms(MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let work = due(&wallet);
    finish(&mut wallet, &work, None).await;
    shop.receive(None).await.unwrap();
    let sold = shop.payee_activity().await.unwrap();
    assert_eq!(sold[0].status, PayeeStatus::Rejected);
}

/// The user's cancellation of a subscription, which a full limit of the own Dispatch refused. Once
/// there is room a receive records it, and it is the wallet's to send: it waits for the payee's rate
/// limit, and goes after it. One that another call of the user's records goes at once (Dispatch
/// spec 11).
#[tokio::test]
async fn test_sends_cancellation_recorded_again_goes_by_who_records_it() {
    for by_the_user in [false, true] {
        let w = World::new();
        let (mut wallet, mut shop, request) = asked_for(&w, monthly()).await;
        wallet.accept_subscription(&request).await.unwrap();
        let work = due(&wallet);
        finish(&mut wallet, &work, None).await;
        rate_limited(&w, &mut wallet).await;

        if by_the_user {
            // Kept without an answer, and refused as the next call sends it again.
            w.alice.dispatch().fail_next(Fault::Unanswered {
                path: "/ops".into(),
                after: 0,
            });
            let kept = wallet.cancel_request(&request, None).await.unwrap_err();
            assert!(kept.kept_batch().is_some(), "{kept:?}");
            limit_is_full(&w);
            let ended = wallet.cancel_request(&request, None).await.unwrap_err();
            assert_eq!(ended.refusal(), Some(&Refusal::Cancelled), "{ended:?}");
            let from = w.router.log().len();
            let work = due(&wallet);
            finish(&mut wallet, &work, None).await;
            assert_eq!(asked(&w, from, "/inbox"), 1);
        } else {
            limit_is_full(&w);
            let refused = wallet.cancel_request(&request, None).await.unwrap_err();
            assert_eq!(refused.code(), Some(ErrorCode::QuotaExceeded));
            assert!(wallet.messages_to_send().is_empty());
            wallet.receive(None).await.unwrap();
            waits_untried(&w, &mut wallet).await;

            w.clock.advance_ms(MINUTE_MS);
            wallet.receive(None).await.unwrap();
            let work = due(&wallet);
            finish(&mut wallet, &work, None).await;
        }
        shop.receive(None).await.unwrap();
        let sold = shop.payee_activity().await.unwrap();
        assert_eq!(sold[0].status, PayeeStatus::Cancelled, "{by_the_user}");
    }
}

#[tokio::test]
async fn test_sends_two_messages_to_a_contact_go_in_order_past_a_flush() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let to = wallet.identity();
    let first = queue(&w, &mut shop, to, "1").await;
    let (work, ask) = asking(&mut shop).await;
    let second = queue(&w, &mut shop, to, "2").await;
    let (from, reads) = (w.router.log().len(), w.homeserver.identity_reads(&to));
    shop.flush().await.unwrap();
    assert!(shop.work_due().is_empty(), "one at a time");
    assert_eq!(asked(&w, from, "/inbox"), 0);
    assert_eq!(w.homeserver.identity_reads(&to), reads);
    finish(&mut shop, &work, Some(ask.ask().await)).await;
    shop.flush().await.unwrap();
    assert!(shop.work_due().is_empty());
    assert_eq!(asked(&w, from, "/inbox"), 2);
    assert_eq!(w.homeserver.identity_reads(&to), reads + 1);
    assert_eq!(received(&mut wallet).await, [first, second]);
}

/// Two requests in a row to one contact arrive in their order also when the copy of the deny list
/// is old by the first step, which then reads the list before it goes on (Paykit spec 8.1).
#[tokio::test]
async fn test_sends_two_requests_go_in_order_past_an_old_deny_copy() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let to = wallet.identity();
    let first = queue(&w, &mut shop, to, "1").await;
    let second = queue(&w, &mut shop, to, "2").await;
    w.clock.advance_ms(LISTS_REFRESH_MS);
    let from = w.router.log().len();
    shop.send_now().await.unwrap();
    assert_eq!(asked(&w, from, "/allow"), 1);
    assert_eq!(received(&mut wallet).await, [first, second]);
}

/// While the own Dispatch owes the answer to a write of the block floor, a fresh deny list can't be
/// kept, so a request waits (Paykit spec 8.1). The step ends all the same, and both requests go in
/// their order once the write is settled.
#[tokio::test]
async fn test_sends_request_still_held_after_a_read_isnt_tried_over_and_over() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let scopes = AppScopes::new().request().pay().manage_contacts().build();
    let config = PaykitConfig::default();
    let mut shop = w
        .join_with(&w.bob, "shop", scopes.unwrap(), config, store())
        .await;
    shop.send_apart(true);
    let to = wallet.identity();
    let carol = w.carol_id();
    shop.block(&carol).await.unwrap();
    let first = queue(&w, &mut shop, to, "1").await;
    w.clock.advance_ms(1);
    let second = queue(&w, &mut shop, to, "2").await;
    w.bob.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    shop.unblock(&carol).await.unwrap_err();
    w.clock.advance_ms(LISTS_REFRESH_MS);

    let from = w.router.log().len();
    let work = due(&shop);
    ends(&mut shop, &work).await;
    assert_eq!(asked(&w, from, "/inbox"), 0);
    assert_eq!(asked(&w, from, "/allow"), 1);

    shop.receive(None).await.unwrap();
    shop.flush().await.unwrap();
    shop.send_now().await.unwrap();
    assert_eq!(received(&mut wallet).await, [first, second]);
}

/// Before the list step of a provider loss no deny list read is one to go by, so a request of a
/// restored shop waits (Paykit spec 8.1). The cancellation of another request, which needs none,
/// takes its turn.
#[tokio::test]
async fn test_sends_request_held_before_the_list_step_keeps_no_other_from_its_turn() {
    let w = World::new();
    let scopes = AppScopes::new().request().pay().manage_contacts().build();
    let mut shop = w.join(&w.alice, "shop", scopes.unwrap()).await;
    let pays = AppScopes::new().pay().contacts().build().unwrap();
    let mut wallet = w.join(&w.bob, "wallet", pays).await;
    wallet.app_mut().allow_connect(&w.alice_id()).await.unwrap();
    crate::common::finish_listing(&mut shop).await;
    let to = w.bob_id();
    request_from(&mut shop, to, draft("1", w.clock.now_ms())).await;
    assert_eq!(received(&mut wallet).await.len(), 1);
    let sold = shop.payee_activity().await.unwrap()[0].record;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut shop = crate::provider_loss::restored(&w, &backup).await;
    crate::common::finish_listing(&mut shop).await;
    shop.send_apart(true);
    let held = queue(&w, &mut shop, to, "2").await;
    w.clock.advance_ms(1);
    let cancels = shop.cancel_sent_request(&sold, None).await.unwrap();

    let next = crate::provider_loss::declare_loss(&w);
    for _ in 0..64 {
        next.fail_next(Fault::Unreachable {
            path: "/recovery/upload".into(),
            after: 0,
        });
    }
    shop.app_mut().refresh_identity().await.unwrap();
    for _ in 0..2 {
        let _ = shop.receive(None).await;
    }
    let step = shop.app().recovery_info().await.unwrap().unwrap().step;
    assert_eq!(step, RecoveryStep::Upload);

    let from = w.router.log().len();
    let work = due(&shop);
    ends(&mut shop, &work).await;
    assert_eq!(asked(&w, from, "/allow"), 1);
    // The request waits for the lists. The cancellation had its turn, and waits for the upload.
    let mut tried = Vec::new();
    for message in [&held, &cancels] {
        match shop.message_delivery(message).await.unwrap() {
            Some(MessageDelivery::Queued { tries, .. }) => tried.push(tries),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(tried, [0, 1]);
}

/// Take the steps of `work`, which come to an end.
async fn ends(app: &mut Paykit, work: &PeerWork) {
    let mut next = app.peer_step(work, None).await.unwrap();
    for _ in 0..20 {
        let Some(ask) = next.take() else { return };
        next = app.peer_step(work, Some(ask.ask().await)).await.unwrap();
    }
    assert!(next.is_none(), "tried over and over");
}

/// An app opened again knows no service time yet, so its first flush holds the queued messages
/// until it read one. They go in the order they were queued all the same.
#[tokio::test]
async fn test_sends_messages_that_waited_for_the_time_go_in_order() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let store = store();
    let mut shop = contacts_shop(&w, Arc::clone(&store)).await;
    shop.send_apart(true);
    let mut sent = Vec::new();
    for value in ["1", "2", "3", "4", "5"] {
        sent.push(queue(&w, &mut shop, wallet.identity(), value).await);
        w.clock.advance_ms(1);
    }
    let id = shop.app_id();
    drop(shop);
    let clock = Arc::clone(&w.clock);
    let mut shop = w.load_on_clock(&w.bob, store, id, clock).await;
    shop.flush().await.unwrap();
    assert_eq!(received(&mut wallet).await, sent);
}

/// The user withdraws a list while it is being sent. Where the contact's Dispatch took it and
/// the answer is lost, the contact may hold it, so an empty version follows and ends the offer.
/// One request earlier the list hasn't left: it is taken back, and the contact gets nothing
/// (Paykit spec 8.4, "Withdrawing a list").
#[tokio::test]
async fn test_sends_list_withdrawn_on_its_way_is_followed_by_an_empty_one_once_it_left() {
    let mut before_it_leaves = 0;
    for left in [true, false] {
        let w = World::new();
        let (mut shop, mut wallet) = apart(&w).await;
        let to = wallet.identity();
        shop.publish_list_to(to, offered("lno1first"))
            .await
            .unwrap();
        w.alice.dispatch().fail_next(Fault::LoseAnswer {
            path: "/inbox".into(),
        });
        let from = w.router.log().len();
        let (work, mut ask) = asking(&mut shop).await;
        let mut answered = 0;
        let answer = loop {
            let answer = ask.ask().await;
            answered += 1;
            if asked(&w, from, "/inbox") == 1 || !left && answered == before_it_leaves {
                break answer;
            }
            ask = shop.peer_step(&work, Some(answer)).await.unwrap().unwrap();
        };
        assert_eq!(asked(&w, from, "/inbox"), usize::from(left));
        if left {
            before_it_leaves = answered - 1;
        }
        shop.withdraw_list_from(to).await.unwrap();
        assert_eq!(queued(&shop).await, usize::from(left));
        finish(&mut shop, &work, Some(answer)).await;
        shop.flush().await.unwrap();
        shop.send_now().await.unwrap();
        shop.receive(None).await.unwrap();
        shop.flush().await.unwrap();
        shop.send_now().await.unwrap();

        let read = wallet.receive(None).await.unwrap().report;
        let lists = read.events.iter().filter(|event| {
            matches!(event, AppEvent::MessageReceived { kind, .. }
                if kind == paykit_lib::Kind::PrivatePaymentList.as_str())
        });
        assert_eq!(lists.count(), if left { 2 } else { 0 });
        let withdrawal = [(version(2), Vec::new())];
        let expected = if left { &withdrawal[..] } else { &[] };
        assert_eq!(lists_signed_to(&shop, &to).await, expected);
        assert_eq!(asked(&w, from, "/inbox"), if left { 2 } else { 0 });
        assert!(!pays(&w, &mut wallet).await, "left {left}");
    }
}

/// Contacts whose lookup fails at once, as while the device is offline, take two steps and one
/// lookup each, however often the host asks what there is to do. Nothing begins again
/// before the next flush.
#[tokio::test]
async fn test_sends_lookups_that_fail_at_once_end() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    shop.send_apart(true);
    let contacts: Vec<_> = (0..47).map(|n| nobody(&w, &format!("away{n}"))).collect();
    for to in &contacts {
        queue(&w, &mut shop, *to, "1").await;
    }
    for pass in 1..=2 {
        let (mut open, mut steps) = (VecDeque::new(), 0);
        loop {
            for work in shop.work_due() {
                steps += 1;
                let ask = shop.peer_step(&work, None).await.unwrap();
                open.extend(ask.map(|ask| (work, ask)));
            }
            let Some((work, ask)) = open.pop_front() else {
                break;
            };
            steps += 1;
            assert!(steps <= 2 * contacts.len(), "the sends don't end");
            let next = shop.peer_step(&work, Some(ask.ask().await)).await;
            open.extend(next.unwrap().map(|ask| (work, ask)));
        }
        assert_eq!(steps, 2 * contacts.len());
        for queued in shop.app().queued_messages("paykit").await.unwrap() {
            assert_eq!(w.homeserver.identity_reads(&queued.to), pass);
            // The second try finds the contact still out of reach, so it isn't counted.
            let tried = shop.app().outbox_delivery(&queued.msg_id).await.unwrap();
            assert_eq!(tried.map(|tried| tried.tries), Some(1));
        }
        shop.flush().await.unwrap();
    }
}

/// A step that the wallet itself can't make, here for a failing store, puts its messages off to
/// the next flush: a host that asks right away what there is to do makes it only once.
#[tokio::test]
async fn test_sends_step_that_fails_waits_for_the_next_flush() {
    let w = World::new();
    let store = Arc::new(FaultStore::new(store(), StoreFault::None));
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w, store.clone()).await;
    shop.send_apart(true);
    let sent = queue(&w, &mut shop, wallet.identity(), "1").await;
    let work = due(&shop);
    // The step has a later service time to keep than the call.
    w.clock.advance_ms(1_000);
    let another = nobody(&w, "another");
    shop.app_mut().allow_connect(&another).await.unwrap();
    store.fail_put_once(b"p/paykit/sv");
    assert!(shop.peer_step(&work, None).await.is_err());
    assert!(shop.work_due().is_empty());
    shop.flush().await.unwrap();
    shop.send_now().await.unwrap();
    assert_eq!(received(&mut wallet).await, [sent]);
}

/// A task that is cancelled or panics while the contact's Homeserver is asked: what it was to
/// send is due again, and a flush takes it up as it takes up any other.
#[tokio::test]
async fn test_sends_dropped_request_frees_its_contact() {
    for flushes in [false, true] {
        let w = World::new();
        let (mut shop, mut wallet) = apart(&w).await;
        let to = wallet.identity();
        let first = queue(&w, &mut shop, to, "1").await;
        let (work, ask) = asking(&mut shop).await;
        assert!(shop.work_due().is_empty());
        drop(ask);
        assert_eq!(shop.work_due(), [work]);
        let second = queue(&w, &mut shop, to, "2").await;
        if flushes {
            shop.flush().await.unwrap();
        }
        let from = w.router.log().len();
        shop.send_now().await.unwrap();
        assert_eq!(asked(&w, from, "/inbox"), 2);
        assert_eq!(received(&mut wallet).await, [first, second]);
    }
}

/// The app is closed and loaded again while the contact's Homeserver is asked: what comes back
/// belongs to the value that is gone.
#[tokio::test]
async fn test_sends_answer_to_another_loaded_value_does_nothing() {
    for own in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let kept = store();
        let mut shop = contacts_shop(&w, Arc::clone(&kept)).await;
        shop.send_apart(true);
        w.clock.advance_ms(DOC_CACHE_MS);
        let to = wallet.identity();
        let sent = queue(&w, &mut shop, to, "1").await;
        let (work, ask) = asking(&mut shop).await;
        let app_id = shop.app_id();
        drop(shop);
        let clock = Arc::clone(&w.clock);
        let mut shop = w.load_on_clock(&w.bob, kept, app_id, clock).await;
        shop.send_apart(true);
        let mut open = None;
        if own {
            shop.flush().await.unwrap();
            open = Some(asking(&mut shop).await.1);
        }
        let stale = ask.ask().await;
        let (from, reads) = (w.router.log().len(), w.homeserver.identity_reads(&to));
        assert!(shop.peer_step(&work, Some(stale)).await.unwrap().is_none());
        assert_eq!(w.router.log().len(), from);
        assert!(shop.work_due().is_empty(), "no place was freed");
        // Its answer wasn't taken either: the contact is still to be looked up.
        let ask = match open {
            Some(ask) => ask,
            None => {
                shop.flush().await.unwrap();
                asking(&mut shop).await.1
            }
        };
        finish(&mut shop, &work, Some(ask.ask().await)).await;
        assert_eq!(asked(&w, from, "/inbox"), 1);
        assert_eq!(w.homeserver.identity_reads(&to), reads + 1);
        assert_eq!(received(&mut wallet).await, [sent]);
    }
}

/// After a load the app looks at its own entry before it asks anybody anything. While its
/// Dispatch doesn't answer that look, the message stays queued, untried, and the next flush
/// begins with the own entry again.
#[tokio::test]
async fn test_sends_unread_own_entry_leaves_the_message_queued() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let kept = store();
    let mut shop = contacts_shop(&w, Arc::clone(&kept)).await;
    shop.send_apart(true);
    let to = wallet.identity();
    let sent = queue(&w, &mut shop, to, "1").await;
    let app_id = shop.app_id();
    drop(shop);
    w.clock.advance_ms(DOC_CACHE_MS);
    let clock = Arc::clone(&w.clock);
    let mut shop = w.load_on_clock(&w.bob, kept, app_id, clock).await;
    shop.send_apart(true);
    let reads = w.homeserver.identity_reads(&to);
    for _ in 0..2 {
        shop.flush().await.unwrap();
        w.bob.dispatch().fail_next(Fault::Unanswered {
            path: "/directory".into(),
            after: 0,
        });
        let from = w.router.log().len();
        let work = due(&shop);
        finish(&mut shop, &work, None).await;
        assert_eq!(asked(&w, from, "/directory"), 1);
        assert_eq!(asked(&w, from, ALICE_ORIGIN), 0);
        assert_eq!(w.homeserver.identity_reads(&to), reads);
        let left = shop.app().delivery(&sent).await.unwrap();
        assert!(matches!(left, Some(Delivery::Queued { tries: 0, .. })));
        assert!(shop.work_due().is_empty());
    }
    shop.flush().await.unwrap();
    shop.send_now().await.unwrap();
    assert_eq!(received(&mut wallet).await, [sent]);
}

/// A flush also sends the cursor move the reads deferred, for the app may stop reading then
/// (Dispatch spec 8.2): at once with nothing to send, otherwise after the last message. With
/// none deferred it makes no request.
#[tokio::test]
async fn test_sends_flush_moves_the_cursor_once_nothing_is_left_to_send() {
    let w = World::new();
    let (mut shop, _wallet) = apart(&w).await;
    let moves = |from: usize| asked(&w, from, &format!("POST {BOB_ORIGIN}"));
    for with_message in [false, true] {
        let contact = nobody(&w, if with_message { "one" } else { "two" });
        let sent = if with_message {
            Some(queue(&w, &mut shop, contact, "1").await)
        } else {
            None
        };
        shop.app_mut().flush_cursor().await.unwrap();
        shop.app_mut().allow_connect(&contact).await.unwrap();
        let from = w.router.log().len();
        shop.receive(None).await.unwrap();
        assert_eq!(moves(from), 0, "a read defers the move");
        shop.flush().await.unwrap();
        assert_eq!(moves(from), usize::from(!with_message));
        if sent.is_some() {
            let (work, ask) = asking(&mut shop).await;
            assert_eq!(moves(from), 0);
            finish(&mut shop, &work, Some(ask.ask().await)).await;
            assert_eq!(moves(from), 1);
        }
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
            shop.flush().await.unwrap();
            shop.send_now().await.unwrap();
        }
        assert_eq!(moves(from), 1);
    }
}

/// The steps of a send repeat no request to the own Dispatch: whatever has aged meanwhile is
/// read once, before the message goes.
#[tokio::test]
async fn test_sends_steps_ask_the_own_dispatch_for_nothing_twice() {
    for aged in [0, HOUR_MS] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = contacts_shop(&w, store()).await;
        shop.send_apart(true);
        let sent = queue(&w, &mut shop, wallet.identity(), "1").await;
        shop.app_mut().flush_cursor().await.unwrap();
        w.clock.advance_ms(DOC_CACHE_MS + aged);
        let from = w.router.log().len();
        shop.send_now().await.unwrap();
        assert_eq!(received(&mut wallet).await, [sent]);
        let log = w.router.log();
        let mut own = log[from..].iter().filter(|made| made.contains(BOB_ORIGIN));
        let mut made = std::collections::BTreeSet::new();
        assert!(own.all(|request| made.insert(request.clone())), "{log:?}");
    }
}

/// A contact's Dispatch whose answer to each message takes as long as a copy of an
/// `identity.json` counts.
struct SlowInbox {
    inner: Arc<dyn Transport>,
    clock: Arc<TestClock>,
}

impl Transport for SlowInbox {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        let slow = request.method == "POST" && request.path_and_query.contains("/inbox");
        Box::pin(async move {
            let answer = self.inner.send(request).await;
            if slow {
                self.clock.advance_ms(DOC_CACHE_MS);
            }
            answer
        })
    }
}

/// The copy held of the contact ends while its first message goes: the second one asks for it
/// again, without the wallet.
#[tokio::test]
async fn test_sends_copy_that_ends_during_a_try_is_asked_for_again() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let to = wallet.identity();
    let first = queue(&w, &mut shop, to, "1").await;
    let second = queue(&w, &mut shop, to, "2").await;
    let slow = SlowInbox {
        inner: w.alice.dispatch().transport(),
        clock: Arc::clone(&w.clock),
    };
    w.router.add(ALICE_ORIGIN, Arc::new(slow));
    let (from, reads) = (w.router.log().len(), w.homeserver.identity_reads(&to));
    let (work, ask) = asking(&mut shop).await;
    let mut next = Some(ask);
    while asked(&w, from, "/inbox") == 0 {
        let answer = next.unwrap().ask().await;
        next = shop.peer_step(&work, Some(answer)).await.unwrap();
    }
    assert_eq!(w.homeserver.identity_reads(&to), reads + 1);
    let sent = shop.app().delivery(&first).await.unwrap();
    assert!(matches!(sent, Some(Delivery::Accepted { .. })), "{sent:?}");
    finish(&mut shop, &work, Some(next.unwrap().ask().await)).await;
    assert_eq!(w.homeserver.identity_reads(&to), reads + 2);
    assert_eq!(received(&mut wallet).await, [first, second]);
}

/// Nobody asks for a contact whose messages are held.
#[tokio::test]
async fn test_sends_blocked_contact_is_not_looked_up() {
    let w = World::new();
    let (mut shop, wallet) = apart(&w).await;
    let to = wallet.identity();
    queue(&w, &mut shop, to, "1").await;
    shop.block(&to).await.unwrap();
    let work = due(&shop);
    assert!(shop.peer_step(&work, None).await.unwrap().is_none());
    assert!(shop.work_due().is_empty());
}

/// A change of the deny list told between the steps: the second one reads the list before it
/// sends (Paykit spec 8.1, "Messages already queued").
#[tokio::test]
async fn test_sends_deny_change_between_the_steps_is_read_before_the_send() {
    for blocks_the_contact in [false, true] {
        let w = World::new();
        let (mut shop, wallet) = apart(&w).await;
        let scopes = AppScopes::new().manage_contacts().build().unwrap();
        let mut other = w
            .join_with(&w.bob, "other", scopes, PaykitConfig::default(), store())
            .await;
        let to = wallet.identity();
        queue(&w, &mut shop, to, "1").await;
        let (work, ask) = asking(&mut shop).await;
        let blocked = if blocks_the_contact {
            to
        } else {
            nobody(&w, "one")
        };
        other.block(&blocked).await.unwrap();
        shop.app_mut().receive(None).await.unwrap();
        let from = w.router.log().len();
        finish(&mut shop, &work, Some(ask.ask().await)).await;
        assert_eq!(asked(&w, from, "/allow"), 1);
        assert_eq!(asked(&w, from, "/inbox"), usize::from(!blocks_the_contact));
    }
}

#[tokio::test]
async fn test_sends_contact_blocked_between_the_steps_gets_nothing() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let to = wallet.identity();
    queue(&w, &mut shop, to, "1").await;
    let (work, ask) = asking(&mut shop).await;
    shop.block(&to).await.unwrap();
    let from = w.router.log().len();
    finish(&mut shop, &work, Some(ask.ask().await)).await;
    assert_eq!(asked(&w, from, "/inbox"), 0);
    assert!(received(&mut wallet).await.is_empty());
}

/// The service time of the first step goes on to the second and ages meanwhile. The message ends
/// by Paykit's window, which is over a clock tolerance of 5 minutes before the 30 days that the
/// client gives it (Paykit spec 8.1, "Messages already queued").
#[tokio::test]
async fn test_sends_window_that_ends_between_the_steps_ends_the_message() {
    for ends in [false, true] {
        let w = World::new();
        let (mut shop, wallet) = apart(&w).await;
        let to = wallet.identity();
        let mut lasting = draft("1", w.clock.now_ms());
        lasting.proposal_expires_at_ms = None;
        let sent = shop.send_request(to, lasting).await.unwrap().msg_id;
        w.clock.advance_ms(30 * 24 * HOUR_MS - 6 * MINUTE_MS);
        let (work, ask) = asking(&mut shop).await;
        let from = w.router.log().len();
        w.clock.advance_ms(if ends { 2 } else { 0 } * MINUTE_MS);
        finish(&mut shop, &work, Some(ask.ask().await)).await;
        assert_eq!(asked(&w, from, "/allow"), 0, "the lists are fresh");
        assert_eq!(asked(&w, from, "/inbox"), usize::from(!ends));
        let delivery = shop.message_delivery(&sent).await.unwrap();
        let accepted = matches!(delivery, Some(MessageDelivery::Accepted { .. }));
        assert_eq!(accepted, !ends);
    }
}

/// A higher service time that a call of the client verified between the steps counts, although
/// the device clock stood still: Paykit's window for the message has ended by it, and the
/// client's own hasn't (Paykit spec 8.1).
#[tokio::test]
async fn test_sends_service_time_verified_between_the_steps_ends_the_message() {
    for ends in [false, true] {
        let w = World::new();
        let wallet = w.wallet("wallet").await;
        let kept = store();
        let app_id = contacts_shop(&w, kept.clone()).await.app_id();
        let device = w.device_clock(w.clock.now_ms());
        let mut shop = w.load_on_clock(&w.bob, kept, app_id, device.clone()).await;
        shop.send_apart(true);
        let mut lasting = draft("1", w.clock.now_ms());
        lasting.proposal_expires_at_ms = None;
        let sent = shop.send_request(wallet.identity(), lasting).await.unwrap();
        for clock in [&w.clock, &device] {
            clock.advance_ms(30 * 24 * HOUR_MS - 6 * MINUTE_MS);
        }
        let (work, ask) = asking(&mut shop).await;
        let from = w.router.log().len();
        w.clock.advance_ms(if ends { 2 } else { 0 } * MINUTE_MS);
        // A read that tells of no change of the lists, so nothing else has the time read anew.
        shop.app_mut().connect_requests().await.unwrap();
        finish(&mut shop, &work, Some(ask.ask().await)).await;
        assert_eq!(asked(&w, from, "/allow"), 0, "the lists are fresh");
        assert_eq!(asked(&w, from, "/inbox"), usize::from(!ends));
        let delivery = shop.message_delivery(&sent.msg_id).await.unwrap();
        let accepted = matches!(delivery, Some(MessageDelivery::Accepted { .. }));
        assert_eq!(accepted, !ends, "{delivery:?}");
    }
}

/// The wallet follows the loss of its provider with a message still to send: nothing goes to
/// the contact before the first read of the new service's feed (Dispatch spec 12.6), and the
/// next flush sends it.
#[tokio::test]
async fn test_sends_wait_for_the_first_read_after_a_provider_loss() {
    let w = World::new();
    let scopes = AppScopes::new().pay().request().build().unwrap();
    let mut wallet = w.join(&w.alice, "wallet", scopes).await;
    let mut other = w
        .join(&w.bob, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    other.app_mut().allow_connect(&w.alice_id()).await.unwrap();
    crate::common::finish_listing(&mut wallet).await;
    wallet.send_apart(true);
    let id = queue(&w, &mut wallet, w.bob_id(), "1").await;
    let _next = crate::provider_loss::declare_loss(&w);
    wallet.app_mut().refresh_identity().await.unwrap();
    wallet.app_mut().follow_provider().await.unwrap();
    assert!(wallet.messages_to_send().contains(&id));

    let (from, reads) = (
        w.router.log().len(),
        w.homeserver.identity_reads(&w.bob_id()),
    );
    let ended = wallet.send_now().await;
    assert_eq!(asked(&w, from, BOB_ORIGIN), 0);
    assert_eq!(w.homeserver.identity_reads(&w.bob_id()), reads);
    assert!(matches!(
        ended,
        Err(PaykitError::Client(AppError::Refused(
            ClientRefusal::NotNow(_)
        )))
    ));
    crate::common::finish_listing(&mut wallet).await;
    wallet.flush().await.unwrap();
    wallet.send_now().await.unwrap();
    assert_eq!(received(&mut other).await, [id]);
}

/// However many contacts a call leaves messages for, their steps read the lists once, as the
/// call would have, and after a read that failed not before the next flush.
#[tokio::test]
async fn test_sends_steps_of_several_contacts_read_the_lists_once() {
    for fails in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = contacts_shop(&w, store()).await;
        shop.send_apart(true);
        let to = wallet.identity();
        for to in [to, nobody(&w, "one"), nobody(&w, "two")] {
            queue(&w, &mut shop, to, "1").await;
        }
        w.clock.advance_ms(HOUR_MS);
        if fails {
            w.bob.dispatch().fail_next(Fault::Unanswered {
                path: "/allow".into(),
                after: 0,
            });
        }
        let from = w.router.log().len();
        shop.send_now().await.unwrap();
        assert_eq!(asked(&w, from, "/allow"), 1);
        assert_eq!(received(&mut wallet).await.len(), usize::from(!fails));
        shop.flush().await.unwrap();
        shop.send_now().await.unwrap();
        assert_eq!(received(&mut wallet).await.len(), usize::from(fails));
    }
}

/// A deny change told after a read of the lists that failed has them read again, once however
/// many contacts wait, also where that read fails too.
#[tokio::test]
async fn test_sends_deny_change_after_a_failed_read_has_the_lists_read_again() {
    for fails_again in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = contacts_shop(&w, store()).await;
        shop.send_apart(true);
        let scopes = AppScopes::new().manage_contacts().build().unwrap();
        let mut other = w
            .join_with(&w.bob, "other", scopes, PaykitConfig::default(), store())
            .await;
        let to = wallet.identity();
        for to in [to, nobody(&w, "one"), nobody(&w, "two")] {
            queue(&w, &mut shop, to, "1").await;
        }
        w.clock.advance_ms(HOUR_MS);
        let unanswered = || {
            w.bob.dispatch().fail_next(Fault::Unanswered {
                path: "/allow".into(),
                after: 0,
            });
        };
        unanswered();
        let (mut open, from) = (shop.work_due(), w.router.log().len());
        let first = open.iter().position(|work| work.contact() != to).unwrap();
        finish(&mut shop, &open.remove(first), None).await;
        assert_eq!(asked(&w, from, "/allow"), 1);

        other.block(&nobody(&w, "blocked")).await.unwrap();
        shop.app_mut().receive(None).await.unwrap();
        if fails_again {
            unanswered();
        }
        let from = w.router.log().len();
        for work in open {
            finish(&mut shop, &work, None).await;
        }
        assert_eq!(asked(&w, from, "/allow"), 1);
        let got = usize::from(!fails_again);
        assert_eq!(received(&mut wallet).await.len(), got);
    }
}

/// The lists couldn't be read while one contact's message was judged. The next flush or receive
/// reads them, and that serves a send that was due all along: its message goes without another
/// flush. The first contact's goes with the next flush.
#[tokio::test]
async fn test_sends_lists_that_a_later_call_read_serve_a_send_begun_before() {
    for by_flush in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = contacts_shop(&w, store()).await;
        shop.send_apart(true);
        let (to, away) = (wallet.identity(), nobody(&w, "away"));
        let sent = queue(&w, &mut shop, to, "1").await;
        let waits = queue(&w, &mut shop, away, "1").await;
        w.clock.advance_ms(HOUR_MS);
        w.bob.dispatch().fail_next(Fault::Unanswered {
            path: "/allow".into(),
            after: 0,
        });
        let mut open = shop.work_due();
        let first = open.iter().position(|work| work.contact() == away).unwrap();
        finish(&mut shop, &open.remove(first), None).await;
        assert!(!shop.messages_to_send().contains(&waits));

        let from = w.router.log().len();
        if by_flush {
            shop.flush().await.unwrap();
        } else {
            shop.receive(None).await.unwrap();
        }
        assert!(asked(&w, from, "/allow") > 0);
        finish(&mut shop, &open.remove(0), None).await;
        assert_eq!(received(&mut wallet).await, [sent], "flush: {by_flush}");
        shop.flush().await.unwrap();
        assert!(shop.messages_to_send().contains(&waits));
    }
}

/// What a flush reads of the store doesn't grow with the messages queued, but for the one scan
/// of them. Each contact's steps read what its own message needs, and while the contact stays
/// out of reach they scan and write nothing.
#[tokio::test]
async fn test_sends_flush_reads_the_outbox_once() {
    let mut costs = Vec::new();
    for contacts in [1, 47] {
        let w = World::new();
        let store = Arc::new(FaultStore::new(store(), StoreFault::None));
        let mut shop = contacts_shop(&w, store.clone()).await;
        shop.send_apart(true);
        for n in 0..contacts {
            let away = nobody(&w, &format!("away {n}"));
            queue(&w, &mut shop, away, "1").await;
        }
        shop.send_now().await.unwrap();
        // The second flush after them is as every later one.
        shop.flush().await.unwrap();
        shop.send_now().await.unwrap();
        let counts = || (store.gets(), store.scans(), store.commits());
        let less = |(a, b, c): (u64, u64, u64), before: (u64, u64, u64)| {
            (a - before.0, b - before.1, c - before.2)
        };
        let before = counts();
        shop.flush().await.unwrap();
        let noted = counts();
        assert_eq!(shop.messages_to_send().len(), contacts);
        shop.send_now().await.unwrap();
        costs.push((less(noted, before), less(counts(), noted)));
    }
    // Each contact's two steps read 30 values by key, one in each of them to see that the reply
    // grant is still held (Dispatch spec 7). The rest is one read of the lists, for the service
    // time that a message is judged by: 34 reads, 4 scans and 4 commits. One scan of the flush
    // and one of the sends look for an unblock of this app's that settled.
    let sent = |contacts: u64| (34 + 30 * contacts, 4, 4);
    assert_eq!(costs, [((8, 9, 0), sent(1)), ((8, 9, 0), sent(47))]);
}

/// The lists can't be read after a saved unblock settled. That read is made and noted once: each
/// contact that waits for it scans and writes nothing more.
#[tokio::test]
async fn test_sends_lists_not_read_after_a_saved_unblock_cost_nothing_for_each_contact() {
    let mut costs = Vec::new();
    for contacts in [1, 47] {
        let w = World::new();
        let store = Arc::new(FaultStore::new(store(), StoreFault::None));
        let mut shop = contacts_shop(&w, store.clone()).await;
        shop.send_apart(true);
        for n in 0..contacts {
            let away = nobody(&w, &format!("away {n}"));
            queue(&w, &mut shop, away, "1").await;
        }
        shop.send_now().await.unwrap();
        let unblocked = nobody(&w, "unblocked");
        shop.block(&unblocked).await.unwrap();
        shop.receive(None).await.unwrap();
        let unanswered = |path: &str| {
            let path = path.into();
            let fault = Fault::Unanswered { path, after: 0 };
            w.bob.dispatch().fail_next(fault);
        };
        unanswered("/ops");
        shop.unblock(&unblocked).await.unwrap();
        shop.send_kept().await.unwrap();
        unanswered("/allow");
        let (from, before) = (w.router.log().len(), (store.scans(), store.commits()));
        shop.flush().await.unwrap();
        assert_eq!(shop.messages_to_send().len(), contacts);
        shop.send_now().await.unwrap();
        assert_eq!(asked(&w, from, "/allow"), 1);
        costs.push((store.scans() - before.0, store.commits() - before.1));
    }
    assert_eq!(costs[0], costs[1]);
}

/// Alice's wallet, which sends apart and just paid a request of the shop, whose
/// `identity.json` it has to read again.
async fn paid(w: &World) -> (Paykit, Paykit, RequestRef) {
    let (mut wallet, shop, request) = asked_to_pay(w).await;
    let from = w.router.log().len();
    let options = over_hold(&wallet, &request).await;
    let paid = wallet.pay_request(&request, options).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    assert_eq!(asked(w, from, "/inbox"), 0);
    w.clock.advance_ms(DOC_CACHE_MS);
    (wallet, shop, request)
}

/// The acceptance and the proof of a payment go after its call, and so do the copies the payee
/// asks for.
#[tokio::test]
async fn test_sends_proof_of_a_payment_goes_after_the_call() {
    let w = World::new();
    let (mut wallet, mut shop, request) = paid(&w).await;
    let from = w.router.log().len();
    wallet.send_now().await.unwrap();
    assert_eq!(asked(&w, from, "/inbox"), 2);
    shop.receive(None).await.unwrap();
    let selection = ResendSelection::default().with_request_hashes(vec![request.request_hash]);
    shop.request_resend(w.alice_id(), selection).await.unwrap();
    let from = w.router.log().len();
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&w, from, "/inbox"), 0);
    wallet.send_now().await.unwrap();
    assert_eq!(asked(&w, from, "/inbox"), 2);
}

/// A receive waits for no sender: they are looked up as a contact messages go to is, and the
/// next receive brings the message. A failed look-up is made again only after another receive.
#[tokio::test]
async fn test_sends_sender_of_a_received_message_is_looked_up_apart() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    wallet.send_apart(true);
    let (from, to) = (shop.identity(), wallet.identity());
    let sent = queue(&w, &mut shop, to, "1").await;
    shop.send_now().await.unwrap();

    let reads = w.homeserver.identity_reads(&from);
    assert!(received(&mut wallet).await.is_empty());
    assert_eq!(w.homeserver.identity_reads(&from), reads);
    let (work, ask) = asking(&mut wallet).await;
    w.homeserver.set_down(true);
    let failed = ask.ask().await;
    w.homeserver.set_down(false);
    finish(&mut wallet, &work, Some(failed)).await;
    assert!(wallet.work_due().is_empty());

    assert!(received(&mut wallet).await.is_empty());
    let again = due(&wallet);
    assert!(again.unreached());
    finish(&mut wallet, &again, None).await;
    assert_eq!(received(&mut wallet).await, [sent]);
}

/// Twenty requests to a contact that hasn't added the shop yet: once their first minutes are
/// over, a flush makes no request and writes nothing for them, whoever sends.
#[tokio::test]
async fn test_sends_refused_messages_cost_a_flush_nothing() {
    for apart in [false, true] {
        let w = World::new();
        let _wallet = uninviting_wallet(&w).await;
        let written = Arc::new(FaultStore::new(store(), StoreFault::None));
        let mut shop = contacts_shop(&w, written.clone()).await;
        shop.send_apart(apart);
        for n in 1..=20 {
            let asked = draft(&n.to_string(), w.clock.now_ms());
            shop.send_request(w.alice_id(), asked).await.unwrap();
        }
        shop.send_now().await.unwrap();
        assert_eq!(shop.queued_in_delivery().await.unwrap().len(), 20);
        w.clock.advance_ms(UNDELIVERABLE_QUICK_MS);
        shop.flush().await.unwrap();
        let (from, commits) = (w.router.log().len(), written.commits());
        shop.flush().await.unwrap();
        assert!(shop.work_due().is_empty() && shop.messages_to_send().is_empty());
        assert_eq!(w.router.log()[from..], [""; 0]);
        assert_eq!(written.commits(), commits);
    }
}

/// A request the passes leave out, refused as not admitted for more than their first minutes,
/// is tried at once by `retry_delivery`, and arrives once the payer added the shop. The call
/// only notes the message, as one that sends does, and a flush before its try makes no second
/// one.
#[tokio::test]
async fn test_retry_delivery_sends_a_request_the_passes_leave_out() {
    let w = World::new();
    let (mut shop, mut wallet, id) = left_out(&w).await;
    let from = w.router.log().len();
    shop.flush().await.unwrap();
    assert!(shop.messages_to_send().is_empty() && shop.work_due().is_empty());

    // Not admitted yet: one request to the payer's Dispatch, also when asked for twice before
    // the try.
    for _ in 0..2 {
        assert_unadmitted(shop.retry_delivery(&id).await.unwrap());
        assert!(shop.messages_to_send().contains(&id));
    }
    assert_eq!(w.router.log()[from..], [""; 0]);
    shop.send_now().await.unwrap();
    assert_eq!(asked(&w, from, ALICE_ORIGIN), 1);

    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let from = w.router.log().len();
    shop.flush().await.unwrap();
    assert!(shop.messages_to_send().is_empty());
    assert_unadmitted(shop.retry_delivery(&id).await.unwrap());
    shop.flush().await.unwrap();
    assert_eq!(asked(&w, from, ALICE_ORIGIN), 0);
    shop.send_now().await.unwrap();
    assert_eq!(asked(&w, from, "/inbox"), 1);
    assert_eq!(received(&mut wallet).await, std::slice::from_ref(&id));

    // Accepted already: it answers so, and nothing is asked of anyone.
    let from = w.router.log().len();
    let answer = shop.retry_delivery(&id).await.unwrap();
    assert!(
        matches!(answer, Some(MessageDelivery::Accepted { .. })),
        "{answer:?}"
    );
    assert!(shop.messages_to_send().is_empty());
    assert_eq!(w.router.log()[from..], [""; 0]);
}

/// Bob's shop, which sends apart, alice's wallet, which doesn't admit it yet, and a request
/// between them, refused so long ago that the passes leave it out.
async fn left_out(w: &World) -> (Paykit, Paykit, String) {
    let wallet = uninviting_wallet(w).await;
    let mut shop = contacts_shop(w, store()).await;
    shop.send_apart(true);
    let id = queue(w, &mut shop, w.alice_id(), "1").await;
    shop.send_now().await.unwrap();
    w.clock.advance_ms(UNDELIVERABLE_QUICK_MS);
    (shop, wallet, id)
}

#[track_caller]
fn assert_unadmitted(answer: Option<MessageDelivery>) {
    assert!(
        matches!(answer, Some(MessageDelivery::WaitingForAdmission { .. })),
        "{answer:?}"
    );
}

/// A message refused for good answers as failed and sends nothing, and one the client keeps
/// nothing of answers nothing.
#[tokio::test]
async fn test_retry_delivery_sends_nothing_of_a_failed_or_unknown_message() {
    let w = World::new();
    let (mut shop, wallet) = apart(&w).await;
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::PermissionMissing,
        current: serde_json::Value::Null,
    });
    let id = queue(&w, &mut shop, wallet.identity(), "1").await;
    shop.send_now().await.unwrap();
    let from = w.router.log().len();
    let answer = shop.retry_delivery(&id).await.unwrap();
    assert!(
        matches!(answer, Some(MessageDelivery::Failed { .. })),
        "{answer:?}"
    );
    let unknown = "A".repeat(id.len());
    assert_eq!(shop.retry_delivery(&unknown).await.unwrap(), None);
    assert!(shop.messages_to_send().is_empty() && shop.work_due().is_empty());
    assert_eq!(w.router.log()[from..], [""; 0]);
}

/// A message whose batch waits for the own Dispatch isn't queued yet: the call says so, and
/// notes nothing. The batch goes with a later flush, and the message after it.
#[tokio::test]
async fn test_retry_delivery_answers_that_a_message_is_still_kept() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    shop.receive(None).await.unwrap();
    w.router.remove(BOB_ORIGIN);
    let asked_at = draft("1", w.clock.now_ms());
    let sent = shop.send_request(wallet.identity(), asked_at).await;
    let sent = sent.unwrap();
    let kept = matches!(sent.delivery, MessageDelivery::Kept { .. });
    assert!(kept, "{:?}", sent.delivery);
    let from = w.router.log().len();
    let answer = shop.retry_delivery(&sent.msg_id).await.unwrap();
    assert_eq!(answer, Some(sent.delivery));
    assert!(shop.messages_to_send().is_empty() && shop.work_due().is_empty());
    assert_eq!(asked(&w, from, ALICE_ORIGIN), 0);

    w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
    shop.flush().await.unwrap();
    shop.send_now().await.unwrap();
    assert_eq!(received(&mut wallet).await, [sent.msg_id]);
}

/// A re-send goes only while the copy of the deny list is fresh, and `retry_delivery` doesn't
/// have it read: with an old copy the re-send waits for the next flush (Paykit spec 8.1).
#[tokio::test]
async fn test_retry_delivery_leaves_a_resend_to_the_flush_while_the_deny_copy_is_old() {
    let w = World::new();
    let (mut shop, wallet) = apart(&w).await;
    let id = queue(&w, &mut shop, wallet.identity(), "1").await;
    shop.send_now().await.unwrap();
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    shop.app_mut().resend(&id).await.unwrap();
    w.clock.advance_ms(LISTS_REFRESH_MS);
    let from = w.router.log().len();
    shop.retry_delivery(&id).await.unwrap();
    shop.send_now().await.unwrap();
    assert_eq!(asked(&w, from, "/inbox"), 0);
    assert_eq!(asked(&w, from, "/allow"), 0);
    shop.flush().await.unwrap();
    shop.send_now().await.unwrap();
    assert_eq!(asked(&w, from, "/inbox"), 1);
}

/// A block recorded since the message was queued, by this app or by another own app, keeps it
/// from going, and so does the host's own hold of it (Paykit spec 8.1, "Messages already
/// queued").
#[tokio::test]
async fn test_retry_delivery_leaves_a_blocked_or_held_message_queued() {
    #[derive(Clone, Copy, Debug)]
    enum By {
        Block,
        OtherAppsBlock,
        Hold,
    }
    for by in [By::Block, By::OtherAppsBlock, By::Hold] {
        let w = World::new();
        let (mut shop, mut wallet, id) = left_out(&w).await;
        let scopes = AppScopes::new().manage_contacts().build().unwrap();
        let mut other = w
            .join_with(&w.bob, "other", scopes, PaykitConfig::default(), store())
            .await;
        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        match by {
            By::Block => shop.block(&w.alice_id()).await.unwrap(),
            By::OtherAppsBlock => other.block(&w.alice_id()).await.unwrap(),
            By::Hold => assert!(shop.app_mut().hold_message("paykit", &id).await.unwrap()),
        }
        let from = w.router.log().len();
        shop.retry_delivery(&id).await.unwrap();
        shop.send_now().await.unwrap();
        assert_unadmitted(shop.message_delivery(&id).await.unwrap());
        assert_eq!(asked(&w, from, ALICE_ORIGIN), 0, "{by:?}");
        assert!(received(&mut wallet).await.is_empty());
    }
}

/// A single send reads the lists only if its own message waits for them, whatever else is
/// queued. The payee's cancellation doesn't.
#[tokio::test]
async fn test_sends_single_send_reads_the_lists_for_its_own_message_only() {
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w, store()).await;
    let now = w.clock.now_ms();
    let sent = shop.send_request(w.alice_id(), draft("1", now)).await;
    assert!(matches!(
        sent.unwrap().delivery,
        MessageDelivery::Accepted { .. }
    ));
    let record = shop.payee_activity().await.unwrap()[0].record;
    let waiting = shop.send_request(nobody(&w, "one"), draft("2", now)).await;
    w.alice.dispatch().fail_next(Fault::Unanswered {
        path: "/inbox".into(),
        after: 0,
    });
    let cancellation = shop.cancel_sent_request(&record, None).await.unwrap();
    w.clock.advance_ms(HOUR_MS);
    let from = w.router.log().len();
    for (msg_id, reads) in [(cancellation, 0), (waiting.unwrap().msg_id, 1)] {
        shop.retry_delivery(&msg_id).await.unwrap();
        assert_eq!(asked(&w, from, "/allow"), reads);
        assert_eq!(asked(&w, from, "/inbox"), 1);
    }
}
