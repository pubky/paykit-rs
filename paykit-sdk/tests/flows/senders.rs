//! A host that sends apart from the calls of the wallet (`Paykit::send_apart`): each contact's
//! messages go in turns of their own, and only the contact's own Homeserver holds them up
//! (Dispatch spec 11).

use crate::cancelled_request::uninviting_wallet;
use crate::common::{draft, over_hold, request_from, store, World, ALICE_ORIGIN, HOUR_MS};
use crate::publishing::contacts_shop;
use paykit_sdk::{
    AppScopes, MessageDelivery, PayOutcome, Paykit, PaykitConfig, RequestRef, ResendSelection,
    SendAsk, SendStep, Sending,
};
use pubky_dispatch_client::app::{AppEvent, Delivery, DOC_CACHE_MS, UNDELIVERABLE_QUICK_MS};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::store::{self, FaultStore};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use pubky_dispatch_core::http::ErrorCode;
use std::collections::VecDeque;
use std::sync::Arc;

const MINUTE_MS: u64 = 60_000;

/// The one contact that has something to send.
pub(crate) fn sending(app: &mut Paykit) -> Sending {
    let [sending] = app.take_sendings().try_into().unwrap();
    sending
}

/// The first turn of the one contact that has something to send, which asks for its
/// Homeserver.
pub(crate) async fn asking(app: &mut Paykit) -> SendAsk {
    let next = sending(app);
    match app.send_step(next).await.unwrap() {
        SendStep::Ask(ask) => ask,
        step => panic!("the contact is looked up first: {step:?}"),
    }
}

/// Drive `sending` to its end.
pub(crate) async fn finish(app: &mut Paykit, sending: Sending) {
    let mut next = Some(sending);
    while let Some(sending) = next {
        next = match app.send_step(sending).await.unwrap() {
            SendStep::Ask(ask) => Some(ask.ask().await),
            SendStep::Again(sending) => Some(sending),
            SendStep::Done => None,
        };
    }
}

/// Everything there is to send, one contact after the other.
pub(crate) async fn finish_all(app: &mut Paykit) {
    for next in app.take_sendings() {
        finish(app, next).await;
    }
}

/// Bob's shop, which sends apart, and alice's wallet, which admits it and whose
/// `identity.json` the shop has to read again.
async fn apart(w: &World) -> (Paykit, Paykit) {
    let wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(w, store()).await;
    shop.send_apart();
    w.clock.advance_ms(DOC_CACHE_MS);
    (shop, wallet)
}

/// Queue a request from the shop to `to`. Returns its message ID.
async fn queue(w: &World, shop: &mut Paykit, to: [u8; 32], value: &str) -> String {
    let sent = shop.send_request(to, draft(value, w.clock.now_ms())).await;
    let sent = sent.unwrap();
    let untried = matches!(sent.delivery, MessageDelivery::Queued { tries: 0, .. });
    assert!(untried, "{:?}", sent.delivery);
    assert_eq!(shop.sending_to(&sent.msg_id), Some(to));
    sent.msg_id
}

/// The requests that reached `wallet` since it last read, in their order.
async fn received(wallet: &mut Paykit) -> Vec<String> {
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
fn asked(w: &World, from: usize, part: &str) -> usize {
    let log = w.router.log();
    log[from..]
        .iter()
        .filter(|made| made.contains(part))
        .count()
}

/// A contact that published no `identity.json`.
fn nobody(w: &World, name: &str) -> [u8; 32] {
    let signer = w.signer(name, &format!("https://{name}.example"));
    signer.identity().public()
}

#[tokio::test]
async fn test_senders_contact_that_cannot_be_reached_holds_up_no_other() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let (away, to) = (nobody(&w, "away"), wallet.identity());
    let unsent = queue(&w, &mut shop, away, "1").await;
    let ask = asking(&mut shop).await;
    // Another call answers while the contact is asked for, and its message goes.
    let sent = queue(&w, &mut shop, to, "2").await;
    let next = sending(&mut shop);
    assert_eq!(next.to(), to);
    finish(&mut shop, next).await;
    assert_eq!(received(&mut wallet).await, [sent]);
    // The other stays queued, its contact known as one that couldn't be reached.
    let back = ask.ask().await;
    assert!(!back.unreached());
    finish(&mut shop, back).await;
    assert!(shop.take_sendings().is_empty());
    let left = shop.app().delivery(&unsent).await.unwrap();
    assert!(matches!(left, Some(Delivery::Queued { tries: 1, .. })));
    assert!(!shop.flush().await.unwrap());
    let next = sending(&mut shop);
    assert!(next.to() == away && next.unreached());
}

