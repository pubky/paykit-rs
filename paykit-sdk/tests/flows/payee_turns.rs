//! A payment run in turns (`Paykit::payee_turn`): the payee's servers are asked between them,
//! and the turn judges what it finds then (Paykit spec 4, 7.2, 14; Dispatch spec 4.3).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use paykit_lib::bodies::{ListEndpoint, PrivatePaymentList, RequestDestination};
use paykit_lib::{ListVersion, PaymentEndpointIdentifier, PaymentEndpointPayload};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AllowanceRole, AllowanceStatus, AppScopes, AttemptId, CommitOutcome, HeldForUserReason,
    NotNowReason, PayOptions, PayOutcome, PayResult, PayeeAsk, PayeeLookUp, PayeeTurn, Paykit,
    PaykitConfig, PaymentMode, PeriodPrice, Refusal, RequestRef, SentAllowance, Stage, Timer,
    IDENTITY_GRACE_MS,
};
use pubky_dispatch_client::app::{AppEvent, HomeserverReader, UserConfirmed, DOC_CACHE_MS};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::records::{IdentityDoc, IDENTITY_PATH};
use tokio::sync::Semaphore;

use crate::common::{
    draft, endpoint, list_version, request_from, store, World, ALICE_ORIGIN, BOB_ORIGIN, HOUR_MS,
};
use crate::destinations::list_from;
use crate::final_check::{
    change_shop_on_the_dispatch_only, equivocate, paid_once, publish_newer, shop_removed,
};
use crate::local_state::{lists_of, put, shop_list_at};
use crate::period_payments::{february, january, monthly, subscribed_to};
use crate::public::{one_endpoint, public_to_bob, publish};
use crate::removed_app::remove;
use crate::routed_seams::next_generation;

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
    /// Each request to bob's Dispatch takes a permit of this one too.
    dispatch_gate: Semaphore,
    /// How many more polls the answer of bob's Dispatch takes, as one over a network does.
    dispatch_polls: AtomicUsize,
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
        limit_ms: Option<u64>,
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
            servers.w.homeserver.get(identity, path, limit_ms).await
        })
    }
}

struct Dispatches(Arc<Servers>);

