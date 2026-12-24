//! A payment run in turns (`Paykit::payee_turn`): the payee's servers are asked between them,
//! and the turn judges what it finds then (Paykit spec 4, 7.2, 14; Dispatch spec 4.3).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::FutureExt;
use paykit_sdk::{
    PayOptions, PayOutcome, PayResult, PayeeAsk, PayeeLookUp, PayeeTurn, Paykit, PaykitConfig,
    PaymentMode, Refusal, RequestRef,
};
use pubky_dispatch_client::app::{HomeserverReader, UserConfirmed, DOC_CACHE_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::records::IDENTITY_PATH;
use tokio::sync::Semaphore;

use crate::common::{draft, request_from, store, World, ALICE_ORIGIN, BOB_ORIGIN, HOUR_MS};
use crate::final_check::{equivocate, paid_once, publish_newer, shop_removed};
use crate::public::{one_endpoint, public_to_bob, publish};

/// Bob's Homeserver and Dispatch as alice's wallet reaches them, noting what they are asked
/// for, and whether a turn of the wallet asked.
struct Servers {
    w: Arc<World>,
    in_turn: AtomicBool,
    asked: Mutex<Vec<(bool, String)>>,
    /// Every request of the wallet, to whom and for what.
    sent: Mutex<Vec<String>>,
    /// Alice's Dispatch fails.
    own_fails: AtomicBool,
    homeserver_fails: AtomicBool,
    dispatch_fails: AtomicBool,
    /// Each request to bob takes a permit before it is answered.
    gate: Semaphore,
}

impl Servers {
    async fn answers(&self, what: String) {
        let in_turn = self.in_turn.load(Ordering::SeqCst);
        self.asked.lock().unwrap().push((in_turn, what));
        if let Ok(permit) = self.gate.acquire().await {
            permit.forget();
        }
    }

    fn note(&self, whom: &str, method: &str, path: &str) {
        let path = path.split('?').next().unwrap_or_default();
        let last = path.rsplit('/').next().unwrap_or_default();
        // A key of 32 bytes differs from one identity to the next.
        let last = if last.len() == 43 { "a key" } else { last };
        let what = format!("{whom} {method} {last}");
        self.sent.lock().unwrap().push(what);
    }

    /// What the wallet sent since the last call, sorted.
    fn sent(&self) -> Vec<String> {
        let mut sent = std::mem::take(&mut *self.sent.lock().unwrap());
        sent.sort();
        sent
    }

    /// What was asked of bob since the last call, none of it by a turn.
    fn asked(&self) -> Vec<String> {
        let asked = std::mem::take(&mut *self.asked.lock().unwrap());
        assert!(asked.iter().all(|(in_turn, _)| !in_turn), "{asked:?}");
        asked.into_iter().map(|(_, what)| what).collect()
    }
}

struct Homeservers(Arc<Servers>);

impl HomeserverReader for Homeservers {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(async move {
            let servers = &self.0;
            let of_bob = identity == servers.w.bob_id();
            servers.note(if of_bob { "bob" } else { "alice" }, "read", &path);
            if of_bob {
                servers.answers(path.clone()).await;
                if servers.homeserver_fails.load(Ordering::SeqCst) {
                    return Err(TransportError::Connect("unreachable".into()));
                }
            }
            servers.w.homeserver.get(identity, path).await
        })
    }
}

struct Dispatches(Arc<Servers>);

impl Transport for Dispatches {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let servers = &self.0;
            servers.note(&request.origin, &request.method, &request.path_and_query);
            let mut fails = &servers.own_fails;
            if request.origin == BOB_ORIGIN {
                if request.method == "GET" {
                    servers.answers("dispatch".into()).await;
                }
                fails = &servers.dispatch_fails;
            } else {
                assert_eq!(request.origin, ALICE_ORIGIN);
            }
            if fails.load(Ordering::SeqCst) {
                return Err(TransportError::Connect("unreachable".into()));
            }
            servers.w.router.send(request).await
        })
    }
}

/// Alice's wallet, whose copy of bob's `identity.json` is more than 10 minutes old, with a
/// request of his shop, which has a public endpoint too.
struct Payer {
    w: Arc<World>,
    servers: Arc<Servers>,
    store: Arc<dyn StateStore>,
    wallet: Paykit,
    request: RequestRef,
}

impl Payer {
    /// One whose host makes the requests of its look-ups and sends itself.
    async fn new() -> Self {
        let mut p = Self::holding_the_wallet().await;
        p.wallet.send_apart();
        p
    }