#[tokio::test]
async fn test_senders_two_messages_to_a_contact_go_in_order_past_a_flush() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let to = wallet.identity();
    let first = queue(&w, &mut shop, to, "1").await;
    let ask = asking(&mut shop).await;
    let second = queue(&w, &mut shop, to, "2").await;
    let (from, reads) = (w.router.log().len(), w.homeserver.identity_reads(&to));
    assert!(!shop.flush().await.unwrap());
    assert!(shop.take_sendings().is_empty(), "one at a time");
    assert_eq!(asked(&w, from, "/inbox"), 0, "left to its sending");
    assert_eq!(w.homeserver.identity_reads(&to), reads);
    finish(&mut shop, ask.ask().await).await;
    assert!(!shop.flush().await.unwrap());
    assert!(shop.take_sendings().is_empty());
    assert_eq!(asked(&w, from, "/inbox"), 2);
    assert_eq!(w.homeserver.identity_reads(&to), reads + 1);
    assert_eq!(received(&mut wallet).await, [first, second]);
}

#[tokio::test]
async fn test_senders_more_messages_than_a_turn_tries_go_in_the_next() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let to = wallet.identity();
    let mut queued = Vec::new();
    for n in 1..=5 {
        queued.push(queue(&w, &mut shop, to, &n.to_string()).await);
    }
    let back = asking(&mut shop).await.ask().await;
    let step = shop.send_step(back).await.unwrap();
    let SendStep::Again(next) = step else {
        panic!("one is left: {step:?}");
    };
    assert_eq!(received(&mut wallet).await, queued[..4]);
    assert_eq!(shop.sending_to(&queued[3]), None);
    assert_eq!(shop.sending_to(&queued[4]), Some(to));
    finish(&mut shop, next).await;
    assert_eq!(received(&mut wallet).await, queued[4..]);
}

/// Contacts whose lookup fails at once, as while the device is offline, take two turns and one
/// lookup each, however often the host asks for what there is to send. Nothing begins again
/// before the next flush.
#[tokio::test]
async fn test_senders_lookups_that_fail_at_once_end() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    shop.send_apart();
    let contacts: Vec<_> = (0..47).map(|n| nobody(&w, &format!("away{n}"))).collect();
    for to in &contacts {
        queue(&w, &mut shop, *to, "1").await;
    }
    for pass in 1..=2 {
        let (mut open, mut turns) = (VecDeque::new(), 0);
        loop {
            open.extend(shop.take_sendings());
            let Some(next) = open.pop_front() else { break };
            turns += 1;
            assert!(turns <= 2 * contacts.len(), "the sends don't end");
            match shop.send_step(next).await.unwrap() {
                SendStep::Ask(ask) => open.push_back(ask.ask().await),
                SendStep::Again(next) => open.push_back(next),
                SendStep::Done => {}
            }
        }
        assert_eq!(turns, 2 * contacts.len());
        for queued in shop.app().queued_messages("paykit").await.unwrap() {
            assert_eq!(w.homeserver.identity_reads(&queued.to), pass);
            // The second try finds the contact still out of reach, so it isn't counted.
            let tried = shop.app().outbox_delivery(&queued.msg_id).await.unwrap();
            assert_eq!(tried.map(|tried| tried.tries), Some(1));
        }
        assert!(!shop.flush().await.unwrap());
    }
}