impl Transport for Dispatches {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.0.w.router.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let servers = &self.0;
            servers.note(&request.origin, &request.method, &request.path_and_query);
            let mut fails = &servers.own_fails;
            if request.origin == BOB_ORIGIN {
                if request.method == "GET" {
                    servers.answers("dispatch".into()).await;
                    if let Ok(permit) = servers.dispatch_gate.acquire().await {
                        permit.forget();
                    }
                    for _ in 0..servers.dispatch_polls.load(Ordering::SeqCst) {
                        tokio::task::yield_now().await;
                    }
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

/// The host's timer on the test clock: a sleep ends once everything that needs a few polls had
/// them.
struct PatientTimer(Arc<TestClock>);

impl Timer for PatientTimer {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        let clock = Arc::clone(&self.0);
        Box::pin(async move {
            for _ in 0..64 {
                tokio::task::yield_now().await;
            }
            clock.advance_ms(ms);
        })
    }
}

/// Alice's wallet, whose copy of bob's `identity.json` is more than 10 minutes old, with a
/// request of his shop, which has a public endpoint too.
struct Payer {
    w: Arc<World>,
    servers: Arc<Servers>,
    store: Arc<FaultStore>,
    wallet: Paykit,
    request: RequestRef,
}

impl Payer {
    /// One whose host makes the requests of its look-ups and sends itself.
    async fn new() -> Self {
        let mut p = Self::holding_the_wallet().await;
        p.wallet.send_apart(true);
        p
    }

    /// One whose host leaves them to the calls.
    async fn holding_the_wallet() -> Self {
        Self::of_request(async |w, shop, wallet| {
            let request = request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
            wallet.receive(None).await.unwrap();
            request
        })
        .await
    }

    /// One that received the request just now, by a copy of bob's `identity.json` read for it at
    /// his Homeserver. His Dispatch was asked for nothing.
    async fn just_received() -> Self {
        let mut p = Self::of_request(async |w, shop, _| {
            request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await
        })
        .await;
        p.wallet.receive(None).await.unwrap();
        assert_eq!(p.servers.asked(), [IDENTITY_PATH]);
        p.wallet.send_apart(true);
        p
    }

    /// One subscribed to a monthly request of the shop, once its second Billing Period began.
    async fn subscribed() -> Self {
        let p = Self::of_request(async |w, shop, wallet| {
            subscribed_to(w, shop, wallet, monthly()).await.0
        })
        .await;
        p.w.clock.set_ms(february().starts_at);
        p
    }

    /// One with the request `sent` by the shop. Its calls make the requests themselves.
    async fn of_request(
        sent: impl AsyncFnOnce(&World, &mut Paykit, &mut Paykit) -> RequestRef,
    ) -> Self {
        let w = Arc::new(World::new());
        let store = Arc::new(FaultStore::new(store(), Fault::None));
        let mut wallet = w.wallet_on("wallet", store.clone()).await;
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let now = w.clock.now_ms();
        let tips = one_endpoint("btc-lightning-bolt12", "lno1tips");
        publish(&w, tips, Some(now + 24 * HOUR_MS));
        let request = sent(&w, &mut shop, &mut wallet).await;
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
            dispatch_gate: Semaphore::new(Semaphore::MAX_PERMITS),
            dispatch_polls: AtomicUsize::new(0),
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
        wallet.send_apart(true);
        Self { wallet, ..self }
    }

    /// The next turn of the payment of the request.
    async fn turn(&mut self, look_up: PayeeLookUp) -> PayeeTurn<PayResult> {
        let request = self.request;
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

    /// A payment to bob's public endpoint, in turns or with the wallet held.
    async fn pays_in_public(&mut self, in_turns: bool) -> PayResult {
        let w = Arc::clone(&self.w);
        let paying = calling(&mut self.wallet, in_turns, |app| {
            let payment = public_to_bob(&w);
            Box::pin(async move { app.pay_without_request(payment).await })
        });
        paying.await
    }

    /// What the first turn of the payment of the request asks for.
    async fn first_ask(&mut self) -> PayeeAsk {
        asking(self.turn(PayeeLookUp::default()).await)
    }

    /// The request's destination shown, which doesn't wait for bob's Dispatch.
    async fn previewed(&mut self) {
        let request = self.request;
        let mut look_up = PayeeLookUp::default();
        loop {
            let showing = self.wallet.payee_turn(look_up, move |app| {
                let options = PayOptions::default();
                Box::pin(async move { app.request_destination_preview(&request, options).await })
            });
            look_up = match showing.await {
                PayeeTurn::Ask(ask) => ask.ask().await,
                PayeeTurn::Done(shown) => return drop(shown.unwrap()),
            };
        }
    }

    async fn unpaid(&mut self) {
        assert!(self.w.rail.all_executions().is_empty());
        assert!(self.wallet.payments().await.unwrap().is_empty());
    }
}

async fn load(
    w: &World,
    servers: &Arc<Servers>,
    store: &Arc<FaultStore>,
    app_id: [u8; 16],
) -> Paykit {
    let mut env = w.env(&w.alice, Arc::clone(store) as Arc<dyn StateStore>);
    env.homeserver = Arc::new(Homeservers(Arc::clone(servers)));
    env.transport = Arc::new(Dispatches(Arc::clone(servers)));
    let rail = Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>;
    let config = PaykitConfig::default();
    let timer = Arc::new(PatientTimer(Arc::clone(&w.clock)));
    Paykit::load(env, config, app_id, rail, timer)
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
    change_shop_on_the_dispatch_only(&p.w, shop_removed(&p.w));
    let shown = {
        let request = p.request;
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
    late.ask().await;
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

/// The next turn of a proposal of `wallet` that bob pays under an Allowance: it needs his newest
/// `identity.json`, whatever the copy held.
async fn proposing(
    w: &World,
    wallet: &mut Paykit,
    look_up: PayeeLookUp,
) -> PayeeTurn<paykit_sdk::Result<SentAllowance>> {
    let bob = w.bob_id();
    let turn = wallet.payee_turn(look_up, move |app| {
        let terms = crate::allowances::terms();
        Box::pin(async move {
            app.propose_allowance(bob, AllowanceRole::Allowee, terms)
                .await
        })
    });
    turn.await
}

/// An app of bob's that takes proposals joins.
async fn takes_proposals(w: &World) {
    let takes = AppScopes::new().request().allowance().build().unwrap();
    drop(w.join(&w.bob, "shop", takes).await);
}

/// Alice's wallet with `scopes` on `store`, which holds a fresh copy of bob's `identity.json`. An
/// app of bob's takes the proposals.
async fn proposer(w: &World, scopes: AppScopes, store: Arc<dyn StateStore>) -> Paykit {
    takes_proposals(w).await;
    let scopes = scopes.build().unwrap();
    let config = PaykitConfig::default();
    let mut wallet = w.join_with(&w.alice, "wallet", scopes, config, store).await;
    let bob = w.bob_id();
    wallet.app_mut().invite(&bob).await.unwrap();
    wallet.app_mut().identity_of(&bob, true).await.unwrap();
    wallet
}

/// Whether `turn` ended with the refusal of an app without `paykit_allowance`.
fn lacks_allowance(turn: PayeeTurn<paykit_sdk::Result<SentAllowance>>) -> bool {
    let PayeeTurn::Done(refused) = turn else {
        return false;
    };
    let refused = refused.unwrap_err();
    matches!(refused.refusal(), Some(Refusal::ScopeMissing(scope)) if scope == "paykit_allowance")
}

/// `turn` asks for bob, and the proposal goes on from there to its end: the only one `wallet`
/// holds.
async fn proposes_once(
    w: &World,
    wallet: &mut Paykit,
    turn: PayeeTurn<paykit_sdk::Result<SentAllowance>>,
) {
    let PayeeTurn::Ask(ask) = turn else {
        panic!("the turn asks for bob");
    };
    let sent = proposed(w, wallet, ask.ask().await).await.unwrap();
    let held = wallet.allowances().await.unwrap();
    let [view] = held.entries.as_slice() else {
        panic!("{held:?}");
    };
    assert_eq!(view.record, sent.record);
    assert_eq!(view.status, AllowanceStatus::Proposed);
}

/// A proposal goes by the certificate its own read takes (Dispatch spec 3.2). With a renewal
/// that brings the scope, a wallet restored from an earlier backup looks bob up in that call.
/// One that only hasn't read since has the new scope's records to list first, and looks him up
/// in the next call. With a renewal that takes the scope away, nobody is asked.
#[tokio::test]
async fn test_payee_turns_proposal_goes_by_the_certificate_its_read_takes() {
    use crate::restore_first_read::{renewed_for, restored_wallet};
    let without = || AppScopes::new().pay();
    let with = || AppScopes::new().pay().allowance();

    let w = World::new();
    takes_proposals(&w).await;
    let (mut wallet, _) = restored_wallet(&w, without(), Some(with())).await;
    let turn = proposing(&w, &mut wallet, PayeeLookUp::default()).await;
    proposes_once(&w, &mut wallet, turn).await;

    let w = World::new();
    let mut wallet = proposer(&w, without(), store()).await;
    let turn = proposing(&w, &mut wallet, PayeeLookUp::default()).await;
    assert!(lacks_allowance(turn));
    let held = wallet.app().cert().clone();
    renewed_for(&w, wallet.app_id(), &held, with(), true);
    let turn = proposing(&w, &mut wallet, PayeeLookUp::default()).await;
    let PayeeTurn::Done(Err(waits)) = turn else {
        panic!("the turn ends before the records are listed");
    };
    let unlisted = Some(&Refusal::NotNow(NotNowReason::RecordsNotListed));
    assert_eq!(waits.refusal(), unlisted);
    let turn = proposing(&w, &mut wallet, PayeeLookUp::default()).await;
    proposes_once(&w, &mut wallet, turn).await;

    let w = World::new();
    let (mut wallet, _) = restored_wallet(&w, with(), Some(without())).await;
    let turn = proposing(&w, &mut wallet, PayeeLookUp::default()).await;
    assert!(lacks_allowance(turn));
}

/// Bob is looked up only for a proposal the app may send him, and only after its first read.
#[tokio::test]
async fn test_payee_turns_proposal_looks_up_only_for_an_app_that_may_send_it() {
    let w = World::new();
    let mut wallet = proposer(&w, AppScopes::new().pay(), store()).await;
    let turn = proposing(&w, &mut wallet, PayeeLookUp::default()).await;
    assert!(lacks_allowance(turn));

    let w = World::new();
    let scopes = AppScopes::new().pay().allowance().manage_contacts();
    let mut wallet = proposer(&w, scopes, store()).await;
    wallet.receive(None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let PayeeTurn::Done(refused) = proposing(&w, &mut wallet, PayeeLookUp::default()).await else {
        panic!("the turn asks");
    };
    let refused = refused.unwrap_err();
    let blocked = matches!(
        refused.refusal(),
        Some(Refusal::HeldForUser(
            HeldForUserReason::CounterpartyBlocked(_)
        ))
    );
    assert!(blocked, "{refused:?}");

    // Restored, it asks after its first read, and not while its own Dispatch doesn't answer.
    let w = World::new();
    let mut wallet = proposer(&w, AppScopes::new().pay().allowance(), store()).await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let rail = Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>;
    let env = w.env(&w.alice, store());
    let mut wallet = Paykit::restore(env, PaykitConfig::default(), &backup, rail, w.timer())
        .await
        .unwrap();
    let feed = || {
        w.router
            .log()
            .iter()
            .filter(|m| m.contains("/feed"))
            .count()
    };
    w.router.remove(ALICE_ORIGIN);
    let turn = proposing(&w, &mut wallet, PayeeLookUp::default()).await;
    assert!(matches!(turn, PayeeTurn::Done(Err(_))));
    w.router.add(ALICE_ORIGIN, w.alice.dispatch().transport());
    let read = feed();
    let turn = proposing(&w, &mut wallet, PayeeLookUp::default()).await;
    assert!(matches!(turn, PayeeTurn::Ask(_)));
    assert!(feed() > read);
}

/// The proposal made to its end from `look_up` on, by a host that makes the requests between the
/// turns.
async fn proposed(
    w: &World,
    wallet: &mut Paykit,
    mut look_up: PayeeLookUp,
) -> paykit_sdk::Result<SentAllowance> {
    loop {
        look_up = match proposing(w, wallet, look_up).await {
            PayeeTurn::Ask(ask) => ask.ask().await,
            PayeeTurn::Done(sent) => return sent,
        };
    }
}

/// The store fails as the wallet takes bob's newer `identity.json` between two turns. The call
/// takes the same answer again and asks for it no second time: it goes by the newer document,
/// ends with the failure of a store that goes on failing, and is refused where the answer shows
/// an equivocation. The copy held, though read just before, never covers the answer.
#[tokio::test]
async fn test_payee_turns_call_meets_the_answer_the_store_did_not_take() {
    for (goes_on, equivocates) in [(false, false), (true, false), (false, true)] {
        let case = format!("goes on: {goes_on}, equivocates: {equivocates}");
        let (w, faults) = (World::new(), FaultStore::new(store(), Fault::None));
        let faults = Arc::new(faults);
        let scopes = AppScopes::new().pay().allowance();
        let mut wallet = proposer(&w, scopes, faults.clone()).await;
        let bob = w.bob_id();
        if equivocates {
            let mut other = w.homeserver.identity_doc(&bob).unwrap().body().clone();
            other.record_max_age = Some(30 * 86_400);
            let other = IdentityDoc::sign(w.bob.identity().key(), other).unwrap();
            w.homeserver.publish(&other).unwrap();
        } else {
            publish_newer(&w, |body| body.record_max_age = Some(30 * 86_400));
        }
        let reads = w.homeserver.identity_reads(&bob);
        let PayeeTurn::Ask(ask) = proposing(&w, &mut wallet, PayeeLookUp::default()).await else {
            panic!("the turn asks for nothing, {case}");
        };
        let look_up = ask.ask().await;
        if goes_on {
            faults.refuse_puts_as_too_large(Some(b"ident/"));
        } else {
            faults.fail_put_once(b"ident/");
        }
        let mut told = proposed(&w, &mut wallet, look_up).await;
        assert_eq!(w.homeserver.identity_reads(&bob), reads + 1, "{case}");
        if equivocates {
            let refused = told.unwrap_err();
            let why = refused.refusal();
            assert!(
                matches!(why, Some(Refusal::IdentityUnavailable(_))),
                "{refused:?}"
            );
            continue;
        }
        if goes_on {
            let failed = told.unwrap_err();
            assert!(failed.refusal().is_none(), "{failed:?}");
            faults.refuse_puts_as_too_large(None);
            told = proposed(&w, &mut wallet, PayeeLookUp::default()).await;
        }
        told.unwrap();
        let held = wallet.app_mut().identity_of(&bob, false).await.unwrap();
        let newest = w.homeserver.identity_doc(&bob).unwrap();
        assert_eq!(held.doc.hash(), newest.hash(), "{case}");
    }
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

/// What waits at the wallet when the user pays bob's request.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Waiting {
    Nothing,
    /// Bob's cancellation of the request.
    Cancellation,
    /// Another request of bob's.
    Request,
    /// A request of carol's.
    OfCarol,
}

/// What a payment by hand came to.
struct ByHand {
    p: Payer,
    outcome: paykit_sdk::Result<PayOutcome>,
    sent: Vec<String>,
    waited_ms: u64,
}

impl Waiting {
    /// Alice's wallet, which has read its feed with a copy of bob's `identity.json` more than
    /// 10 minutes old: what bob or carol sent waits for a look-up of its sender. The request
    /// names no destination of its own when `public`.
    async fn payer(self, public: bool) -> Payer {
        let mut p = Payer::of_request(async |w, shop, wallet| {
            let mut asked = draft("1", w.clock.now_ms());
            if public {
                asked.destination = RequestDestination::Any;
            }
            let request = request_from(shop, w.alice_id(), asked).await;
            wallet.receive(None).await.unwrap();
            let other = draft("2", w.clock.now_ms());
            match self {
                Self::Nothing => {}
                Self::Cancellation => {
                    let sale = shop.payee_activity().await.unwrap()[0].record;
                    shop.cancel_sent_request(&sale, None).await.unwrap();
                }
                Self::Request => {
                    request_from(shop, w.alice_id(), other).await;
                }
                Self::OfCarol => {
                    let scopes = AppScopes::new().request().build().unwrap();
                    let mut carol = w.join(&w.carol, "carol", scopes).await;
                    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
                    request_from(&mut carol, w.alice_id(), other).await;
                }
            }
            request
        })
        .await;
        p.wallet.send_apart(true);
        let summary = p.wallet.receive(None).await.unwrap();
        let waits = summary.report.senders_awaited > 0;
        assert_eq!(waits, self != Self::Nothing, "{self:?}");
        p.servers.sent();
        p
    }

    /// The user pays `p`'s request, in turns or with the wallet held.
    async fn paid(self, mut p: Payer, options: PayOptions, in_turns: bool) -> ByHand {
        let (request, began) = (p.request, p.w.clock.now_ms());
        let paid = calling(&mut p.wallet, in_turns, |app| {
            let options = options.clone();
            Box::pin(async move { app.pay_request(&request, options).await })
        });
        let outcome = paid.await.outcome;
        let waited_ms = p.w.clock.now_ms() - began;
        let sent = p.servers.sent();
        ByHand {
            p,
            outcome,
            sent,
            waited_ms,
        }
    }
}

/// What `call` on the wallet comes to, made in turns or with the wallet held.
async fn calling<T>(
    wallet: &mut Paykit,
    in_turns: bool,
    call: impl for<'a> Fn(&'a mut Paykit) -> BoxFuture<'a, T>,
) -> T {
    if !in_turns {
        return call(wallet).await;
    }
    let mut look_up = PayeeLookUp::default();
    loop {
        look_up = match wallet.payee_turn(look_up, &call).await {
            PayeeTurn::Ask(ask) => ask.ask().await,
            PayeeTurn::Done(told) => return told,
        };
    }
}

/// The requests of `sent` that `without` doesn't have.
fn more(sent: &[String], without: &[String]) -> Vec<String> {
    let mut more = sent.to_vec();
    for other in without {
        let at = more.iter().position(|sent| sent == other);
        more.remove(at.unwrap_or_else(|| panic!("{other} isn't in {sent:?}")));
    }
    more
}

/// Bob's cancellation waits for the look-up of bob that the payment makes too: it is judged
/// first and refuses the payment, and the next receive tells of it (Paykit spec 8.1, "Messages
/// not judged yet").
#[tokio::test]
async fn test_payee_turns_waiting_cancellation_refuses_the_payment() {
    for in_turns in [true, false] {
        let p = Waiting::Cancellation.payer(false).await;
        let options = PayOptions::default();
        let mut by_hand = Waiting::Cancellation.paid(p, options, in_turns).await;
        let error = by_hand.outcome.unwrap_err();
        assert_eq!(error.refusal(), Some(&Refusal::Cancelled), "{in_turns}");
        by_hand.p.unpaid().await;
        let of_bob = |sent: &&String| sent.as_str() == "bob read identity.json";
        assert_eq!(by_hand.sent.iter().filter(of_bob).count(), 1, "{in_turns}");
        let told = by_hand.p.wallet.receive(None).await.unwrap();
        let cancelled = told.report.events.iter().any(|event| {
            matches!(event, AppEvent::MessageReceived { kind, .. }
                if kind == "paykit.payment_request_cancellation")
        });
        assert!(cancelled, "{in_turns}: {:?}", told.report.events);
    }
}

/// The copy of bob's `identity.json` held is fresh, but doesn't list the till he approved since,
/// so the till's cancellation of the request waits. The payment by hand reads the document again,
/// judges the cancellation by it and is refused (Paykit spec 8.1, "Messages not judged yet").
#[tokio::test]
async fn test_payee_turns_cancellation_of_a_newly_approved_app_refuses_the_payment() {
    let mut p = Payer::just_received().await;
    let scopes = AppScopes::new().request().build().unwrap();
    let mut till = p.w.join(&p.w.bob, "till", scopes).await;
    let sale = till.payee_activity().await.unwrap()[0].record;
    till.cancel_sent_request(&sale, None).await.unwrap();
    p.wallet.receive(None).await.unwrap();
    let bob = p.w.bob_id();
    assert!(p.wallet.has_unjudged_message_from(&bob).await.unwrap());
    let options = PayOptions::default();
    let mut by_hand = Waiting::Cancellation.paid(p, options, true).await;
    let error = by_hand.outcome.unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::Cancelled));
    by_hand.p.unpaid().await;
    assert!(by_hand.p.w.rail.all_pay_calls().is_empty());
}

/// Another request of bob's waits: the payment judges it, with one more read of the feed at
/// most, and goes. A request of carol's changes nothing: not one request more and no wait.
#[tokio::test]
async fn test_payee_turns_waiting_message_costs_at_most_one_read_of_the_feed() {
    for in_turns in [true, false] {
        let mut paid = Vec::new();
        for waiting in [Waiting::Nothing, Waiting::OfCarol, Waiting::Request] {
            let p = waiting.payer(false).await;
            let by_hand = waiting.paid(p, PayOptions::default(), in_turns).await;
            paid_once(&by_hand.p.w, &by_hand.outcome);
            assert_eq!(by_hand.waited_ms, 0, "{waiting:?}, {in_turns}");
            paid.push(by_hand);
        }
        assert_eq!(paid[1].sent, paid[0].sent, "{in_turns}");
        let more = more(&paid[2].sent, &paid[0].sent);
        // The write of what it judged is the one the next receive would make.
        let (feed, write) = (
            format!("{ALICE_ORIGIN} GET feed"),
            format!("{ALICE_ORIGIN} POST ops"),
        );
        assert!(
            more == [write.clone()] || more == [feed, write],
            "{in_turns}: {more:?}"
        );
        let bob = paid[2].p.w.bob_id();
        let waits = paid[2].p.wallet.app_mut().has_undecided_from(&bob).await;
        assert!(!waits.unwrap(), "{in_turns}");
    }
}

/// The wallet holds no list of bob's, so the payment looks nobody up before it judges what
/// waits. That read brings his first list, which another app of alice's recorded, and the
/// payment then looks him up for it: his waiting cancellation is judged with that answer
/// (Paykit spec 8.1, "Messages not judged yet"). A payment that isn't cancelled goes.
#[tokio::test]
async fn test_payee_turns_list_read_while_judging_has_the_messages_judged_again() {
    for (one_time, in_turns) in [(true, true), (true, false), (false, true), (false, false)] {
        for cancelled in [true, false] {
            let case = format!("one-time {one_time}, in turns {in_turns}, {cancelled}");
            let mut p = Payer::of_request(async |w, shop, wallet| {
                let mut asked = draft("1", w.clock.now_ms());
                if !one_time {
                    asked = monthly();
                }
                asked.destination = RequestDestination::Any;
                let request = if one_time {
                    let request = request_from(shop, w.alice_id(), asked).await;
                    wallet.receive(None).await.unwrap();
                    request
                } else {
                    subscribed_to(w, shop, wallet, asked).await.0
                };
                if cancelled {
                    let sale = shop.payee_activity().await.unwrap()[0].record;
                    shop.cancel_sent_request(&sale, None).await.unwrap();
                } else {
                    request_from(shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
                }
                request
            })
            .await;
            p.wallet.send_apart(true);
            p.wallet.receive(None).await.unwrap();
            let mut phone = p.w.wallet("phone").await;
            phone.app_mut().invite(&p.w.bob_id()).await.unwrap();
            let (list, id) = (list_version(1, 1), "btc-lightning-bolt12");
            list_from(&p.w, "shop", phone.app_id(), list, id, "lno1phone");
            phone.receive(None).await.unwrap();
            let bob = p.w.bob_id();
            assert!(p.wallet.has_unjudged_message_from(&bob).await.unwrap());

            p.servers.sent();
            let request = p.request;
            let paid = calling(&mut p.wallet, in_turns, |app| {
                let options = PayOptions::default();
                Box::pin(async move {
                    if one_time {
                        app.pay_request(&request, options).await
                    } else {
                        app.pay_period(&request, &january(), options).await
                    }
                })
            });
            let outcome = paid.await.outcome;
            let sent = p.servers.sent();
            let asked = |what: &str| sent.iter().filter(|sent| sent.contains(what)).count();
            assert_eq!(asked("bob read identity.json"), 1, "{case}: {sent:?}");
            assert!(!p.wallet.has_unjudged_message_from(&bob).await.unwrap());
            if cancelled {
                let error = outcome.unwrap_err();
                assert_eq!(error.refusal(), Some(&Refusal::Cancelled), "{case}");
                p.unpaid().await;
            } else {
                paid_once(&p.w, &outcome);
            }
        }
    }
}

/// As above, with bob's servers silent: the look-up the list calls for has no answer, so
/// nothing more of what waits could be judged by it, and the feed isn't read a second time.
#[tokio::test]
async fn test_payee_turns_list_read_while_judging_with_a_silent_payee_reads_the_feed_once() {
    for in_turns in [true, false] {
        let mut p = Payer::of_request(async |w, shop, wallet| {
            let mut asked = draft("1", w.clock.now_ms());
            asked.destination = RequestDestination::Any;
            let request = request_from(shop, w.alice_id(), asked).await;
            wallet.receive(None).await.unwrap();
            let sale = shop.payee_activity().await.unwrap()[0].record;
            shop.cancel_sent_request(&sale, None).await.unwrap();
            request
        })
        .await;
        p.wallet.send_apart(true);
        p.wallet.receive(None).await.unwrap();
        let mut phone = p.w.wallet("phone").await;
        phone.app_mut().invite(&p.w.bob_id()).await.unwrap();
        let (list, id) = (list_version(1, 1), "btc-lightning-bolt12");
        list_from(&p.w, "shop", phone.app_id(), list, id, "lno1phone");
        phone.receive(None).await.unwrap();
        p.servers.homeserver_fails.store(true, Ordering::SeqCst);
        p.servers.dispatch_fails.store(true, Ordering::SeqCst);

        p.servers.sent();
        let request = p.request;
        let paid = calling(&mut p.wallet, in_turns, |app| {
            Box::pin(async move { app.pay_request(&request, PayOptions::default()).await })
        });
        let error = paid.await.outcome.unwrap_err();
        let unavailable = matches!(error.refusal(), Some(Refusal::IdentityUnavailable(_)));
        assert!(unavailable, "{in_turns}: {error:?}");
        p.unpaid().await;
        let sent = p.servers.sent();
        let asked = |what: &str| sent.iter().filter(|sent| sent.ends_with(what)).count();
        assert_eq!(asked("GET feed"), 1, "{in_turns}: {sent:?}");
        assert_eq!(asked("bob read identity.json"), 1, "{in_turns}: {sent:?}");
        let bob = p.w.bob_id();
        assert!(p.wallet.has_unjudged_message_from(&bob).await.unwrap());
    }
}

/// What waits of bob's Private Payment List when the user pays him without a request.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ListWaiting {
    Nothing,
    /// The shop's newer list, with another destination.
    Newer,
    /// The shop's newer list, which offers nothing.
    Withdrawal,
}

/// The destination of the list alice's wallet holds of bob's shop.
const HELD: &str = "lno1held";

/// Bob's shop withdraws its first list: a newer one that offers nothing.
fn withdraw_list(w: &World, wallet: [u8; 16]) {
    let expires_at = w.clock.now_ms() + 24 * HOUR_MS;
    list_until(w, wallet, list_version(1, 2), BTreeMap::new(), expires_at);
}

/// Bob's shop sends the wallet a list that runs out at `expires_at`.
fn list_until(
    w: &World,
    wallet: [u8; 16],
    version: ListVersion,
    payment_endpoints: BTreeMap<PaymentEndpointIdentifier, ListEndpoint>,
    expires_at: u64,
) {
    let list = PrivatePaymentList {
        version,
        payment_endpoints,
        expires_at,
    };
    let kind = "paykit.private_payment_list";
    let body = list.to_body().unwrap();
    w.inject(&w.bob, "shop", &w.alice, &[wallet], kind, Vec::new(), body);
}

/// Alice's wallet, which holds a list of bob's shop, with `waiting` at it as in
/// [`Waiting::payer`]. With the shop's app ID.
async fn holding_a_list(waiting: ListWaiting) -> (Payer, [u8; 16]) {
    let mut seller = [0; 16];
    let mut p = Payer::of_request(async |w, shop, wallet| {
        seller = shop.app_id();
        let (app_id, id) = (wallet.app_id(), "btc-lightning-bolt12");
        list_from(w, "shop", app_id, list_version(1, 1), id, HELD);
        let request = request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        match waiting {
            ListWaiting::Nothing => {}
            ListWaiting::Newer => {
                list_from(w, "shop", app_id, list_version(1, 2), id, "lno1newer");
            }
            ListWaiting::Withdrawal => withdraw_list(w, app_id),
        }
        request
    })
    .await;
    p.wallet.send_apart(true);
    let summary = p.wallet.receive(None).await.unwrap();
    let waits = summary.report.senders_awaited > 0;
    assert_eq!(waits, waiting != ListWaiting::Nothing, "{waiting:?}");
    p.servers.sent();
    (p, seller)
}

/// The user pays bob without a request, what the payment came to and how long it took.
async fn paid_without_request(
    p: &mut Payer,
    options: PayOptions,
    in_turns: bool,
) -> (paykit_sdk::Result<PayOutcome>, u64) {
    let began = p.w.clock.now_ms();
    let payment = public_to_bob(&p.w).with_options(options);
    let paid = calling(&mut p.wallet, in_turns, |app| {
        let (payment, servers) = (payment.clone(), Arc::clone(&p.servers));
        Box::pin(async move {
            servers.in_turn.store(in_turns, Ordering::SeqCst);
            let paid = app.pay_without_request(payment).await;
            servers.in_turn.store(false, Ordering::SeqCst);
            paid
        })
    });
    (paid.await.outcome, p.w.clock.now_ms() - began)
}

/// Bob's newer list, or his withdrawal of it, waits for the look-up a payment without a request
/// makes: it is judged first, and the payment goes by it (Paykit spec 8.1, "Messages not judged
/// yet"; 8.4). A destination of the older list that the user chose isn't paid any more.
#[tokio::test]
async fn test_payee_turns_waiting_list_is_what_a_payment_without_a_request_goes_by() {
    for in_turns in [true, false] {
        let chosen = crate::request_destination::hash(HELD);
        for (waiting, chooses, pays) in [
            (ListWaiting::Nothing, false, Some(HELD)),
            (ListWaiting::Nothing, true, Some(HELD)),
            (ListWaiting::Newer, false, Some("lno1newer")),
            (ListWaiting::Newer, true, None),
            (ListWaiting::Withdrawal, false, None),
        ] {
            let case = format!("{waiting:?}, chooses {chooses}, in turns {in_turns}");
            let (mut p, seller) = holding_a_list(waiting).await;
            let mut options = PayOptions::default();
            if chooses {
                options = options
                    .with_list_app(seller)
                    .with_endpoint(endpoint("btc-lightning-bolt12"))
                    .with_expected_payload_hash(chosen)
                    .with_expected_amount(public_to_bob(&p.w).amount);
            }
            let (outcome, waited_ms) = paid_without_request(&mut p, options, in_turns).await;
            assert_eq!(waited_ms, 0, "{case}");
            let sent = p.servers.sent();
            let looked_up = |sent: &&String| sent.as_str() == "bob read identity.json";
            let looked_up = sent.iter().filter(looked_up).count();
            if waiting == ListWaiting::Nothing {
                // The copy the receive took may do.
                assert!(looked_up <= 1, "{case}: {sent:?}");
            } else {
                assert_eq!(looked_up, 1, "{case}: {sent:?}");
            }
            let bob = p.w.bob_id();
            assert!(!p.wallet.has_unjudged_message_from(&bob).await.unwrap());
            let Some(pays) = pays else {
                let error = outcome.unwrap_err();
                let refused = error
                    .refusal()
                    .is_some_and(|refusal| !matches!(refusal, Refusal::Usage(_)));
                assert!(refused, "{case}: {error:?}");
                p.unpaid().await;
                continue;
            };
            paid_once(&p.w, &outcome);
            let paid = p.w.rail.paid_payload(&outcome.unwrap().attempt_id());
            assert_eq!(paid.as_deref(), Some(pays), "{case}");
        }
    }
}

/// Bob's servers are silent: a payment without a request comes to what it comes to with nothing
/// waiting, after the same wait.
#[tokio::test]
async fn test_payee_turns_waiting_list_of_a_silent_payee_adds_no_wait() {
    for in_turns in [true, false] {
        let mut unread = Vec::new();
        for waiting in [ListWaiting::Nothing, ListWaiting::Newer] {
            let (mut p, _) = holding_a_list(waiting).await;
            p.servers.homeserver_fails.store(true, Ordering::SeqCst);
            p.servers.dispatch_fails.store(true, Ordering::SeqCst);
            let options = PayOptions::default();
            let (outcome, waited_ms) = paid_without_request(&mut p, options, in_turns).await;
            let error = outcome.unwrap_err();
            let unavailable = matches!(error.refusal(), Some(Refusal::IdentityUnavailable(_)));
            assert!(unavailable, "{waiting:?}, {in_turns}: {error:?}");
            p.unpaid().await;
            unread.push(waited_ms);
        }
        assert_eq!(unread[1], unread[0], "{in_turns}");
    }
}

/// Nothing that waits changes what a public endpoint is paid: the payment reads no feed for it.
#[tokio::test]
async fn test_payee_turns_payment_to_a_public_endpoint_judges_nothing() {
    for in_turns in [true, false] {
        let (mut p, _) = holding_a_list(ListWaiting::Newer).await;
        let options = PayOptions::default().with_mode(PaymentMode::Public(UserConfirmed::new()));
        let (outcome, _) = paid_without_request(&mut p, options, in_turns).await;
        paid_once(&p.w, &outcome);
        let sent = p.servers.sent();
        assert!(
            !sent.iter().any(|sent| sent.ends_with("GET feed")),
            "{sent:?}"
        );
        let bob = p.w.bob_id();
        assert!(p.wallet.has_unjudged_message_from(&bob).await.unwrap());
    }
}

/// An attempt the user started waits before its handoff, on a request or a Billing Period, when
/// bob's message comes and waits too: funding it judges the message first. His cancellation has
/// the attempt written `failed`, and with another request of his it is paid (Paykit spec 8.1,
/// "Messages not judged yet").
#[tokio::test]
async fn test_payee_turns_waiting_cancellation_ends_an_attempt_before_its_handoff() {
    for (one_time, in_turns) in [(true, true), (true, false), (false, true), (false, false)] {
        for cancelled in [true, false] {
            let case = format!("one-time {one_time}, in turns {in_turns}, {cancelled}");
            let mut attempt = None;
            let mut p = Payer::of_request(async |w, shop, wallet| {
                // Long enough for the handoff once bob's copy is no longer fresh.
                let options = PayOptions::default().with_orphan_after_s(24 * HOUR_MS / 1000);
                let pending = |_| async { CommitOutcome::Pending };
                let (request, staged) = if one_time {
                    let asked = draft("1", w.clock.now_ms());
                    let request = request_from(shop, w.alice_id(), asked).await;
                    wallet.receive(None).await.unwrap();
                    let staged = wallet.pay_request_staged(&request, options, pending).await;
                    (request, staged)
                } else {
                    let request = subscribed_to(w, shop, wallet, monthly()).await.0;
                    let staged = wallet
                        .pay_period_staged(&request, &january(), options, pending)
                        .await;
                    (request, staged)
                };
                attempt = Some(staged.outcome.unwrap().attempt_id());
                if cancelled {
                    let sale = shop.payee_activity().await.unwrap()[0].record;
                    shop.cancel_sent_request(&sale, None).await.unwrap();
                } else {
                    request_from(shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
                }
                request
            })
            .await;
            let attempt = attempt.unwrap();
            p.wallet.send_apart(true);
            p.wallet.receive(None).await.unwrap();
            let bob = p.w.bob_id();
            assert!(p.wallet.has_unjudged_message_from(&bob).await.unwrap());

            p.servers.sent();
            let funded = calling(&mut p.wallet, in_turns, |app| {
                Box::pin(app.fund_staged_attempt(attempt))
            });
            let funded = funded.await;
            let sent = p.servers.sent();
            let looked_up = |sent: &&String| sent.as_str() == "bob read identity.json";
            assert_eq!(sent.iter().filter(looked_up).count(), 1, "{case}: {sent:?}");
            assert!(!p.wallet.has_unjudged_message_from(&bob).await.unwrap());
            if !cancelled {
                paid_once(&p.w, &funded);
                continue;
            }
            assert!(
                !matches!(funded, Ok(PayOutcome::Paid { .. })),
                "{case}: {funded:?}"
            );
            assert!(p.w.rail.all_executions().is_empty(), "{case}");
            let payment = p.wallet.payments().await.unwrap().remove(0);
            assert_eq!(payment.stage, Stage::Finished, "{case}: {payment:?}");
        }
    }
}

/// An attempt of a payment without a request, from bob's Private Payment List, waits before its
/// handoff when his withdrawal of that list comes and waits too: funding it judges the
/// withdrawal first and has the attempt written `failed`. With his newer list instead, it is
/// paid as it was started (Paykit spec 7.2, 8.1, "Messages not judged yet"; 8.4).
#[tokio::test]
async fn test_payee_turns_waiting_withdrawal_ends_an_attempt_before_its_handoff() {
    for in_turns in [true, false] {
        for withdrawn in [true, false] {
            let case = format!("in turns {in_turns}, withdrawn {withdrawn}");
            let mut attempt = None;
            let mut p = Payer::of_request(async |w, shop, wallet| {
                let (app_id, id) = (wallet.app_id(), "btc-lightning-bolt12");
                list_from(w, "shop", app_id, list_version(1, 1), id, HELD);
                let request = request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
                wallet.receive(None).await.unwrap();
                // Long enough for the handoff once bob's copy is no longer fresh.
                let options = PayOptions::default().with_orphan_after_s(24 * HOUR_MS / 1000);
                let payment = public_to_bob(w).with_options(options);
                let staged = wallet
                    .pay_without_request_staged(payment, |_| async { CommitOutcome::Pending })
                    .await;
                attempt = Some(staged.outcome.unwrap().attempt_id());
                if withdrawn {
                    withdraw_list(w, app_id);
                } else {
                    list_from(w, "shop", app_id, list_version(1, 2), id, "lno1newer");
                }
                request
            })
            .await;
            let attempt = attempt.unwrap();
            p.wallet.send_apart(true);
            p.wallet.receive(None).await.unwrap();
            let bob = p.w.bob_id();
            assert!(p.wallet.has_unjudged_message_from(&bob).await.unwrap());

            p.servers.sent();
            let funded = calling(&mut p.wallet, in_turns, |app| {
                Box::pin(app.fund_staged_attempt(attempt))
            });
            let funded = funded.await;
            let sent = p.servers.sent();
            let looked_up = |sent: &&String| sent.as_str() == "bob read identity.json";
            assert_eq!(sent.iter().filter(looked_up).count(), 1, "{case}: {sent:?}");
            if !withdrawn {
                paid_once(&p.w, &funded);
                assert_eq!(
                    p.w.rail.paid_payload(&attempt).as_deref(),
                    Some(HELD),
                    "{case}"
                );
                continue;
            }
            assert!(
                !matches!(funded, Ok(PayOutcome::Paid { .. })),
                "{case}: {funded:?}"
            );
            assert!(p.w.rail.all_executions().is_empty(), "{case}");
            let payment = p.wallet.payments().await.unwrap().remove(0);
            assert_eq!(payment.stage, Stage::Finished, "{case}: {payment:?}");
        }
    }
}

/// How the attempt of [`test_payee_turns_attempt_that_is_over_judges_nothing_before_its_handoff`]
/// is over.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Over {
    /// Its list has run out.
    Expired,
    /// The wallet holds bob's withdrawal of it.
    Withdrawn,
    /// The wallet holds bob's withdrawal, of the generation his `identity.json` has reached
    /// since, and holds that document already, or not yet.
    WithdrawnInTheNextGeneration { known: bool },
}

/// An attempt from bob's Private Payment List that is over by what the wallet holds is written
/// `failed` with no message judged first: his withdrawal held already isn't lost behind a newer
/// list that waits, whether or not the wallet knows yet that his identity has reached its
/// generation, and an expired list doesn't have him asked (Paykit spec 7.2 step 1, 8.1,
/// "Messages not judged yet").
#[tokio::test]
async fn test_payee_turns_attempt_that_is_over_judges_nothing_before_its_handoff() {
    for over in [
        Over::Expired,
        Over::Withdrawn,
        Over::WithdrawnInTheNextGeneration { known: true },
        Over::WithdrawnInTheNextGeneration { known: false },
    ] {
        for in_turns in [true, false] {
            Box::pin(attempt_that_is_over(over, in_turns)).await;
        }
    }
}

async fn attempt_that_is_over(over: Over, in_turns: bool) {
    let case = format!("{over:?}, in turns {in_turns}");
    let withdrawal = match over {
        Over::Expired => None,
        Over::Withdrawn => Some((list_version(1, 2), list_version(1, 3))),
        Over::WithdrawnInTheNextGeneration { .. } => Some((list_version(2, 1), list_version(2, 2))),
    };
    let mut attempt = None;
    let mut p = Payer::of_request(async |w, shop, wallet| {
        let (app_id, id) = (wallet.app_id(), "btc-lightning-bolt12");
        let offered = ListEndpoint {
            payload: PaymentEndpointPayload::new(HELD).unwrap(),
            single_use: false,
        };
        let offers = BTreeMap::from([(endpoint(id), offered)]);
        let now = w.clock.now_ms();
        let expires_at = now + 2 * HOUR_MS;
        list_until(w, app_id, list_version(1, 1), offers, expires_at);
        let request = request_from(shop, w.alice_id(), draft("1", now)).await;
        wallet.receive(None).await.unwrap();
        let options = PayOptions::default().with_orphan_after_s(24 * HOUR_MS / 1000);
        let payment = public_to_bob(w).with_options(options);
        let staged = wallet
            .pay_without_request_staged(payment, |_| async { CommitOutcome::Pending })
            .await;
        attempt = Some(staged.outcome.unwrap().attempt_id());
        if let Some((withdrawn, _)) = withdrawal {
            list_until(w, app_id, withdrawn, BTreeMap::new(), now + 24 * HOUR_MS);
            wallet.receive(None).await.unwrap();
        }
        let newer = withdrawal.map_or(list_version(1, 2), |(_, newer)| newer);
        list_from(w, "shop", app_id, newer, id, "lno1newer");
        request
    })
    .await;
    let attempt = attempt.unwrap();
    if over == Over::Expired {
        p.w.clock.advance_ms(2 * HOUR_MS);
    }
    p.wallet.send_apart(true);
    p.wallet.receive(None).await.unwrap();
    let bob = p.w.bob_id();
    if let Over::WithdrawnInTheNextGeneration { known } = over {
        next_generation(&p.w);
        if known {
            let copy = p.wallet.app_mut().identity_of(&bob, true).await;
            assert_eq!(copy.unwrap().doc.generation(), 2, "{case}");
        }
    }
    assert!(p.wallet.has_unjudged_message_from(&bob).await.unwrap());

    p.servers.sent();
    let funded = calling(&mut p.wallet, in_turns, |app| {
        Box::pin(app.fund_staged_attempt(attempt))
    });
    let funded = funded.await;
    let sent = p.servers.sent();
    if over != (Over::WithdrawnInTheNextGeneration { known: false }) {
        assert!(
            !sent.iter().any(|sent| sent == "bob read identity.json"),
            "{case}: {sent:?}"
        );
    }
    assert!(
        !matches!(funded, Ok(PayOutcome::Paid { .. })),
        "{case}: {funded:?}"
    );
    assert!(p.w.rail.all_executions().is_empty(), "{case}");
    let payment = p.wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, Stage::Finished, "{case}: {payment:?}");
    assert!(
        p.wallet.has_unjudged_message_from(&bob).await.unwrap(),
        "{case}"
    );
}

/// The copy of bob's `identity.json` held is fresh, so the payment looks nobody up. A new app of
/// his isn't in it, and his Homeserver doesn't answer: its message goes on waiting, and the
/// payment goes.
#[tokio::test]
async fn test_payee_turns_message_that_cannot_be_judged_leaves_the_payment() {
    for in_turns in [true, false] {
        let mut p = Payer::holding_the_wallet().await;
        p.previewed().await;
        let scopes = AppScopes::new().request().build().unwrap();
        let mut till = p.w.join(&p.w.bob, "till", scopes).await;
        let theirs = draft("2", p.w.clock.now_ms());
        request_from(&mut till, p.w.alice_id(), theirs).await;
        p.servers.homeserver_fails.store(true, Ordering::SeqCst);
        p.wallet.receive(None).await.unwrap();
        let bob = p.w.bob_id();
        assert!(p.wallet.has_unjudged_message_from(&bob).await.unwrap());
        let options = PayOptions::default();
        let mut by_hand = Waiting::Request.paid(p, options, in_turns).await;
        paid_once(&by_hand.p.w, &by_hand.outcome);
        let wallet = &mut by_hand.p.wallet;
        assert!(wallet.has_unjudged_message_from(&bob).await.unwrap());
    }
}

/// Bob's servers are silent: the payment comes to what it comes to with nothing waiting, after
/// the same wait and the same requests to him.
#[tokio::test]
async fn test_payee_turns_waiting_message_of_a_silent_payee_adds_no_wait() {
    for in_turns in [true, false] {
        // His Homeserver fails: a copy more than 10 minutes old pays nothing.
        let mut unread = Vec::new();
        for waiting in [Waiting::Nothing, Waiting::Cancellation] {
            let p = waiting.payer(false).await;
            p.servers.homeserver_fails.store(true, Ordering::SeqCst);
            p.servers.dispatch_fails.store(true, Ordering::SeqCst);
            let mut by_hand = waiting.paid(p, PayOptions::default(), in_turns).await;
            let error = by_hand.outcome.unwrap_err();
            let unavailable = matches!(error.refusal(), Some(Refusal::IdentityUnavailable(_)));
            assert!(unavailable, "{waiting:?}, {in_turns}: {error:?}");
            by_hand.p.unpaid().await;
            let of_bob = |sent: &String| sent.starts_with("bob") || sent.starts_with(BOB_ORIGIN);
            by_hand.sent.retain(of_bob);
            unread.push((by_hand.sent, by_hand.waited_ms));
        }
        assert_eq!(unread[1], unread[0], "{in_turns}");

        // Only his Dispatch is silent, and the user confirms the Homeserver's copy.
        let mut paid = Vec::new();
        for waiting in [Waiting::Nothing, Waiting::Request] {
            let p = waiting.payer(true).await;
            let permits = p.servers.dispatch_gate.available_permits();
            p.servers.dispatch_gate.forget_permits(permits);
            let options = PayOptions::default()
                .with_mode(PaymentMode::Public(UserConfirmed::new()))
                .with_unconfirmed_identity_confirmed(UserConfirmed::new());
            let by_hand = waiting.paid(p, options, in_turns).await;
            paid_once(&by_hand.p.w, &by_hand.outcome);
            paid.push(by_hand.waited_ms);
        }
        assert_eq!(paid[1], paid[0], "{in_turns}");
    }
}

/// What the wallet asks for in the turns of `call`, with a copy of bob's `identity.json` just
/// read or one more than 10 minutes old, and what the call came to. What the wallet holds of its
/// own is as old either way. `held` is a list of bob's kept for its record at the last moment.
async fn requests_in_turns(
    mut p: Payer,
    aged: bool,
    held: Option<serde_json::Value>,
    call: impl for<'a> Fn(&'a mut Paykit) -> BoxFuture<'a, PayResult>,
) -> (Vec<String>, PayResult) {
    let bob = p.w.bob_id();
    p.wallet.receive(None).await.unwrap();
    p.wallet.app_mut().identity_of(&bob, true).await.unwrap();
    p.w.clock.advance_ms(DOC_CACHE_MS);
    if !aged {
        p.wallet.app_mut().identity_of(&bob, true).await.unwrap();
    }
    p.wallet.receive(None).await.unwrap();
    if let Some(list) = held {
        let app_id = p.w.bob.identity().app_keys("shop").app_id_bytes();
        let record = p.wallet.app().record_key(&lists_of(&p.w, &app_id)).unwrap();
        put(&mut p.wallet, &format!("lh/{}", b64(&record)), &list).await;
    }
    p.servers.sent();
    let told = calling(&mut p.wallet, true, call).await;
    (p.servers.sent(), told)
}

/// The requests to the wallet's own servers among `sent`.
fn own(sent: &[String]) -> Vec<&String> {
    let to_bob = |sent: &&String| !sent.starts_with("bob") && !sent.starts_with(BOB_ORIGIN);
    sent.iter().filter(to_bob).collect()
}

/// A Billing Period whose record the wallet doesn't hold yet: a turn that stops for bob leaves
/// that record to the turn that pays, so it is read once.
#[tokio::test]
async fn test_payee_turns_period_reads_its_record_once() {
    for by_hand in [true, false] {
        let mut sent = Vec::new();
        for aged in [false, true] {
            let p = Payer::subscribed().await;
            let (w, request, period) = (Arc::clone(&p.w), p.request, february());
            let (asked, paid) = requests_in_turns(p, aged, None, |app| {
                Box::pin(async move {
                    if by_hand {
                        let options = PayOptions::default();
                        app.pay_period(&request, &period, options).await
                    } else {
                        let price = PeriodPrice::RequestedAmount;
                        app.pay_period_automatically(&request, &period, price).await
                    }
                })
            })
            .await;
            paid_once(&w, &paid.outcome);
            sent.push(asked);
        }
        assert_eq!(own(&sent[1]), own(&sent[0]), "by hand {by_hand}");
        let read = sent[1].iter().any(|sent| sent == "bob read identity.json");
        assert!(read, "by hand {by_hand}");
    }
}

/// A list the wallet holds for a record of bob's it can't read: the choice of a list judges it
/// against his `identity.json`, so that is looked up before the call's own requests.
#[tokio::test]
async fn test_payee_turns_held_list_is_looked_up_ahead() {
    let mut sent = Vec::new();
    for aged in [false, true] {
        let p = Payer::of_request(async |w, shop, wallet| {
            let mut draft = draft("1", w.clock.now_ms());
            draft.destination = RequestDestination::Any;
            let request = request_from(shop, w.alice_id(), draft).await;
            wallet.receive(None).await.unwrap();
            request
        })
        .await;
        let list = shop_list_at(&p.w, list_version(1, 1));
        let request = p.request;
        let (asked, refused) = requests_in_turns(p, aged, Some(list), |app| {
            Box::pin(async move { app.pay_request(&request, PayOptions::default()).await })
        })
        .await;
        let refused = refused.outcome.unwrap_err();
        let waits = matches!(refused.refusal(), Some(Refusal::WaitingForList { .. }));
        assert!(waits, "{refused:?}");
        sent.push(asked);
    }
    assert_eq!(own(&sent[1]), own(&sent[0]));
    assert!(sent[1].iter().any(|sent| sent == "bob read identity.json"));
}

fn waits_for_a_list(paid: paykit_sdk::Result<PayOutcome>) {
    let refused = paid.unwrap_err();
    let waits = matches!(refused.refusal(), Some(Refusal::WaitingForList { .. }));
    assert!(waits, "{refused:?}");
}

/// Alice's wallet and bob, whose one app left sells under a label. The wallet asked him for a
/// list once, asking his servers nothing before it answered, and the send of that request brought
/// the certificates of his apps.
async fn with_a_labelled_seller_only() -> Payer {
    let mut p = Payer::new().await;
    p.w.bob.next_doc(shop_removed(&p.w)).unwrap();
    drop(p.w.labelled_shop("seller", "shop1").await);
    let (paid, _) = paid_without_request(&mut p, PayOptions::default(), true).await;
    waits_for_a_list(paid);
    assert!(p.servers.asked().is_empty());
    p.wallet.send_now().await.unwrap();
    p.servers.asked();
    p
}

/// None of bob's apps sends Private Payment Lists: his servers confirm it between the turns, and
/// he is asked for no other list.
#[tokio::test]
async fn test_payee_turns_no_private_lists_is_confirmed_between_them() {
    let mut p = with_a_labelled_seller_only().await;
    let queued = p.wallet.app().queued_messages("paykit").await.unwrap();
    // The confirmation counts for 10 minutes.
    for asked in [&[IDENTITY_PATH, "dispatch"][..], &[]] {
        let (refused, _) = paid_without_request(&mut p, PayOptions::default(), true).await;
        let refused = refused.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::NoPrivateLists));
        assert_eq!(p.servers.asked(), asked);
    }
    p.unpaid().await;
    let now = p.wallet.app().queued_messages("paykit").await.unwrap();
    assert_eq!(now, queued);
}

