//! The `resend_request` to a contact the user just added (Paykit spec 9, "A newly added
//! contact"): it goes once the own Dispatch applied the addition, is tried once, and neither
//! holds anything up nor shows.

use crate::common::{
    asked as windows, draft, request_from, store, World, ALICE_ORIGIN, BOB_ORIGIN,
};
use crate::list_delivery::share;
use crate::publishing::contacts_shop;
use crate::sends::{asked, due, finish, nobody, queue, received};
use paykit_lib::Kind;
use paykit_sdk::{
    AppScopes, MessageDelivery, PayOptions, Paykit, PaykitBackup, PaykitConfig, PaykitError,
    PeersCall, StepAnswer, LISTS_REFRESH_MS,
};
use pubky_dispatch_client::app::{AppError, AppEvent, PeerWork, DOC_CACHE_MS};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::error::{StoreError, TransportError};
use pubky_dispatch_client::store::{client_namespace, Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::http::ErrorCode;
use std::sync::Arc;

/// Alice's app, which asks for payments and pays; bob's Dispatch admits nothing of hers yet.
async fn seller(w: &World) -> Paykit {
    let scopes = AppScopes::new().pay().request().manage_contacts();
    w.join(&w.alice, "seller", scopes.build().unwrap()).await
}

/// Bob's app, which manages his contacts, and alice's, which keeps bob, so that an ask of his
/// is admitted.
async fn both(w: &World) -> (Paykit, Paykit) {
    let mut seller = seller(w).await;
    seller.app_mut().keep_peer(&w.bob_id()).await.unwrap();
    (contacts_shop(w, store()).await, seller)
}

/// The kinds of what `app` still has queued to anyone.
async fn queued(app: &Paykit) -> Vec<String> {
    let queued = app.app().queued_messages("paykit").await.unwrap();
    queued.into_iter().map(|message| message.kind).collect()
}

/// Whether `events` tell how the delivery of a message ended.
fn tell_an_end(events: &[AppEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            AppEvent::MessageAccepted { .. }
                | AppEvent::MessageUndelivered { .. }
                | AppEvent::DeliveryUnknown { .. }
        )
    })
}

/// Nothing of an ask is left at `app`: not queued, not told, and not sent by a later pass.
async fn assert_gone(w: &World, app: &mut Paykit) {
    assert_eq!(queued(app).await, [""; 0]);
    let from = w.router.log().len();
    let read = app.receive(None).await.unwrap().report;
    assert!(!tell_an_end(&read.events), "{:?}", read.events);
    app.flush().await.unwrap();
    assert!(!tell_an_end(&app.unacknowledged_events().await.unwrap()));
    assert!(app.notices().await.unwrap().is_empty());
    assert_eq!(asked(w, from, ALICE_ORIGIN), 0);
}

/// A request alice sends bob is refused, and bob adds her six minutes later, through the call
/// that asks her if `asks`. Returns the request, and what of it bob's app has after the next pass of
/// hers. `added`: alice added bob before she sent it.
async fn request_refused_before(added: bool, asks: bool) -> (String, Vec<String>) {
    let w = World::new();
    let mut seller = seller(&w).await;
    if added {
        seller.keep_peer(&w.bob_id()).await.unwrap();
    }
    let scopes = AppScopes::new().pay().manage_contacts();
    let mut wallet = w.join(&w.bob, "wallet", scopes.build().unwrap()).await;
    let request = draft("1", w.clock.now_ms());
    let sent = seller.send_request(w.bob_id(), request).await.unwrap();
    let waits = matches!(sent.delivery, MessageDelivery::WaitingForAdmission { .. });
    assert!(waits, "{:?}", sent.delivery);
    // A pass more than five minutes later tries it, and the next is due in an hour.
    w.clock.advance_ms(6 * 60_000);
    seller.flush().await.unwrap();
    if asks {
        wallet.keep_peer(&w.alice_id()).await.unwrap();
    } else {
        // The client's own call asks nobody.
        wallet.app_mut().keep_peer(&w.alice_id()).await.unwrap();
    }
    seller.receive(None).await.unwrap();
    seller.flush().await.unwrap();
    (sent.msg_id, received(&mut wallet).await)
}