/// A task that is cancelled or panics while the contact's Homeserver is asked. It isn't begun
/// again for the same messages, or a host whose lookup always panics would never end.
#[tokio::test]
async fn test_senders_dropped_sending_frees_its_contact() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let to = wallet.identity();
    let first = queue(&w, &mut shop, to, "1").await;
    drop(asking(&mut shop).await);
    assert!(shop.take_sendings().is_empty());
    let second = queue(&w, &mut shop, to, "2").await;
    finish_all(&mut shop).await;
    assert_eq!(received(&mut wallet).await, [first, second]);

    // With no other message, what it left goes after the next flush.
    w.clock.advance_ms(DOC_CACHE_MS);
    let third = queue(&w, &mut shop, to, "3").await;
    drop(asking(&mut shop).await);
    assert!(shop.take_sendings().is_empty());
    assert!(!shop.flush().await.unwrap());
    finish_all(&mut shop).await;
    assert_eq!(received(&mut wallet).await, [third]);
}

/// The app is closed and loaded again while the contact's Homeserver is asked: what comes back
/// belongs to the value that is gone.
#[tokio::test]
async fn test_senders_sending_of_another_loaded_value_does_nothing() {
    for own in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let kept = store();
        let mut shop = contacts_shop(&w, Arc::clone(&kept)).await;
        shop.send_apart();
        w.clock.advance_ms(DOC_CACHE_MS);
        let to = wallet.identity();
        let sent = queue(&w, &mut shop, to, "1").await;
        let ask = asking(&mut shop).await;
        let app_id = shop.app_id();
        drop(shop);
        let clock = Arc::clone(&w.clock);
        let mut shop = w.load_on_clock(&w.bob, kept, app_id, clock).await;
        shop.send_apart();
        let mut open = None;
        if own {
            assert!(!shop.flush().await.unwrap());
            open = Some(asking(&mut shop).await);
        }
        let stale = ask.ask().await;
        let (from, reads) = (w.router.log().len(), w.homeserver.identity_reads(&to));
        let step = shop.send_step(stale).await.unwrap();
        assert!(matches!(step, SendStep::Done), "{step:?}");
        assert_eq!(w.router.log().len(), from);
        assert!(shop.take_sendings().is_empty(), "no place was freed");
        // Its answer wasn't taken either: the contact is still to be looked up.
        let ask = match open {
            Some(ask) => ask,
            None => {
                assert!(!shop.flush().await.unwrap());
                asking(&mut shop).await
            }
        };
        finish(&mut shop, ask.ask().await).await;
        assert_eq!(asked(&w, from, "/inbox"), 1);
        assert_eq!(w.homeserver.identity_reads(&to), reads + 1);
        assert_eq!(received(&mut wallet).await, [sent]);
    }
}

/// A flush leaves a contact to its `Sending`, also one it could send to at once.
#[tokio::test]
async fn test_senders_flush_leaves_a_contact_to_its_sending() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let to = wallet.identity();
    let first = queue(&w, &mut shop, to, "1").await;
    finish_all(&mut shop).await;
    let second = queue(&w, &mut shop, to, "2").await;
    let next = sending(&mut shop);
    let from = w.router.log().len();
    assert!(!shop.flush().await.unwrap());
    assert_eq!(asked(&w, from, "/inbox"), 0);
    finish(&mut shop, next).await;
    assert_eq!(received(&mut wallet).await, [first, second]);
}

/// What a dropped task leaves is the next flush's, which itself tries what needs no lookup.
#[tokio::test]
async fn test_senders_flush_tries_what_a_dropped_sending_left() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let to = wallet.identity();
    let first = queue(&w, &mut shop, to, "1").await;
    finish_all(&mut shop).await;
    let second = queue(&w, &mut shop, to, "2").await;
    drop(sending(&mut shop));
    let from = w.router.log().len();
    assert!(!shop.flush().await.unwrap());
    assert_eq!(asked(&w, from, "/inbox"), 1);
    assert!(shop.take_sendings().is_empty());
    assert_eq!(received(&mut wallet).await, [first, second]);
}

/// A contact's Dispatch whose answer to each message takes as long as a copy of an
/// `identity.json` counts.
struct SlowInbox {
    inner: Arc<dyn Transport>,
    clock: Arc<TestClock>,
}