/// Bob's Dispatch is silent: each payment waits for it one grace between the turns, then goes on
/// as if a list may come.
#[tokio::test]
async fn test_payee_turns_silent_dispatch_is_waited_for_once_without_a_list() {
    let mut p = with_a_labelled_seller_only().await;
    let permits = p.servers.dispatch_gate.available_permits();
    p.servers.dispatch_gate.forget_permits(permits);
    // The grace passes on the test's clock: real time is only spent when nothing ends the wait.
    for _ in 0..2 {
        let paying = paid_without_request(&mut p, PayOptions::default(), true);
        let paying = tokio::time::timeout(Duration::from_secs(30), paying);
        let (paid, waited_ms) = paying.await.expect("the wait ends");
        waits_for_a_list(paid);
        assert_eq!(waited_ms, IDENTITY_GRACE_MS);
        assert_eq!(p.servers.asked(), [IDENTITY_PATH, "dispatch"]);
    }
}

/// A payee the user blocked is asked nothing, though the certificates held show that none of his
/// apps sends lists. Blocked on another own app, that is known once the payment has read the deny
/// list again.
#[tokio::test]
async fn test_payee_turns_blocked_payee_is_not_asked_whether_it_sends_lists() {
    for (elsewhere, shown) in [(false, false), (false, true), (true, false)] {
        let w = World::new();
        let scopes = || AppScopes::new().pay().manage_contacts();
        let mut wallet = proposer(&w, scopes(), store()).await;
        wallet.send_apart(true);
        let mut seller = w.labelled_shop("seller", "shop1").await;
        seller.app_mut().invite(&w.alice_id()).await.unwrap();
        let payment = public_to_bob(&w).with_options(PayOptions::default());
        waits_for_a_list(wallet.pay_without_request(payment.clone()).await.outcome);
        wallet.send_now().await.unwrap();
        if elsewhere {
            let mut other = w.join(&w.alice, "other", scopes().build().unwrap()).await;
            other.receive(None).await.unwrap();
            other.block(&w.bob_id()).await.unwrap();
            w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
        } else {
            wallet.receive(None).await.unwrap();
            wallet.block(&w.bob_id()).await.unwrap();
        }
        let turn = wallet.payee_turn(PayeeLookUp::default(), move |app| {
            Box::pin(async move {
                if shown {
                    let shown = app.contact_destination_preview(&payment).await;
                    return shown.map(drop);
                }
                app.pay_without_request(payment).await.outcome.map(drop)
            })
        });
        let PayeeTurn::Done(refused) = turn.await else {
            panic!("bob is asked: elsewhere {elsewhere}, shown {shown}");
        };
        let refused = refused.unwrap_err();
        let blocked = matches!(
            refused.refusal(),
            Some(Refusal::HeldForUser(
                HeldForUserReason::CounterpartyBlocked(_)
            ))
        );
        assert!(blocked, "elsewhere {elsewhere}, shown {shown}: {refused:?}");
    }
}