/// Two who add each other one after the other: what the first sent before the second added them
/// arrives with the next pass of the first one's app, though its retry would wait longer.
#[tokio::test]
async fn test_new_contact_request_refused_before_arrives() {
    let (_, arrived) = request_refused_before(true, false).await;
    assert!(arrived.is_empty());
    let (sent, arrived) = request_refused_before(true, true).await;
    assert_eq!(arrived, [sent]);
}

/// The same when the first never added the second: the reply grant of the request admits the ask.
#[tokio::test]
async fn test_new_contact_request_of_one_who_added_nobody_arrives() {
    let (_, arrived) = request_refused_before(false, false).await;
    assert!(arrived.is_empty());
    let (sent, arrived) = request_refused_before(false, true).await;
    assert_eq!(arrived, [sent]);
}

/// Somebody the own Dispatch admits already, kept or by the reply grant of a message, had
/// nothing refused: adding them is the one request to the own Dispatch, and no ask goes.
#[tokio::test]
async fn test_new_contact_admitted_before_is_not_asked() {
    for kept in [true, false] {
        let w = World::new();
        let (mut shop, _seller) = both(&w).await;
        if kept {
            shop.app_mut().keep_peer(&w.alice_id()).await.unwrap();
        } else {
            let request = draft("1", w.clock.now_ms());
            shop.send_request(w.alice_id(), request).await.unwrap();
        }
        assert!(shop.app().admits(&w.alice_id()).await.unwrap());
        for _ in 0..2 {
            let from = w.router.log().len();
            shop.keep_peer(&w.alice_id()).await.unwrap();
            assert_eq!(queued(&shop).await, [""; 0]);
            assert_eq!(w.router.log().len(), from + 1, "kept: {kept}");
        }
        // Nor when the answer comes late.
        w.bob.dispatch().fail_next(Fault::LoseAnswer {
            path: "/ops".into(),
        });
        shop.keep_peer(&w.alice_id()).await.unwrap_err();
        shop.receive(None).await.unwrap();
        shop.flush().await.unwrap();
        assert!(windows(&shop, &w.alice_id()).await.is_empty());
    }
}

/// An addition whose answer was lost, and which another call learned was applied, is still
/// followed by its ask when the host adds the contact again.
#[tokio::test]
async fn test_new_contact_added_again_after_a_lost_answer_is_asked_once() {
    let w = World::new();
    let (mut shop, _seller) = both(&w).await;
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    shop.keep_peer(&w.alice_id()).await.unwrap_err();
    // The client's own read, after which Paykit has no turn of its own.
    shop.app_mut().receive(None).await.unwrap();
    let at = Some(w.clock.now_ms());
    assert!(shop.app().admits(&w.alice_id()).await.unwrap());
    assert!(windows(&shop, &w.alice_id()).await.is_empty());
    // The ask names the time of that read, not of the later answer to another addition.
    w.clock.advance_ms(1_000);
    shop.keep_peer(&nobody(&w, "another")).await.unwrap();
    for _ in 0..2 {
        shop.keep_peer(&w.alice_id()).await.unwrap();
        assert_eq!(windows(&shop, &w.alice_id()).await, [(at, at)]);
    }
    assert_eq!(queued(&shop).await, [""; 0]);
}

/// The ask names the service time of the answer to the addition, twice. The host isn't told that
/// it was accepted.
#[tokio::test]
async fn test_new_contact_ask_names_the_time_of_the_addition() {
    let w = World::new();
    let (mut shop, _seller) = both(&w).await;
    shop.keep_peer(&w.alice_id()).await.unwrap();
    let at = shop.app().highest_service_time();
    assert!(at.is_some());
    assert_eq!(windows(&shop, &w.alice_id()).await, [(at, at)]);
    assert_gone(&w, &mut shop).await;
}