impl Transport for SlowInbox {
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
async fn test_senders_copy_that_ends_during_a_try_is_asked_for_again() {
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
    let next = asking(&mut shop).await.ask().await;
    let (from, reads) = (w.router.log().len(), w.homeserver.identity_reads(&to));
    let step = shop.send_step(next).await.unwrap();
    let SendStep::Ask(ask) = step else {
        panic!("the contact is looked up again: {step:?}");
    };
    assert_eq!(asked(&w, from, "/inbox"), 1);
    assert_eq!(w.homeserver.identity_reads(&to), reads);
    let sent = shop.app().delivery(&first).await.unwrap();
    assert!(matches!(sent, Some(Delivery::Accepted { .. })), "{sent:?}");
    finish(&mut shop, ask.ask().await).await;
    assert_eq!(received(&mut wallet).await, [first, second]);
}

/// Nobody asks for a contact whose messages are held.
#[tokio::test]
async fn test_senders_blocked_contact_is_not_looked_up() {
    let w = World::new();
    let (mut shop, wallet) = apart(&w).await;
    let to = wallet.identity();
    queue(&w, &mut shop, to, "1").await;
    shop.block(&to).await.unwrap();
    let next = sending(&mut shop);
    let step = shop.send_step(next).await.unwrap();
    assert!(matches!(step, SendStep::Done), "{step:?}");
}

/// A change of the deny list told between the turns: the second one reads the list before it
/// sends (Paykit spec 8.1, "Messages already queued").
#[tokio::test]
async fn test_senders_deny_change_between_the_turns_is_read_before_the_send() {
    for blocks_the_contact in [false, true] {
        let w = World::new();
        let (mut shop, wallet) = apart(&w).await;
        let scopes = AppScopes::new().manage_contacts().build().unwrap();
        let mut other = w
            .join_with(&w.bob, "other", scopes, PaykitConfig::default(), store())
            .await;
        let to = wallet.identity();
        queue(&w, &mut shop, to, "1").await;
        let ask = asking(&mut shop).await;
        let blocked = if blocks_the_contact {
            to
        } else {
            nobody(&w, "one")
        };
        other.block(&blocked).await.unwrap();
        shop.app_mut().receive(None).await.unwrap();
        let from = w.router.log().len();
        finish(&mut shop, ask.ask().await).await;
        assert_eq!(asked(&w, from, "/allow"), 1);
        assert_eq!(asked(&w, from, "/inbox"), usize::from(!blocks_the_contact));
    }
}

#[tokio::test]
async fn test_senders_contact_blocked_between_the_turns_gets_nothing() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    let to = wallet.identity();
    queue(&w, &mut shop, to, "1").await;
    let ask = asking(&mut shop).await;
    shop.block(&to).await.unwrap();
    let from = w.router.log().len();
    finish(&mut shop, ask.ask().await).await;
    assert_eq!(asked(&w, from, "/inbox"), 0);
    assert!(received(&mut wallet).await.is_empty());
}

/// The service time of the first turn goes on to the second and ages meanwhile (Paykit spec
/// 8.1, "Messages already queued").
#[tokio::test]
async fn test_senders_window_that_ends_between_the_turns_ends_the_message() {
    for ends in [false, true] {
        let w = World::new();
        let (mut shop, wallet) = apart(&w).await;
        let to = wallet.identity();
        let mut lasting = draft("1", w.clock.now_ms());
        lasting.proposal_expires_at_ms = None;
        let sent = shop.send_request(to, lasting).await.unwrap().msg_id;
        w.clock.advance_ms(30 * 24 * HOUR_MS - 6 * MINUTE_MS);
        let ask = asking(&mut shop).await;
        let from = w.router.log().len();
        w.clock.advance_ms(if ends { 7 } else { 0 } * MINUTE_MS);
        finish(&mut shop, ask.ask().await).await;
        assert_eq!(asked(&w, from, "/allow"), 0, "the lists are fresh");
        assert_eq!(asked(&w, from, "/inbox"), usize::from(!ends));
        let delivery = shop.message_delivery(&sent).await.unwrap();
        let accepted = matches!(delivery, Some(MessageDelivery::Accepted { .. }));
        assert_eq!(accepted, !ends);
    }
}