/// An automatic payment is told too that none of bob's apps sends lists, and pays nothing.
#[tokio::test]
async fn test_payee_turns_no_private_lists_refuses_an_automatic_payment() {
    let mut p = Payer::of_request(async |w, shop, wallet| {
        let mut draft = monthly();
        draft.destination = RequestDestination::Any;
        subscribed_to(w, shop, wallet, draft).await.0
    })
    .await;
    p.wallet.send_apart(true);
    p.w.clock.set_ms(february().starts_at);
    p.w.bob.next_doc(shop_removed(&p.w)).unwrap();
    drop(p.w.labelled_shop("seller", "shop1").await);
    p.wallet.receive(None).await.unwrap();
    let request = p.request;
    let mut refusals = Vec::new();
    for _ in 0..2 {
        let paid = calling(&mut p.wallet, true, |app| {
            Box::pin(async move {
                let (period, price) = (february(), PeriodPrice::RequestedAmount);
                app.pay_period_automatically(&request, &period, price).await
            })
        });
        refusals.push(paid.await.outcome.unwrap_err().refusal().cloned());
        p.wallet.send_now().await.unwrap();
    }
    // The certificates held before the first one still showed the app that sent lists.
    let waited = matches!(refusals[0], Some(Refusal::WaitingForList { .. }));
    assert!(waited, "{refusals:?}");
    assert_eq!(refusals[1], Some(Refusal::NoPrivateLists));
    assert!(p.w.rail.all_executions().is_empty());
}