/// Contacts added one by one, since the Dispatch refused the batch that held them all, are each
/// asked with the time of their own addition.
#[tokio::test]
async fn test_new_contacts_added_one_by_one_are_asked_with_their_own_time() {
    let w = World::new();
    let (mut shop, _seller) = both(&w).await;
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    let mut carols = w.join(&w.carol, "seller", scopes).await;
    carols.app_mut().keep_peer(&w.bob_id()).await.unwrap();
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: ErrorCode::QuotaExceeded,
        current: serde_json::Value::Null,
    });
    let from = w.clock.now_ms();
    // One turn holds four of them.
    let mut contacts = vec![w.alice_id()];
    contacts.extend((0..3).map(|n| nobody(&w, &format!("between{n}"))));
    contacts.push(w.carol_id());
    let mut call = PeersCall::keep(&contacts);
    while !call.is_done() {
        w.clock.advance_ms(1_000);
        let added = shop.peers_turn(&mut call).await.unwrap();
        assert!(added.iter().all(|one| one.answer.is_ok()));
    }
    // The batch went after one second, alice with the next three after two, and carol after three.
    for (contact, after) in [(&contacts[0], 2_000), (&contacts[4], 3_000)] {
        let at = Some(from + after);
        assert_eq!(windows(&shop, contact).await, [(at, at)]);
    }
}

/// A Dispatch that takes a second over each write.
struct Slow {
    inner: Arc<dyn Transport>,
    clock: Arc<TestClock>,
}

impl Transport for Slow {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        if request.path_and_query.contains("/ops") {
            self.clock.advance_ms(1_000);
        }
        self.inner.send(request)
    }
}

/// Sixteen contacts, in two batches sent at the same time, with alice in the first and carol in the
/// second.
fn two_batches(w: &World) -> Vec<[u8; 32]> {
    let mut contacts: Vec<_> = (0..14).map(|n| nobody(w, &format!("beside{n}"))).collect();
    contacts.insert(0, w.alice_id());
    contacts.push(w.carol_id());
    contacts
}

/// Bob's app, and those of alice and carol, which keep bob.
async fn three(w: &World, kept: Arc<dyn StateStore>) -> (Paykit, Paykit, Paykit) {
    let mut seller = seller(w).await;
    seller.app_mut().keep_peer(&w.bob_id()).await.unwrap();
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    let mut carols = w.join(&w.carol, "seller", scopes).await;
    carols.app_mut().keep_peer(&w.bob_id()).await.unwrap();
    (contacts_shop(w, kept).await, seller, carols)
}

/// Each contact is asked with the service time of the answer to its own addition, not of another
/// one that came by then.
#[tokio::test]
async fn test_new_contacts_added_at_the_same_time_are_asked_with_their_own_time() {
    let w = World::new();
    let (mut shop, _seller, _carols) = three(&w, store()).await;
    let slow = Slow {
        inner: w.bob.dispatch().transport(),
        clock: Arc::clone(&w.clock),
    };
    w.router.add(BOB_ORIGIN, Arc::new(slow));
    let from = w.clock.now_ms();
    let mut call = PeersCall::keep(&two_batches(&w));
    let added = shop.peers_turn(&mut call).await.unwrap();
    assert!(added.iter().all(|one| one.answer.is_ok()));
    for (contact, after) in [(w.alice_id(), 1_000), (w.carol_id(), 2_000)] {
        let at = Some(from + after);
        assert_eq!(windows(&shop, &contact).await, [(at, at)]);
    }
}