/// However many contacts a call leaves messages for, their turns read the lists once, as the
/// call would have, and after a read that failed not before the next flush.
#[tokio::test]
async fn test_senders_turns_of_several_contacts_read_the_lists_once() {
    for fails in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = contacts_shop(&w, store()).await;
        shop.send_apart();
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
        finish_all(&mut shop).await;
        assert_eq!(asked(&w, from, "/allow"), 1);
        assert_eq!(received(&mut wallet).await.len(), usize::from(!fails));
        shop.flush().await.unwrap();
        finish_all(&mut shop).await;
        assert_eq!(received(&mut wallet).await.len(), usize::from(fails));
    }
}

/// A deny change told after a read of the lists that failed has them read again, once however
/// many contacts wait, also where that read fails too.
#[tokio::test]
async fn test_senders_deny_change_after_a_failed_read_has_the_lists_read_again() {
    for fails_again in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = contacts_shop(&w, store()).await;
        shop.send_apart();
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
        let (mut open, from) = (shop.take_sendings(), w.router.log().len());
        let first = open.iter().position(|next| next.to() != to).unwrap();
        finish(&mut shop, open.remove(first)).await;
        assert_eq!(asked(&w, from, "/allow"), 1);

        other.block(&nobody(&w, "blocked")).await.unwrap();
        shop.app_mut().receive(None).await.unwrap();
        if fails_again {
            unanswered();
        }
        let from = w.router.log().len();
        for next in open {
            finish(&mut shop, next).await;
        }
        assert_eq!(asked(&w, from, "/allow"), 1);
        let got = usize::from(!fails_again);
        assert_eq!(received(&mut wallet).await.len(), got);
    }
}

/// The lists couldn't be read while one contact's message was judged. The next flush or receive
/// reads them, and that serves a send that was open all along: its message goes without another
/// flush. The first contact's goes with the next flush.
#[tokio::test]
async fn test_senders_lists_that_a_later_call_read_serve_an_open_send() {
    for by_flush in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = contacts_shop(&w, store()).await;
        shop.send_apart();
        let (to, away) = (wallet.identity(), nobody(&w, "away"));
        let sent = queue(&w, &mut shop, to, "1").await;
        let waits = queue(&w, &mut shop, away, "1").await;
        w.clock.advance_ms(HOUR_MS);
        w.bob.dispatch().fail_next(Fault::Unanswered {
            path: "/allow".into(),
            after: 0,
        });
        let mut open = shop.take_sendings();
        let first = open.iter().position(|next| next.to() == away).unwrap();
        finish(&mut shop, open.remove(first)).await;
        assert_eq!(shop.sending_to(&waits), None);

        let from = w.router.log().len();
        if by_flush {
            shop.flush().await.unwrap();
        } else {
            shop.receive(None).await.unwrap();
        }
        assert!(asked(&w, from, "/allow") > 0);
        finish(&mut shop, open.remove(0)).await;
        assert_eq!(received(&mut wallet).await, [sent], "flush: {by_flush}");
        shop.flush().await.unwrap();
        assert_eq!(shop.sending_to(&waits), Some(away));
    }
}

/// Alice's wallet, which sends apart and just paid a request of the shop, whose
/// `identity.json` it has to read again.
async fn paid(w: &World) -> (Paykit, Paykit, RequestRef) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let draft = draft("1", w.clock.now_ms());
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    wallet.send_apart();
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
async fn test_senders_proof_of_a_payment_goes_after_the_call() {
    let w = World::new();
    let (mut wallet, mut shop, request) = paid(&w).await;
    let from = w.router.log().len();
    finish_all(&mut wallet).await;
    assert_eq!(asked(&w, from, "/inbox"), 2);
    shop.receive(None).await.unwrap();
    let selection = ResendSelection::default().with_request_hashes(vec![request.request_hash]);
    shop.request_resend(w.alice_id(), selection).await.unwrap();
    let from = w.router.log().len();
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&w, from, "/inbox"), 0);
    finish_all(&mut wallet).await;
    assert_eq!(asked(&w, from, "/inbox"), 2);
}