    /// One whose host leaves them to the calls.
    async fn holding_the_wallet() -> Self {
        let w = Arc::new(World::new());
        let store = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&store)).await;
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let now = w.clock.now_ms();
        let tips = one_endpoint("btc-lightning-bolt12", "lno1tips");
        publish(&w, tips, Some(now + 24 * HOUR_MS));
        let request = request_from(&mut shop, w.alice_id(), draft("1", now)).await;
        wallet.receive(None).await.unwrap();
        let app_id = wallet.app_id();
        drop(wallet);
        w.clock.advance_ms(DOC_CACHE_MS);
        let servers = Arc::new(Servers {
            w: Arc::clone(&w),
            in_turn: AtomicBool::new(false),
            asked: Mutex::default(),
            sent: Mutex::default(),
            own_fails: AtomicBool::new(false),
            homeserver_fails: AtomicBool::new(false),
            dispatch_fails: AtomicBool::new(false),
            gate: Semaphore::new(Semaphore::MAX_PERMITS),
        });
        let wallet = load(&w, &servers, &store, app_id).await;
        Self {
            w,
            servers,
            store,
            wallet,
            request,
        }
    }

    /// The wallet closed and loaded again from its store.
    async fn load_anew(self) -> Self {
        let app_id = self.wallet.app_id();
        drop(self.wallet);
        let mut wallet = load(&self.w, &self.servers, &self.store, app_id).await;
        wallet.send_apart();
        Self { wallet, ..self }
    }

    /// The next turn of the payment of the request.
    async fn turn(&mut self, look_up: PayeeLookUp) -> PayeeTurn<PayResult> {
        let request = self.request.clone();
        self.servers.in_turn.store(true, Ordering::SeqCst);
        let paying = self.wallet.payee_turn(look_up, move |app| {
            Box::pin(async move { app.pay_request(&request, PayOptions::default()).await })
        });
        let turn = paying.await;
        self.servers.in_turn.store(false, Ordering::SeqCst);
        turn
    }

    /// The next turn of a payment to bob's public endpoint, which the user also makes when his
    /// Dispatch can't confirm the copy.
    async fn public_turn(&mut self, look_up: PayeeLookUp) -> PayeeTurn<PayResult> {
        let options = PayOptions::default()
            .with_mode(PaymentMode::Public(UserConfirmed::new()))
            .with_unconfirmed_identity_confirmed(UserConfirmed::new());
        let payment = public_to_bob(&self.w).with_options(options);
        self.servers.in_turn.store(true, Ordering::SeqCst);
        let paying = self.wallet.payee_turn(look_up, move |app| {
            Box::pin(async move { app.pay_without_request(payment).await })
        });
        let turn = paying.await;
        self.servers.in_turn.store(false, Ordering::SeqCst);
        turn
    }

    /// What the first turn of the payment of the request asks for.
    async fn first_ask(&mut self) -> PayeeAsk {
        asking(self.turn(PayeeLookUp::default()).await)
    }

    async fn unpaid(&mut self) {
        assert!(self.w.rail.all_executions().is_empty());
        assert!(self.wallet.payments().await.unwrap().is_empty());
    }
}

async fn load(
    w: &World,
    servers: &Arc<Servers>,
    store: &Arc<dyn StateStore>,
    app_id: [u8; 16],
) -> Paykit {
    let mut env = w.env(&w.alice, Arc::clone(store));
    env.homeserver = Arc::new(Homeservers(Arc::clone(servers)));
    env.transport = Arc::new(Dispatches(Arc::clone(servers)));
    let rail = Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>;
    let config = PaykitConfig::default();
    Paykit::load(env, config, app_id, rail, w.timer())
        .await
        .unwrap()
}

fn asking(turn: PayeeTurn<PayResult>) -> PayeeAsk {
    match turn {
        PayeeTurn::Ask(ask) => ask,
        PayeeTurn::Done(paid) => panic!("the turn asked for nothing: {:?}", paid.outcome),
    }
}

fn done(turn: PayeeTurn<PayResult>) -> paykit_sdk::Result<PayOutcome> {
    match turn {
        PayeeTurn::Ask(_) => panic!("the turn asks again"),
        PayeeTurn::Done(paid) => paid.outcome,
    }
}

#[tokio::test]
async fn test_payee_turns_ask_between_them_and_pay_in_the_last() {
    let mut p = Payer::new().await;
    let ask = p.first_ask().await;
    // The turn asked for nothing and wrote nothing.
    assert!(p.servers.asked().is_empty());
    p.unpaid().await;
    let paid = done({
        let look_up = ask.ask().await;
        p.turn(look_up).await
    });
    paid_once(&p.w, &paid);
    // The request's endpoint doesn't wait for bob's Dispatch.
    assert_eq!(p.servers.asked(), [IDENTITY_PATH]);
}