/// A contact whose check whether it may be asked fails, or whose ask the store doesn't take, keeps no
/// other from being asked.
#[tokio::test]
async fn test_new_contacts_are_asked_though_the_store_fails_for_one() {
    let checked = |store: &FaultStore, after| store.fail_get(b"p/paykit/lr", after);
    let queued = |store: &FaultStore, times| store.refuse_puts_as_too_large_times(b"out/", times);
    type Failure<'a> = &'a dyn Fn(&FaultStore);
    let cases: [(&str, Failure<'_>, [usize; 2]); 4] = [
        ("the first check", &|store| checked(store, 0), [0, 1]),
        ("the last check", &|store| checked(store, 15), [1, 0]),
        ("the commit", &|store| queued(store, 1), [1, 1]),
        (
            "the commit and the first ask",
            &|store| queued(store, 2),
            [0, 1],
        ),
    ];
    for (case, fail, asks) in cases {
        let w = World::new();
        let faulty = Arc::new(FaultStore::new(store(), StoreFault::None));
        let (mut shop, _seller, _carols) = three(&w, faulty.clone()).await;
        fail(&faulty);
        let mut call = PeersCall::keep(&two_batches(&w));
        let added = shop.peers_turn(&mut call).await.unwrap();
        assert!(added.iter().all(|one| one.answer.is_ok()), "{case}");
        assert!(!faulty.withdraw_failing_get(), "{case}: made in the turn");
        for (contact, asks) in [w.alice_id(), w.carol_id()].iter().zip(asks) {
            assert_eq!(windows(&shop, contact).await.len(), asks, "{case}");
        }
    }
}

/// An addition without an answer sends no ask, whether it didn't reach the own Dispatch or only
/// its answer was lost. The call that learns it was applied sends it, with the time it learned
/// that, in the same load only.
#[tokio::test]
async fn test_new_contact_ask_waits_for_the_answer_to_the_addition() {
    for (applied, reload) in [(false, false), (false, true), (true, false), (true, true)] {
        let w = World::new();
        let mut seller = seller(&w).await;
        seller.app_mut().keep_peer(&w.bob_id()).await.unwrap();
        let kept = store();
        let mut shop = contacts_shop(&w, Arc::clone(&kept)).await;
        if applied {
            w.bob.dispatch().fail_next(Fault::LoseAnswer {
                path: "/ops".into(),
            });
        } else {
            w.router.remove(BOB_ORIGIN);
        }
        shop.keep_peer(&w.alice_id()).await.unwrap_err();
        assert!(windows(&shop, &w.alice_id()).await.is_empty());
        assert_eq!(queued(&shop).await, [""; 0]);
        if reload {
            let app_id = shop.app_id();
            drop(shop);
            let clock = Arc::clone(&w.clock);
            shop = w.load_on_clock(&w.bob, kept, app_id, clock).await;
        }
        w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
        w.clock.advance_ms(1_000);
        shop.receive(None).await.unwrap();
        shop.flush().await.unwrap();
        assert!(shop.app().admits(&w.alice_id()).await.unwrap());
        let at = Some(w.clock.now_ms());
        let asks = windows(&shop, &w.alice_id()).await;
        let expected = if reload { vec![] } else { vec![(at, at)] };
        assert_eq!(asks, expected, "applied: {applied}, reload: {reload}");
        assert_eq!(queued(&shop).await, [""; 0]);
    }
}

/// A contact whose servers don't answer, or whose Dispatch refuses the ask, is added all the
/// same. It is asked once, and nothing is told, kept or tried again.
#[tokio::test]
async fn test_new_contact_ask_is_tried_once() {
    let refusal = |code| Fault::Error {
        path: "/inbox".into(),
        code,
        current: serde_json::Value::Null,
    };
    for fault in [
        Fault::Unanswered {
            path: "/inbox".into(),
            after: 0,
        },
        refusal(ErrorCode::NotAdmitted),
        refusal(ErrorCode::Unavailable),
        refusal(ErrorCode::PermissionMissing),
    ] {
        let w = World::new();
        let (mut shop, _seller) = both(&w).await;
        w.alice.dispatch().fail_next(fault);
        let from = w.router.log().len();
        shop.keep_peer(&w.alice_id()).await.unwrap();
        assert_eq!(asked(&w, from, "/inbox"), 1);
        assert_gone(&w, &mut shop).await;
    }
}

/// The one work due at `shop`, for an ask, and the answer to the request that brings the ask to
/// its contact's inbox.
async fn tried(w: &World, shop: &mut Paykit) -> (PeerWork, StepAnswer) {
    let from = w.router.log().len();
    let (work, mut answer) = (due(shop), None);
    while asked(w, from, "/inbox") == 0 {
        let ask = shop.peer_step(&work, answer).await.unwrap().unwrap();
        answer = Some(ask.ask().await);
    }
    (work, answer.unwrap())
}

/// The host isn't told of an accepted ask either while another message, queued during its try,
/// waits for the contact, or once the app was loaded again.
#[tokio::test]
async fn test_new_contact_ask_accepted_beside_another_message_is_not_told() {
    for reload in [false, true] {
        let w = World::new();
        let mut seller = seller(&w).await;
        seller.app_mut().keep_peer(&w.bob_id()).await.unwrap();
        let kept = store();
        let mut shop = contacts_shop(&w, Arc::clone(&kept)).await;
        shop.send_apart(true);
        shop.keep_peer(&w.alice_id()).await.unwrap();
        let (work, answer) = tried(&w, &mut shop).await;
        let request = queue(&w, &mut shop, w.alice_id(), "1").await;
        let next = shop.peer_step(&work, Some(answer)).await.unwrap();
        assert!(next.is_some());
        assert_eq!(windows(&shop, &w.alice_id()).await.len(), 1);
        if reload {
            let app_id = shop.app_id();
            drop((next, shop));
            shop = w
                .load_on_clock(&w.bob, kept, app_id, Arc::clone(&w.clock))
                .await;
            shop.send_apart(true);
        }
        let read = shop.receive(None).await.unwrap().report;
        assert!(!tell_an_end(&read.events), "{:?}", read.events);
        assert!(shop.app().delivery(&request).await.unwrap().is_some());
    }
}

/// Nor does the host hear of it through the read a payment makes, when a step fails after the
/// receive forgot the accepted ask: the rest of what that read brought is told.
#[tokio::test]
async fn test_new_contact_ask_accepted_before_a_payment_whose_read_fails_is_not_told() {
    let w = World::new();
    let mut seller = seller(&w).await;
    seller.app_mut().keep_peer(&w.bob_id()).await.unwrap();
    let scopes = AppScopes::new().request().manage_contacts();
    let mut carol = w.join(&w.carol, "shop", scopes.build().unwrap()).await;
    carol.app_mut().keep_peer(&w.bob_id()).await.unwrap();
    let store = Arc::new(FaultStore::new(store(), StoreFault::None));
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    let config = PaykitConfig::default();
    let mut wallet = w
        .join_with(&w.bob, "wallet", scopes, config, store.clone())
        .await;
    wallet.app_mut().keep_peer(&w.alice_id()).await.unwrap();
    let request = request_from(&mut seller, w.bob_id(), draft("1", w.clock.now_ms())).await;
    assert_eq!(received(&mut wallet).await.len(), 1);
    // Alice's cancellation waits for her to be looked up, and carol accepts the ask meanwhile.
    wallet.send_apart(true);
    w.clock.advance_ms(DOC_CACHE_MS);
    let sale = seller.payee_activity().await.unwrap()[0].record;
    seller.cancel_sent_request(&sale, None).await.unwrap();
    let read = wallet.receive(None).await.unwrap().report;
    assert_eq!(read.senders_awaited, 1);
    wallet.keep_peer(&w.carol_id()).await.unwrap();
    let mut due = wallet.work_due().into_iter();
    let to_carol = due.find(|work| work.contact() == w.carol_id()).unwrap();
    finish(&mut wallet, &to_carol, None).await;
    assert_eq!(windows(&wallet, &w.carol_id()).await.len(), 1);
    let namespace = client_namespace(&wallet.app_id());
    let noted = || store.scan(&namespace, b"p/paykit/qs/", None, 10).unwrap();
    assert_eq!(noted().len(), 1);
    // The payment's read forgets the ask, and the store then fails the next step.
    store.fail_scan(b"p/paykit/ha/", 0);
    let paid = wallet.pay_request(&request, PayOptions::default()).await;
    let error = paid.outcome.unwrap_err();
    let failed = matches!(
        error,
        PaykitError::Client(AppError::Store(StoreError::Unavailable))
    );
    assert!(failed, "{error:?}");
    assert!(noted().is_empty());
    let events = wallet.receive(None).await.unwrap().report.events;
    let cancelled = |event: &AppEvent| {
        matches!(event, AppEvent::MessageReceived { kind, .. }
            if kind == Kind::PaymentRequestCancellation.as_str())
    };
    assert!(events.iter().any(cancelled), "{events:?}");
    assert!(!tell_an_end(&events), "{events:?}");
}

/// Looking the contact up for a message of theirs is no try of the ask, which goes meanwhile.
#[tokio::test]
async fn test_new_contact_ask_goes_while_its_contact_is_looked_up() {
    let w = World::new();
    let mut seller = seller(&w).await;
    seller.app_mut().keep_peer(&w.bob_id()).await.unwrap();
    let scopes = AppScopes::new().pay().manage_contacts();
    let mut wallet = w.join(&w.bob, "wallet", scopes.build().unwrap()).await;
    wallet.send_apart(true);
    wallet.keep_peer(&w.alice_id()).await.unwrap();
    w.clock.advance_ms(DOC_CACHE_MS);
    let request = draft("1", w.clock.now_ms());
    seller.send_request(w.bob_id(), request).await.unwrap();
    let read = wallet.receive(None).await.unwrap().report;
    assert_eq!(read.senders_awaited, 1);
    let (looked_up, sent): (Vec<_>, Vec<_>) =
        wallet.work_due().into_iter().partition(PeerWork::looks_up);
    assert_eq!((looked_up.len(), sent.len()), (1, 1));
    let look_up = wallet
        .peer_step(&looked_up[0], None)
        .await
        .unwrap()
        .unwrap();
    finish(&mut wallet, &sent[0], None).await;
    assert_eq!(windows(&wallet, &w.alice_id()).await.len(), 1);
    finish(&mut wallet, &looked_up[0], Some(look_up.ask().await)).await;
    assert_eq!(queued(&wallet).await, [""; 0]);
}

/// An ask whose request went out had its one try, also when the host drops the answer.
#[tokio::test]
async fn test_new_contact_ask_whose_answer_is_dropped_is_not_tried_again() {
    let w = World::new();
    let (mut shop, _seller) = both(&w).await;
    shop.send_apart(true);
    shop.keep_peer(&w.alice_id()).await.unwrap();
    let from = w.router.log().len();
    drop(tried(&w, &mut shop).await);
    shop.send_now().await.unwrap();
    assert_eq!(asked(&w, from, "/inbox"), 1);
    assert_gone(&w, &mut shop).await;
}

/// A contact that can't be found costs one look-up.
#[tokio::test]
async fn test_new_contact_without_a_server_is_looked_up_once() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let away = nobody(&w, "away");
    shop.keep_peer(&away).await.unwrap();
    assert!(shop.app().admits(&away).await.unwrap());
    assert_eq!(w.homeserver.identity_reads(&away), 1);
    assert_gone(&w, &mut shop).await;
    assert_eq!(w.homeserver.identity_reads(&away), 1);
}