/// The user pays bob's public endpoint over a copy his silent Dispatch doesn't confirm. The
/// grace is the look-up's: once it passed between the turns, the paying turn doesn't wait.
#[tokio::test]
async fn test_payee_turns_grace_is_waited_once() {
    let mut p = Payer::new().await;
    let permits = p.servers.dispatch_gate.available_permits();
    p.servers.dispatch_gate.forget_permits(permits);
    let look_up = asking(p.public_turn(PayeeLookUp::default()).await)
        .ask()
        .await;
    let ask = asking(p.public_turn(look_up).await);
    let began = p.w.clock.now_ms();
    let look_up = ask.ask().await;
    let waited = p.w.clock.now_ms();
    assert_eq!(waited, began + IDENTITY_GRACE_MS);
    let paid = done(p.public_turn(look_up).await);
    paid_once(&p.w, &paid);
    assert_eq!(p.w.clock.now_ms(), waited);
}

/// The grace passes while bob's Homeserver still reads the records: they aren't followed by a
/// wait of its own.
#[tokio::test]
async fn test_payee_turns_grace_runs_beside_the_records() {
    let mut p = Payer::new().await;
    let permits = p.servers.dispatch_gate.available_permits();
    p.servers.dispatch_gate.forget_permits(permits);
    let look_up = asking(p.public_turn(PayeeLookUp::default()).await)
        .ask()
        .await;
    let ask = asking(p.public_turn(look_up).await);
    let permits = p.servers.gate.available_permits();
    p.servers.gate.forget_permits(permits);
    let began = p.w.clock.now_ms();
    let mut asking = Box::pin(ask.ask());
    for _ in 0..128 {
        assert!((&mut asking).now_or_never().is_none());
    }
    assert_eq!(p.w.clock.now_ms(), began + IDENTITY_GRACE_MS);
    p.servers.gate.add_permits(permits);
    let look_up = asking.await;
    assert_eq!(p.w.clock.now_ms(), began + IDENTITY_GRACE_MS);
    let paid = done(p.public_turn(look_up).await);
    paid_once(&p.w, &paid);
}