/// A message another call tried since it was noted isn't tried again, unless a call asked for
/// it once more after that.
#[tokio::test]
async fn test_senders_message_tried_since_it_was_noted_is_not_tried_again() {
    for asked_again in [false, true] {
        let w = World::new();
        let (mut wallet, _shop, _) = paid(&w).await;
        let ask = asking(&mut wallet).await;
        // The flush of another protocol tries the acceptance, which the payee's Dispatch
        // refuses, and the proof.
        w.bob.dispatch().fail_next(Fault::Error {
            path: "/inbox".into(),
            code: ErrorCode::NotAdmitted,
            current: serde_json::Value::Null,
        });
        let from = w.router.log().len();
        wallet.app_mut().flush_outbox().await.unwrap();
        assert_eq!(asked(&w, from, "/inbox"), 2);
        if asked_again {
            let queued = wallet.app().queued_messages("paykit").await.unwrap();
            let [refused] = queued.try_into().unwrap();
            wallet.retry_delivery(&refused.msg_id).await.unwrap();
        }
        finish(&mut wallet, ask.ask().await).await;
        assert_eq!(asked(&w, from, "/inbox"), 2 + usize::from(asked_again));
        wallet.flush().await.unwrap();
        finish_all(&mut wallet).await;
        assert_eq!(asked(&w, from, "/inbox"), 3);
    }
}

/// A host that looked a contact up itself, and holds the answer, sends to it without asking
/// its Homeserver again.
#[tokio::test]
async fn test_senders_request_with_a_failed_lookup_held_reads_nothing_more() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let to = nobody(&w, "away");
    let lookup = shop.app_mut().recipient_lookup(&to).await.unwrap().unwrap();
    let copy = lookup.ask().await;
    let held = shop.app_mut().take_recipient(copy).await.unwrap();
    let draft = draft("1", w.clock.now_ms());
    shop.send_request(to, draft.clone()).await.unwrap();
    assert_eq!(w.homeserver.identity_reads(&to), 1);
    drop(held);
    shop.send_request(to, draft).await.unwrap();
    assert!(w.homeserver.identity_reads(&to) > 1);
}

/// A receive waits for no sender: the sender's `Sending` looks them up, and the next receive
/// brings the message. A failed look-up is made again only after another receive.
#[tokio::test]
async fn test_senders_sender_of_a_received_message_is_looked_up_apart() {
    let w = World::new();
    let (mut shop, mut wallet) = apart(&w).await;
    wallet.send_apart();
    let (from, to) = (shop.identity(), wallet.identity());
    let sent = queue(&w, &mut shop, to, "1").await;
    finish_all(&mut shop).await;

    let reads = w.homeserver.identity_reads(&from);
    assert!(received(&mut wallet).await.is_empty());
    assert_eq!(w.homeserver.identity_reads(&from), reads);
    let ask = asking(&mut wallet).await;
    w.homeserver.set_down(true);
    let failed = ask.ask().await;
    w.homeserver.set_down(false);
    finish(&mut wallet, failed).await;
    assert!(wallet.take_sendings().is_empty());

    assert!(received(&mut wallet).await.is_empty());
    let again = sending(&mut wallet);
    assert!(again.unreached());
    finish(&mut wallet, again).await;
    assert_eq!(received(&mut wallet).await, [sent]);
}

/// A contact the last message couldn't reach writes, after the client forgot that failed read:
/// they are looked up in a place of those who couldn't be reached, until they answer.
#[tokio::test]
async fn test_senders_look_up_of_a_sender_keeps_them_as_unreached() {
    let w = World::new();
    let (mut wallet, mut shop, _) = paid(&w).await;
    let from = shop.identity();
    // Neither the contact's Homeserver nor, for the two messages, their Dispatch answers.
    for _ in 0..2 {
        w.bob.dispatch().fail_next(Fault::Unanswered {
            path: "/inbox".into(),
            after: 0,
        });
    }
    w.homeserver.set_down(true);
    finish_all(&mut wallet).await;
    w.homeserver.set_down(false);
    w.clock.advance_ms(DOC_CACHE_MS);
    let other = nobody(&w, "other");
    let lookup = wallet.app_mut().recipient_lookup(&other).await.unwrap();
    let copy = lookup.unwrap().ask().await;
    drop(wallet.app_mut().take_recipient(copy).await.unwrap());

    queue_from(&w, &mut shop, wallet.identity()).await;
    assert!(received(&mut wallet).await.is_empty());
    let next = sending(&mut wallet);
    assert!(next.to() == from && next.unreached());
    finish(&mut wallet, next).await;
    assert_eq!(received(&mut wallet).await.len(), 1);
    // The two messages go in a turn of the contact's own, so they have answered.
    w.clock.advance_ms(DOC_CACHE_MS);
    wallet.flush().await.unwrap();
    finish_all(&mut wallet).await;
    assert!(wallet
        .app()
        .queued_messages("paykit")
        .await
        .unwrap()
        .is_empty());
    w.clock.advance_ms(DOC_CACHE_MS);
    queue_from(&w, &mut shop, wallet.identity()).await;
    assert!(received(&mut wallet).await.is_empty());
    assert!(!sending(&mut wallet).unreached());
}