/// An app that is closed before the ask went sends none, and neither does one restored from a
/// backup made before it went. Both drop it.
#[tokio::test]
async fn test_new_contact_ask_does_not_outlive_its_load() {
    for restored in [false, true] {
        let w = World::new();
        let _seller = both(&w).await;
        let kept = store();
        let scopes = AppScopes::new().request().manage_contacts();
        let scopes = scopes.build().unwrap();
        let config = PaykitConfig::default();
        let mut shop = w
            .join_with(&w.bob, "second", scopes, config, Arc::clone(&kept))
            .await;
        shop.send_apart(true);
        shop.keep_peer(&w.alice_id()).await.unwrap();
        assert_eq!(queued(&shop).await, ["paykit.resend_request"]);
        let backup = Box::pin(shop.backup()).await.unwrap();
        let app_id = shop.app_id();
        drop(shop);
        let mut shop = if restored {
            restore(&w, &backup).await
        } else {
            let clock = Arc::clone(&w.clock);
            w.load_on_clock(&w.bob, kept, app_id, clock).await
        };
        shop.flush().await.unwrap();
        assert!(windows(&shop, &w.alice_id()).await.is_empty());
        for _ in 0..3 {
            let summary = shop.receive(None).await.unwrap();
            let (read, held) = (summary.report, summary.held_messages);
            assert!(!tell_an_end(&read.events), "{:?}", read.events);
            assert_eq!((held.withdrawn, held.still_held), (0, Some(0)));
        }
        assert_gone(&w, &mut shop).await;
        assert!(windows(&shop, &w.alice_id()).await.is_empty());
    }
}