#[tokio::test]
async fn test_payee_turns_dropped_ask_leaves_nothing() {
    let mut p = Payer::new().await;
    drop(p.first_ask().await);
    p.unpaid().await;
    assert!(p.servers.asked().is_empty());
    // The same payment made later begins with a look-up of its own.
    let look_up = p.first_ask().await.ask().await;
    let paid = done(p.turn(look_up).await);
    paid_once(&p.w, &paid);
}

#[tokio::test]
async fn test_payee_turns_dispatch_and_records_are_asked_at_once() {
    let mut p = Payer::new().await;
    let look_up = asking(p.public_turn(PayeeLookUp::default()).await)
        .ask()
        .await;
    assert_eq!(p.servers.asked(), [IDENTITY_PATH]);
    let ask = asking(p.public_turn(look_up).await);
    let permits = p.servers.gate.available_permits();
    p.servers.gate.forget_permits(permits);
    let mut asking = Box::pin(ask.ask());
    assert!((&mut asking).now_or_never().is_none());
    // Neither has answered, and both were asked.
    let asked = p.servers.asked();
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked.contains(&"dispatch".to_owned()), "{asked:?}");
    p.servers.gate.add_permits(permits);
    let look_up = asking.await;
    let paid = done(p.public_turn(look_up).await);
    paid_once(&p.w, &paid);
}

#[tokio::test]
async fn test_payee_turns_look_up_of_an_earlier_load_begins_anew() {
    let mut p = Payer::new().await;
    let look_up = p.first_ask().await.ask().await;
    assert_eq!(p.servers.asked(), [IDENTITY_PATH]);
    let mut p = p.load_anew().await;
    let look_up = asking(p.turn(look_up).await).ask().await;
    assert_eq!(p.servers.asked(), [IDENTITY_PATH]);
    let paid = done(p.turn(look_up).await);
    paid_once(&p.w, &paid);
}

#[tokio::test]
async fn test_payee_turns_app_removed_after_the_look_up_is_not_paid() {
    let mut p = Payer::new().await;
    let look_up = p.first_ask().await.ask().await;
    // Another call takes the newer document while the answer waits for its turn.
    publish_newer(&p.w, shop_removed(&p.w));
    let bob = p.w.bob_id();
    p.wallet.app_mut().identity_of(&bob, true).await.unwrap();
    let refused = done(p.turn(look_up).await).unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Destination(_))),
        "{refused:?}"
    );
    p.unpaid().await;
}

#[tokio::test]
async fn test_payee_turns_equivocation_after_the_look_up_is_not_paid() {
    let mut p = Payer::new().await;
    let look_up = p.first_ask().await.ask().await;
    equivocate(&p.w);
    let bob = p.w.bob_id();
    assert!(p.wallet.app_mut().identity_of(&bob, true).await.is_err());
    let refused = done(p.turn(look_up).await).unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::IdentityUnavailable(_))),
        "{refused:?}"
    );
    p.unpaid().await;
}

#[tokio::test]
async fn test_payee_turns_late_answer_stops_the_next_payment() {
    let mut p = Payer::new().await;
    let look_up = p.first_ask().await.ask().await;
    // Bob's Dispatch has a newer document, without his shop, which his Homeserver doesn't.
    crate::final_check::change_shop_on_the_dispatch_only(&p.w, shop_removed(&p.w));
    let shown = {
        let request = p.request.clone();
        let options = PayOptions::default();
        p.wallet
            .payee_turn(look_up, move |app| {
                Box::pin(async move { app.request_destination_preview(&request, options).await })
            })
            .await
    };
    assert!(matches!(shown, PayeeTurn::Done(Ok(_))));
    // The host makes the request the preview didn't wait for, and has its answer taken.
    let mut late = p.wallet.take_look_ups();
    assert_eq!(late.len(), 1);
    assert!(p.wallet.take_look_ups().is_empty());
    let late = late.remove(0);
    let _ = late.clone().ask().await;
    p.wallet.look_up_answered(late).await.unwrap();
    p.servers.asked();
    let refused = done(p.turn(PayeeLookUp::default()).await).unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Destination(_))),
        "{refused:?}"
    );
    assert!(p.servers.asked().is_empty());
    p.unpaid().await;
}