/// As above, and the Dispatch answers after the grace, before the paying turn, that the shop is
/// removed: nothing is paid.
#[tokio::test]
async fn test_payee_turns_answer_after_the_grace_stops_the_payment() {
    let mut p = Payer::new().await;
    let permits = p.servers.dispatch_gate.available_permits();
    p.servers.dispatch_gate.forget_permits(permits);
    let mut look_up = PayeeLookUp::default();
    for _ in 0..2 {
        look_up = asking(p.public_turn(look_up).await).ask().await;
    }
    change_shop_on_the_dispatch_only(&p.w, shop_removed(&p.w));
    p.servers.dispatch_gate.add_permits(permits);
    for late in p.wallet.take_look_ups() {
        late.ask().await;
    }
    let mut turn = p.public_turn(look_up).await;
    // The records are read again under the newer document.
    if let PayeeTurn::Ask(ask) = turn {
        let look_up = ask.ask().await;
        turn = p.public_turn(look_up).await;
    }
    assert!(done(turn).is_err());
    p.unpaid().await;
}

/// The store fails as the wallet takes bob's Dispatch's answer, from the host's task or in a
/// payment. The next payment takes it again: it removes the shop, and nothing is paid.
#[tokio::test]
async fn test_payee_turns_answer_the_store_did_not_take_stops_the_next_payment() {
    for by_the_host in [true, false] {
        let mut p = Payer::new().await;
        change_shop_on_the_dispatch_only(&p.w, shop_removed(&p.w));
        p.previewed().await;
        let late = p.wallet.take_look_ups().remove(0);
        late.ask().await;
        p.store.fail_put_once(b"ident/");
        if by_the_host {
            p.wallet.look_up_answered(late).await.unwrap_err();
        } else {
            let failed = done(p.turn(PayeeLookUp::default()).await).unwrap_err();
            assert!(failed.refusal().is_none(), "{failed:?}");
        }
        let refused = done(p.turn(PayeeLookUp::default()).await).unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::Destination(_))),
            "by the host {by_the_host}: {refused:?}"
        );
        p.unpaid().await;
    }
}