async fn restore(w: &World, backup: &PaykitBackup) -> Paykit {
    let env = w.env(&w.bob, store());
    let config = PaykitConfig::default();
    let app = Paykit::restore(env, config, backup, w.rail.clone(), w.timer());
    app.await.unwrap()
}

/// A contact another own app added is not asked by this one.
#[tokio::test]
async fn test_new_contact_of_another_own_app_is_not_asked() {
    let w = World::new();
    let (mut shop, _seller) = both(&w).await;
    let scopes = AppScopes::new().manage_contacts().build().unwrap();
    let mut other = w.join(&w.bob, "other", scopes).await;
    other.keep_peer(&w.alice_id()).await.unwrap();
    assert_eq!(windows(&other, &w.alice_id()).await.len(), 1);
    shop.receive(None).await.unwrap();
    shop.flush().await.unwrap();
    assert!(shop.app().admits(&w.alice_id()).await.unwrap());
    assert!(windows(&shop, &w.alice_id()).await.is_empty());
}

/// A contact the user blocked is kept as a peer and not asked, now or after the unblock.
#[tokio::test]
async fn test_new_contact_that_is_blocked_is_not_asked() {
    let w = World::new();
    let (mut shop, _seller) = both(&w).await;
    shop.send_apart(true);
    shop.block(&w.alice_id()).await.unwrap();
    shop.keep_peer(&w.alice_id()).await.unwrap();
    assert_eq!(queued(&shop).await, [""; 0]);
    shop.unblock(&w.alice_id()).await.unwrap();
    shop.flush().await.unwrap();
    shop.send_now().await.unwrap();
    assert!(windows(&shop, &w.alice_id()).await.is_empty());
}