/// Send a request from the shop to `to`.
async fn queue_from(w: &World, shop: &mut Paykit, to: [u8; 32]) {
    let sent = shop.send_request(to, draft("3", w.clock.now_ms())).await;
    let delivery = sent.unwrap().delivery;
    assert!(
        matches!(delivery, MessageDelivery::Accepted { .. }),
        "{delivery:?}"
    );
}

/// Twenty requests to a contact that hasn't added the shop yet: once their first minutes are
/// over, a flush makes no request and writes nothing for them, whoever sends.
#[tokio::test]
async fn test_senders_refused_messages_cost_a_flush_nothing() {
    for apart in [false, true] {
        let w = World::new();
        let _wallet = uninviting_wallet(&w).await;
        let written = Arc::new(FaultStore::new(store(), store::Fault::None));
        let mut shop = contacts_shop(&w, written.clone()).await;
        if apart {
            shop.send_apart();
        }
        for n in 1..=20 {
            let asked = draft(&n.to_string(), w.clock.now_ms());
            shop.send_request(w.alice_id(), asked).await.unwrap();
        }
        finish_all(&mut shop).await;
        assert_eq!(shop.queued_in_delivery().await.unwrap().len(), 20);
        w.clock.advance_ms(UNDELIVERABLE_QUICK_MS);
        shop.flush().await.unwrap();
        let (from, commits) = (w.router.log().len(), written.commits());
        assert!(!shop.flush().await.unwrap());
        assert!(shop.take_sendings().is_empty());
        assert_eq!(w.router.log()[from..], [""; 0]);
        assert_eq!(written.commits(), commits);
    }
}

/// A request the passes leave out, refused as not admitted for more than their first minutes,
/// is tried at once by `retry_delivery`, and arrives once the payer added the shop. A flush
/// beside a try that goes apart doesn't make a second one.
#[tokio::test]
async fn test_retry_delivery_sends_a_request_the_passes_leave_out() {
    for apart in [false, true] {
        let w = World::new();
        let mut wallet = uninviting_wallet(&w).await;
        let mut shop = contacts_shop(&w, store()).await;
        if apart {
            shop.send_apart();
        }
        let asked_at = draft("1", w.clock.now_ms());
        let sent = shop.send_request(w.alice_id(), asked_at).await.unwrap();
        let id = sent.msg_id;
        finish_all(&mut shop).await;
        w.clock.advance_ms(UNDELIVERABLE_QUICK_MS);
        let from = w.router.log().len();
        shop.flush().await.unwrap();
        finish_all(&mut shop).await;
        assert_eq!(asked(&w, from, ALICE_ORIGIN), 0);

        // Not admitted yet: one request to the payer's Dispatch, also when asked for twice
        // before a try that goes apart.
        for _ in 0..1 + usize::from(apart) {
            let answer = shop.retry_delivery(&id).await.unwrap();
            assert!(
                matches!(answer, Some(MessageDelivery::WaitingForAdmission { .. })),
                "{answer:?}"
            );
        }
        finish_all(&mut shop).await;
        assert_eq!(asked(&w, from, ALICE_ORIGIN), 1);

        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        let from = w.router.log().len();
        shop.flush().await.unwrap();
        finish_all(&mut shop).await;
        assert_eq!(asked(&w, from, ALICE_ORIGIN), 0);
        let answer = shop.retry_delivery(&id).await.unwrap();
        if apart {
            assert!(
                matches!(answer, Some(MessageDelivery::WaitingForAdmission { .. })),
                "{answer:?}"
            );
            assert_eq!(shop.sending_to(&id), Some(w.alice_id()));
            assert!(!shop.flush().await.unwrap());
            assert_eq!(asked(&w, from, ALICE_ORIGIN), 0);
            finish_all(&mut shop).await;
        } else {
            assert!(
                matches!(answer, Some(MessageDelivery::Accepted { .. })),
                "{answer:?}"
            );
        }
        shop.flush().await.unwrap();
        finish_all(&mut shop).await;
        assert_eq!(asked(&w, from, "/inbox"), 1);
        assert_eq!(received(&mut wallet).await, std::slice::from_ref(&id));

        // Accepted already: it answers so, and nothing is asked of anyone.
        let from = w.router.log().len();
        let answer = shop.retry_delivery(&id).await.unwrap();
        assert!(
            matches!(answer, Some(MessageDelivery::Accepted { .. })),
            "{answer:?}"
        );
        assert!(shop.take_sendings().is_empty());
        assert_eq!(w.router.log()[from..], [""; 0]);
    }
}