/// The user's signer removed the wallet while a look-up of bob ran. The wallet refuses the
/// answer and keeps nothing of it.
#[tokio::test]
async fn test_payee_turns_removed_app_takes_no_late_answer() {
    for removed in [false, true] {
        let mut p = Payer::new().await;
        p.previewed().await;
        let late = p.wallet.take_look_ups().remove(0);
        late.ask().await;
        if removed {
            remove(&p.w, p.wallet.app_id());
            p.wallet.receive(None).await.unwrap_err();
            assert!(p.wallet.app_removed());
        }
        let commits = p.store.commits();
        let taken = p.wallet.look_up_answered(late).await;
        let refused = taken.as_ref().err().and_then(|error| error.refusal());
        assert_eq!(refused, removed.then_some(&Refusal::AppRemoved));
        assert_eq!(p.store.commits() == commits, removed);
    }
}

/// The user's signer removed the wallet before the host took a look-up of bob: the host gets none.
#[tokio::test]
async fn test_payee_turns_removed_app_gives_no_look_up_out() {
    for removed in [false, true] {
        let mut p = Payer::new().await;
        p.previewed().await;
        if removed {
            remove(&p.w, p.wallet.app_id());
            p.wallet.receive(None).await.unwrap_err();
            assert!(p.wallet.app_removed());
        }
        assert_eq!(p.wallet.take_look_ups().len(), usize::from(!removed));
    }
}