#[tokio::test]
async fn test_payee_turns_end_when_the_payee_cannot_be_read() {
    let mut p = Payer::new().await;
    p.servers.homeserver_fails.store(true, Ordering::SeqCst);
    p.servers.dispatch_fails.store(true, Ordering::SeqCst);
    let look_up = p.first_ask().await.ask().await;
    let mut turn = p.turn(look_up).await;
    for _ in 0..2 {
        turn = match turn {
            PayeeTurn::Ask(ask) => {
                let look_up = ask.ask().await;
                p.turn(look_up).await
            }
            told @ PayeeTurn::Done(_) => told,
        };
    }
    let refused = done(turn).unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::IdentityUnavailable(_))),
        "{refused:?}"
    );
    let asked = p.servers.asked();
    let homeserver = asked.iter().filter(|what| *what == IDENTITY_PATH);
    assert_eq!(homeserver.count(), 1, "{asked:?}");
    p.unpaid().await;
}

/// The wallet's first read of its own entry after a load fails, and the next one works: the
/// payment is never made on the old copy of bob's, and no turn asks for a new one.
#[tokio::test]
async fn test_payee_turns_failed_own_entry_never_passes_for_a_fresh_copy() {
    let mut p = Payer::new().await;
    p.servers.own_fails.store(true, Ordering::SeqCst);
    assert!(p.wallet.receive(None).await.is_err());
    let mut turn = p.turn(PayeeLookUp::default()).await;
    p.unpaid().await;
    p.servers.own_fails.store(false, Ordering::SeqCst);
    if let PayeeTurn::Done(told) = turn {
        assert!(told.outcome.is_err());
        turn = p.turn(PayeeLookUp::default()).await;
    }
    let look_up = asking(turn).ask().await;
    assert_eq!(p.servers.asked(), [IDENTITY_PATH]);
    let paid = done(p.turn(look_up).await);
    paid_once(&p.w, &paid);
}

/// The user's confirmation stands for the copy the paying turn acts on, also when it is newer
/// than the one the look-up brought.
#[tokio::test]
async fn test_payee_turns_confirmation_is_for_the_copy_of_the_last_turn() {
    let mut p = Payer::new().await;
    p.servers.dispatch_fails.store(true, Ordering::SeqCst);
    let mut look_up = PayeeLookUp::default();
    for _ in 0..2 {
        look_up = asking(p.public_turn(look_up).await).ask().await;
    }
    publish_newer(&p.w, |body| body.record_max_age = Some(30 * 86_400));
    let bob = p.w.bob_id();
    let newer = p.wallet.app_mut().identity_of(&bob, true).await.unwrap();
    p.servers.asked();
    let mut turn = p.public_turn(look_up).await;
    // The records are read again under the newer document.
    if let PayeeTurn::Ask(ask) = turn {
        let look_up = ask.ask().await;
        turn = p.public_turn(look_up).await;
    }
    paid_once(&p.w, &done(turn));
    let held = p.wallet.app_mut().identity_of(&bob, false).await.unwrap();
    assert_eq!(held.doc.hash(), newer.doc.hash());
}

/// What the wallet asks for in a call: `run` with a copy of bob's `identity.json` just read, or
/// one more than 10 minutes old.
async fn requests_of(aged: bool, run: impl AsyncFnOnce(&mut Payer)) -> Vec<String> {
    let mut p = Payer::holding_the_wallet().await;
    let bob = p.w.bob_id();
    p.wallet.receive(None).await.unwrap();
    p.wallet.app_mut().identity_of(&bob, true).await.unwrap();
    if aged {
        p.w.clock.advance_ms(DOC_CACHE_MS);
    }
    p.servers.sent();
    run(&mut p).await;
    p.servers.sent()
}

/// A call in turns makes the requests of the same call in one, and no other: none is repeated
/// for a turn that ran anew.
#[tokio::test]
async fn test_payee_turns_make_the_requests_of_one_call() {
    for aged in [false, true] {
        let one = requests_of(aged, async |p| {
            let options = PayOptions::default();
            let paid = p.wallet.pay_request(&p.request, options).await.outcome;
            paid_once(&p.w, &paid);
        });
        let turns = requests_of(aged, async |p| {
            let mut turn = p.turn(PayeeLookUp::default()).await;
            while let PayeeTurn::Ask(ask) = turn {
                let look_up = ask.ask().await;
                turn = p.turn(look_up).await;
            }
            paid_once(&p.w, &done(turn));
        });
        assert_eq!(turns.await, one.await, "a request, aged {aged}");

        let one = requests_of(aged, async |p| {
            let paid = p.wallet.pay_without_request(public_to_bob(&p.w)).await;
            paid_once(&p.w, &paid.outcome);
        });
        let turns = requests_of(aged, async |p| {
            let mut turn = p.public_turn(PayeeLookUp::default()).await;
            while let PayeeTurn::Ask(ask) = turn {
                let look_up = ask.ask().await;
                turn = p.public_turn(look_up).await;
            }
            paid_once(&p.w, &done(turn));
        });
        assert_eq!(turns.await, one.await, "a public endpoint, aged {aged}");
    }
}