/// A message refused for good answers as failed and sends nothing, and one the client keeps
/// nothing of answers nothing.
#[tokio::test]
async fn test_retry_delivery_sends_nothing_of_a_failed_or_unknown_message() {
    for apart in [false, true] {
        let w = World::new();
        let _wallet = w.wallet("wallet").await;
        let mut shop = contacts_shop(&w, store()).await;
        w.alice.dispatch().fail_next(Fault::Error {
            path: "/inbox".into(),
            code: ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
        let asked_at = draft("1", w.clock.now_ms());
        let sent = shop.send_request(w.alice_id(), asked_at).await.unwrap();
        if apart {
            shop.send_apart();
        }
        let from = w.router.log().len();
        let answer = shop.retry_delivery(&sent.msg_id).await.unwrap();
        assert!(
            matches!(answer, Some(MessageDelivery::Failed { .. })),
            "{answer:?}"
        );
        let unknown = "A".repeat(sent.msg_id.len());
        assert_eq!(shop.retry_delivery(&unknown).await.unwrap(), None);
        assert!(shop.take_sendings().is_empty());
        assert_eq!(w.router.log()[from..], [""; 0]);
    }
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
        for apart in [false, true] {
            let w = World::new();
            let mut wallet = uninviting_wallet(&w).await;
            let mut shop = contacts_shop(&w, store()).await;
            let scopes = AppScopes::new().manage_contacts().build().unwrap();
            let mut other = w
                .join_with(&w.bob, "other", scopes, PaykitConfig::default(), store())
                .await;
            if apart {
                shop.send_apart();
            }
            let asked_at = draft("1", w.clock.now_ms());
            let sent = shop.send_request(w.alice_id(), asked_at).await.unwrap();
            let id = sent.msg_id;
            finish_all(&mut shop).await;
            w.clock.advance_ms(UNDELIVERABLE_QUICK_MS);
            wallet.app_mut().invite(&w.bob_id()).await.unwrap();
            match by {
                By::Block => shop.block(&w.alice_id()).await.unwrap(),
                By::OtherAppsBlock => other.block(&w.alice_id()).await.unwrap(),
                By::Hold => assert!(shop.app_mut().hold_message("paykit", &id).await.unwrap()),
            }
            let from = w.router.log().len();
            let answer = shop.retry_delivery(&id).await.unwrap();
            finish_all(&mut shop).await;
            assert!(
                matches!(answer, Some(MessageDelivery::WaitingForAdmission { .. })),
                "{by:?} {answer:?}"
            );
            assert_eq!(asked(&w, from, ALICE_ORIGIN), 0, "{by:?} {apart}");
            assert!(received(&mut wallet).await.is_empty());
        }
    }
}

/// A single send reads the lists only if its own message waits for them, whatever else is
/// queued. The payee's cancellation doesn't.
#[tokio::test]
async fn test_senders_single_send_reads_the_lists_for_its_own_message_only() {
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