/// Whatever else waits for the contact goes before the ask, which goes after it: a message a
/// call sends, also one that came while the contact was looked up for the ask, one a flush sends,
/// and one that was put off to the next flush.
#[tokio::test]
async fn test_new_contact_ask_goes_after_every_other_message() {
    let mut went = Vec::new();
    let ways = ["sent", "sent meanwhile", "flushed", "put off"];
    for way in ways {
        let w = World::new();
        let mut seller = seller(&w).await;
        seller.app_mut().keep_peer(&w.bob_id()).await.unwrap();
        let store = Arc::new(FaultStore::new(store(), StoreFault::None));
        let mut shop = contacts_shop(&w, store.clone()).await;
        shop.send_apart(true);
        shop.keep_peer(&w.alice_id()).await.unwrap();
        let work = due(&shop);
        let mut ask = None;
        if way == "sent meanwhile" {
            ask = shop.peer_step(&work, None).await.unwrap();
            assert!(ask.is_some());
        }
        if way == "flushed" {
            let list = share(w.alice_id(), "lno1first");
            shop.queue_list(list).await.unwrap();
            shop.flush().await.unwrap();
        } else {
            queue(&w, &mut shop, w.alice_id(), "1").await;
        }
        if let Some(ask) = ask {
            finish(&mut shop, &work, Some(ask.ask().await)).await;
        }
        if way == "put off" {
            // The step has a later service time to keep than the call.
            w.clock.advance_ms(1_000);
            let another = nobody(&w, "another");
            shop.app_mut().allow_connect(&another).await.unwrap();
            store.fail_put_once(b"p/paykit/sv");
            assert!(shop.peer_step(&work, None).await.is_err());
            shop.send_now().await.unwrap();
            shop.flush().await.unwrap();
        }
        shop.send_now().await.unwrap();
        assert_eq!(queued(&shop).await, [""; 0], "{way}");
        let read = seller.receive(None).await.unwrap().report;
        let kinds = read.events.into_iter().filter_map(|event| match event {
            AppEvent::MessageReceived { kind, .. } => Some(kind),
            _ => None,
        });
        went.push((way, kinds.collect::<Vec<_>>()));
    }
    let expected = ways.map(|way| {
        let first = match way {
            "flushed" => "paykit.private_payment_list",
            _ => "paykit.payment_request",
        };
        (way, vec![first.into(), "paykit.resend_request".into()])
    });
    assert_eq!(went, expected);
}