/// The user's signer removed the wallet between two turns of a payment. The next turn takes no
/// answer and asks bob for nothing more: the payment answers the removal. So does a look-up
/// that begins after it.
#[tokio::test]
async fn test_payee_turns_removed_app_goes_on_with_no_look_up() {
    let mut p = Payer::new().await;
    let first = asking(p.public_turn(PayeeLookUp::default()).await);
    let look_up = first.ask().await;
    remove(&p.w, p.wallet.app_id());
    p.wallet.receive(None).await.unwrap_err();
    assert!(p.wallet.app_removed());
    p.servers.asked();
    let refused = done(p.public_turn(look_up).await).unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::AppRemoved));
    let (bob, request) = (p.w.bob_id(), p.request);
    let looking = p.wallet.payee_turn(PayeeLookUp::default(), move |app| {
        Box::pin(async move {
            let options = PayOptions::default();
            app.look_payee_up(&bob, Some(&request), None, &options)
                .await
        })
    });
    let PayeeTurn::Done(told) = looking.await else {
        panic!("the turn asks");
    };
    assert_eq!(told.unwrap_err().refusal(), Some(&Refusal::AppRemoved));
    assert!(p.servers.asked().is_empty());
}

/// A look-up that nobody makes, as the host dropped its task, never took it or leaves the
/// requests to the calls, doesn't use its grace up: the next payment asks anew, and bob's
/// Dispatch confirms the copy.
#[tokio::test]
async fn test_payee_turns_look_up_nobody_makes_is_asked_anew() {
    for (apart, takes) in [(true, true), (true, false), (false, true)] {
        let mut p = if apart {
            Payer::new().await
        } else {
            Payer::holding_the_wallet().await
        };
        p.servers.dispatch_polls.store(24, Ordering::SeqCst);
        p.previewed().await;
        if takes {
            let late = p.wallet.take_look_ups();
            assert_eq!(late.len(), usize::from(apart));
            for late in late {
                assert!(late.ask().now_or_never().is_none());
            }
        }
        p.w.clock.advance_ms(IDENTITY_GRACE_MS);
        let paid = p.wallet.pay_without_request(public_to_bob(&p.w)).await;
        paid_once(&p.w, &paid.outcome);
    }
}

/// Bob's Dispatch is silent, and the host takes no look-up. The user pays, and tries again: each
/// payment asks anew and waits its own grace out, once. The one after the Dispatch is back goes.
#[tokio::test]
async fn test_payee_turns_payment_tried_again_waits_for_a_look_up_of_its_own() {
    for in_turns in [true, false] {
        let mut p = Payer::new().await;
        let w = Arc::clone(&p.w);
        let permits = p.servers.dispatch_gate.available_permits();
        p.servers.dispatch_gate.forget_permits(permits);
        for _ in 0..2 {
            let began = w.clock.now_ms();
            let refused = p.pays_in_public(in_turns).await.outcome.unwrap_err();
            assert_eq!(refused.refusal(), Some(&Refusal::IdentityUnconfirmed));
            assert_eq!(w.clock.now_ms(), began + IDENTITY_GRACE_MS, "{in_turns}");
        }
        p.servers.dispatch_gate.add_permits(permits);
        let paid = p.pays_in_public(in_turns).await;
        paid_once(&w, &paid.outcome);
    }
}

/// The user pays half a grace after a call left a look-up of bob's silent Dispatch. One the host
/// made then has only the rest of its grace left, and the payment waits no longer. One nobody
/// made yet begins with the payment, which waits the grace out once.
#[tokio::test]
async fn test_payee_turns_payment_waits_only_for_what_is_left_of_the_grace() {
    for (in_turns, made) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut p = Payer::new().await;
        let permits = p.servers.dispatch_gate.available_permits();
        p.servers.dispatch_gate.forget_permits(permits);
        p.previewed().await;
        if made {
            let late = p.wallet.take_look_ups();
            assert_eq!(late.len(), 1);
            for late in late {
                assert!(late.ask().now_or_never().is_none());
            }
        }
        p.w.clock.advance_ms(IDENTITY_GRACE_MS / 2);
        let began = p.w.clock.now_ms();
        let refused = p.pays_in_public(in_turns).await.outcome.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::IdentityUnconfirmed));
        let left = if made {
            IDENTITY_GRACE_MS / 2
        } else {
            IDENTITY_GRACE_MS
        };
        let waited = p.w.clock.now_ms() - began;
        assert_eq!(waited, left, "in turns: {in_turns}, made: {made}");
    }
}

/// A look-up of carol leaves the one of bob to the host, which takes both once the call is over.
#[tokio::test]
async fn test_payee_turns_look_up_of_another_payee_leaves_the_one_the_host_is_to_get() {
    let mut p = Payer::new().await;
    p.previewed().await;
    p.w.clock.advance_ms(IDENTITY_GRACE_MS);
    let carol = p.w.carol_id();
    let options = PayOptions::default().with_mode(PaymentMode::Public(UserConfirmed::new()));
    let looking = p.wallet.payee_turn(PayeeLookUp::default(), move |app| {
        Box::pin(async move { app.look_payee_up(&carol, None, None, &options).await })
    });
    assert!(matches!(looking.await, PayeeTurn::Ask(_)));
    assert_eq!(p.wallet.take_look_ups().len(), 1);
}

/// A Billing Period named for a one-time request is the caller's mistake. The look-up before the
/// payment leaves the answer to it and asks bob for nothing.
#[tokio::test]
async fn test_payee_turns_period_of_a_one_time_request_is_the_payments_to_refuse() {
    let mut p = Payer::new().await;
    let (bob, request) = (p.w.bob_id(), p.request);
    let paying = p.wallet.payee_turn(PayeeLookUp::default(), move |app| {
        Box::pin(async move {
            let (period, options) = (january(), PayOptions::default());
            app.look_payee_up(&bob, Some(&request), Some(&period), &options)
                .await?;
            app.pay_period(&request, &period, options).await.outcome
        })
    });
    let PayeeTurn::Done(told) = paying.await else {
        panic!("the turn asks");
    };
    let refused = told.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::Usage(_))),
        "{refused:?}"
    );
    assert!(p.servers.asked().is_empty());
    p.unpaid().await;
}

/// Bob's Dispatch answers an earlier look-up while a later one still runs: the later began under
/// a newer document, or 10 minutes after the earlier. The answer removes the shop, and nothing
/// is paid to it.
#[tokio::test]
async fn test_payee_turns_earlier_look_up_counts_beside_a_later_one() {
    for newer in [true, false] {
        let mut p = Payer::new().await;
        let permits = p.servers.dispatch_gate.available_permits();
        p.servers.dispatch_gate.forget_permits(permits);
        p.previewed().await;
        let earlier = p.wallet.take_look_ups().remove(0);
        if newer {
            publish_newer(&p.w, |body| body.record_max_age = Some(30 * 86_400));
        }
        change_shop_on_the_dispatch_only(&p.w, shop_removed(&p.w));
        p.w.clock.advance_ms(DOC_CACHE_MS);
        p.previewed().await;
        assert_eq!(p.wallet.take_look_ups().len(), 1);
        // The earlier one alone gets its answer.
        p.servers.dispatch_gate.add_permits(1);
        earlier.ask().await;
        let mut turn = p.turn(PayeeLookUp::default()).await;
        while let PayeeTurn::Ask(ask) = turn {
            let look_up = ask.ask().await;
            turn = p.turn(look_up).await;
        }
        let refused = done(turn).unwrap_err();
        assert!(
            matches!(
                refused.refusal(),
                Some(Refusal::Destination(_) | Refusal::IdentityUnavailable(_))
            ),
            "newer {newer}: {refused:?}"
        );
        p.unpaid().await;
    }
}

/// The attempt of a payment of bob's request the method still works on, made by one call.
async fn pending_attempt(p: &mut Payer) -> AttemptId {
    p.w.rail.next(Behaviour::Hang);
    let options = PayOptions::default();
    match p.wallet.pay_request(&p.request, options).await.outcome {
        Ok(PayOutcome::Pending { attempt_id, .. }) => attempt_id,
        other => panic!("{other:?}"),
    }
}

/// Between the turns of a payment, the wallet learns that an earlier attempt of the same
/// request was paid. The turn that goes on reads that itself (Paykit spec 7.1).
#[tokio::test]
async fn test_payee_turns_earlier_attempt_paid_between_them_is_not_paid_again() {
    let mut p = Payer::new().await;
    let earlier = pending_attempt(&mut p).await;
    p.w.clock.advance_ms(DOC_CACHE_MS);
    let look_up = p.first_ask().await.ask().await;
    p.w.rail.settle(&earlier, true);
    let resumed = p.wallet.resume_payments().await.unwrap();
    assert!(
        matches!(&resumed[..], [PayOutcome::Paid { attempt_id, .. }] if *attempt_id == earlier),
        "{resumed:?}"
    );
    let refused = done(p.turn(look_up).await).unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::AlreadyPaid));
    assert_eq!(p.w.rail.all_pay_calls().len(), 1);
}

/// Between the turns of a payment, another payment of the same request opens its attempt: the
/// turn that goes on opens none (Paykit spec 7.1).
#[tokio::test]
async fn test_payee_turns_attempt_opened_between_them_is_the_only_one() {
    let mut p = Payer::new().await;
    let look_up = p.first_ask().await.ask().await;
    let other = pending_attempt(&mut p).await;
    let refused = done(p.turn(look_up).await).unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::PaymentInProgress));
    assert_eq!(p.w.rail.all_pay_calls().len(), 1);
    assert_eq!(p.w.rail.pay_calls(&other), 1);
}