/// While the ask waits for its contact's server, a host has no message to wait for, and a flush
/// moves the cursor.
#[tokio::test]
async fn test_new_contact_ask_is_waited_for_by_nothing() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    shop.send_apart(true);
    shop.keep_peer(&nobody(&w, "away")).await.unwrap();
    let work = due(&shop);
    let ask = shop.peer_step(&work, None).await.unwrap();
    assert!(ask.is_some());
    assert!(shop.messages_to_send().is_empty());
    shop.app_mut().flush_cursor().await.unwrap();
    let another = nobody(&w, "another");
    shop.app_mut().allow_connect(&another).await.unwrap();
    shop.receive(None).await.unwrap();
    let from = w.router.log().len();
    shop.flush().await.unwrap();
    assert_eq!(asked(&w, from, &format!("POST {BOB_ORIGIN}")), 1);
}

/// While a message to a new contact whose servers don't answer is still being tried, the ask to
/// another new contact goes. The one to the first waits for that message.
#[tokio::test]
async fn test_new_contact_ask_goes_beside_a_message_to_one_that_does_not_answer() {
    let w = World::new();
    let (mut shop, mut seller) = both(&w).await;
    shop.send_apart(true);
    let away = nobody(&w, "away");
    shop.keep_peer(&away).await.unwrap();
    let message = queue(&w, &mut shop, away, "1").await;
    let work = due(&shop);
    let unanswered = shop.peer_step(&work, None).await.unwrap();
    assert!(unanswered.is_some());

    shop.keep_peer(&w.alice_id()).await.unwrap();
    let work = due(&shop);
    assert_eq!(work.contact(), w.alice_id());
    finish(&mut shop, &work, None).await;
    let still: Vec<_> = shop.messages_to_send().into_iter().collect();
    assert_eq!(still, [message]);
    let read = seller.receive(None).await.unwrap().report;
    let asked = read.events.iter().any(|event| {
        matches!(event, AppEvent::MessageReceived { kind, .. } if kind == Kind::ResendRequest.as_str())
    });
    assert!(asked, "{:?}", read.events);
}

/// Contacts whose servers don't answer, more than are asked at once, leave a place for a
/// message to somebody else, and all of them end.
#[tokio::test]
async fn test_new_contacts_added_at_once_hold_up_no_other() {
    let w = World::new();
    let (mut shop, mut seller) = both(&w).await;
    shop.send_apart(true);
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::Unavailable,
        current: serde_json::Value::Null,
    });
    let request = queue(&w, &mut shop, w.alice_id(), "1").await;
    shop.send_now().await.unwrap();
    let away: Vec<_> = (0..40).map(|n| nobody(&w, &format!("away{n}"))).collect();
    let mut open = Vec::new();
    for contact in &away {
        shop.keep_peer(contact).await.unwrap();
        for work in shop.work_due() {
            let ask = shop.peer_step(&work, None).await.unwrap();
            open.extend(ask.map(|ask| (work, ask)));
        }
    }
    // The flush's new try of the request needs a free place while the asks wait for answers.
    assert!(!open.is_empty());
    shop.flush().await.unwrap();
    loop {
        let ready = shop.work_due();
        if ready.is_empty() {
            break;
        }
        for work in ready {
            if work.contact() == w.alice_id() {
                finish(&mut shop, &work, None).await;
            } else {
                let ask = shop.peer_step(&work, None).await.unwrap();
                open.extend(ask.map(|ask| (work, ask)));
            }
        }
    }
    assert_eq!(received(&mut seller).await, [request]);

    while let Some((work, ask)) = open.pop() {
        finish(&mut shop, &work, Some(ask.ask().await)).await;
        for work in shop.work_due() {
            let ask = shop.peer_step(&work, None).await.unwrap();
            open.extend(ask.map(|ask| (work, ask)));
        }
    }
    assert_eq!(queued(&shop).await, [""; 0]);
    for contact in &away {
        assert_eq!(w.homeserver.identity_reads(contact), 1);
    }
}

/// With a copy of the lists that is old, they are read once more, and the ask goes.
#[tokio::test]
async fn test_new_contact_is_asked_with_an_old_copy_of_the_lists() {
    let w = World::new();
    let (mut shop, _seller) = both(&w).await;
    w.clock.advance_ms(LISTS_REFRESH_MS);
    let from = w.router.log().len();
    shop.keep_peer(&w.alice_id()).await.unwrap();
    assert_eq!(asked(&w, from, "/allow"), 1);
    assert_eq!(windows(&shop, &w.alice_id()).await.len(), 1);
}
