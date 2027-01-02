//! Which of Paykit's messages ask the recipient's Dispatch for a push, as they arrive there
//! (Paykit spec 5; Dispatch spec 5.1; Dispatch wire 9.4).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use paykit_lib::Kind;
use paykit_sdk::{AllowanceRole, PayOptions, PayOutcome, ResendSelection};
use pubky_dispatch_client::app::AppEvent;
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::testing::{Fault, ScriptedDispatch, TestSigner};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::envelope::parse_header;
use pubky_dispatch_core::http::ErrorCode;
use serde_json::Value;

use crate::allowance_executor::{first_grant, terms};
use crate::common::{draft, request_from, store, World, ALICE_ORIGIN, BOB_ORIGIN};
use crate::extensions::{body, handling, offer, sender, shop_on};

/// How many messages to push a Dispatch takes from one sender in a minute (Dispatch wire 9.4,
/// `notify_per_min`).
const PUSHED_PER_MINUTE: usize = 20;

const MINUTE_MS: u64 = 60_000;

/// The Dispatch of an identity with one counterparty. It notes whether each message it is sent
/// asks for a push, and refuses those over the limit, as the service does.
pub(crate) struct Inbox {
    dispatch: Arc<ScriptedDispatch>,
    inner: Arc<dyn Transport>,
    clock: Arc<TestClock>,
    sent: Mutex<Vec<bool>>,
    /// The messages to push by the minute they came in.
    to_push: Mutex<BTreeMap<u64, usize>>,
}

impl Inbox {
    /// The Dispatch of `owner`, which every app now reaches at `origin` through it.
    pub(crate) fn of(w: &World, owner: &TestSigner, origin: &str) -> Arc<Self> {
        let inbox = Arc::new(Self {
            dispatch: Arc::clone(owner.dispatch()),
            inner: owner.dispatch().transport(),
            clock: Arc::clone(&w.clock),
            sent: Mutex::default(),
            to_push: Mutex::default(),
        });
        w.router
            .add(origin, Arc::clone(&inbox) as Arc<dyn Transport>);
        inbox
    }

    /// Whether each message sent to it since the last call asks for a push, in their order.
    pub(crate) fn pushes(&self) -> Vec<bool> {
        std::mem::take(&mut *self.sent.lock().unwrap())
    }

    /// How many messages it refused.
    fn refused(&self) -> usize {
        let counts = self.to_push.lock().unwrap();
        let over = |count: &usize| count.saturating_sub(PUSHED_PER_MINUTE);
        counts.values().map(over).sum()
    }
}

impl Transport for Inbox {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        if request.method == "POST" && request.path_and_query.contains("/inbox") {
            let push = parse_header(&request.body).unwrap().notify;
            self.sent.lock().unwrap().push(push);
            if push {
                let mut counts = self.to_push.lock().unwrap();
                let count = counts.entry(self.clock.now_ms() / MINUTE_MS).or_default();
                *count += 1;
                if *count > PUSHED_PER_MINUTE {
                    self.dispatch.fail_next(Fault::Error {
                        path: "/inbox".into(),
                        code: ErrorCode::RateLimited,
                        current: Value::Null,
                    });
                }
            }
        }
        self.inner.send(request)
    }
}

#[tokio::test]
async fn test_pushes_are_asked_for_by_the_kind_and_never_by_a_resend() {
    let w = World::new();
    let mut wallet = sender(&w).await;
    let mut shop = shop_on(&w, handling(), store()).await;
    let to_alice = Inbox::of(&w, &w.alice, ALICE_ORIGIN);
    let to_bob = Inbox::of(&w, &w.bob, BOB_ORIGIN);

    let request = draft("1", w.clock.now_ms());
    let request = request_from(&mut shop, w.alice_id(), request).await;
    assert_eq!(to_alice.pushes(), [true]);

    // The payer's acceptance and its proof.
    wallet.receive(None).await.unwrap();
    let paid = Box::pin(wallet.pay_request(&request, PayOptions::default())).await;
    let paid = paid.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(to_bob.pushes(), [false, false]);

    // An extension's message is the extension's.
    let kind = offer();
    let sent = wallet.send_extension(w.bob_id(), &kind, Vec::new(), body(1));
    sent.await.unwrap();
    assert_eq!(to_bob.pushes(), [true]);

    // A cancellation ends what the payer was asked for.
    let second = draft("1", w.clock.now_ms());
    let second = request_from(&mut shop, w.alice_id(), second).await;
    assert_eq!(to_alice.pushes(), [true]);
    let sales = shop.payee_activity().await.unwrap();
    let mut sales = sales.into_iter();
    let second = sales.find(|sale| sale.request_hash == Some(second.request_hash));
    let record = second.unwrap().record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    assert_eq!(to_alice.pushes(), [true]);

    // A phone that joined since asks for the request, which was pushed when it was new.
    let mut phone = w.wallet("phone").await;
    w.clock.advance_ms(11 * MINUTE_MS);
    let ask = ResendSelection::default().with_request_hashes(vec![request.request_hash]);
    phone.request_resend(w.bob_id(), ask).await.unwrap();
    assert_eq!(to_bob.pushes(), [false]);
    shop.receive(None).await.unwrap();
    assert_eq!(to_alice.pushes(), [false]);
}

/// The acceptance and the proof of each are twice the messages that may be pushed in a minute.
#[tokio::test]
async fn test_pushes_leave_room_for_twenty_automatic_payments_in_a_minute() {
    let (w, mut wallet, mut shop, allowance) = Box::pin(first_grant()).await;
    w.rail.set_history_payer(wallet.identity());
    let to_alice = Inbox::of(&w, &w.alice, ALICE_ORIGIN);
    let to_bob = Inbox::of(&w, &w.bob, BOB_ORIGIN);
    // From the start of a minute, a second for each payment.
    w.clock
        .set_ms((w.clock.now_ms() / MINUTE_MS + 1) * MINUTE_MS);
    let mut requests = Vec::new();
    for _ in 0..PUSHED_PER_MINUTE {
        let request = draft("1", w.clock.now_ms());
        requests.push(Box::pin(request_from(&mut shop, w.alice_id(), request)).await);
    }
    Box::pin(wallet.receive(None)).await.unwrap();
    for request in &requests {
        let paid = Box::pin(wallet.pay_under_allowance(request, &allowance)).await;
        let paid = paid.outcome.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        w.clock.advance_ms(1_000);
    }

    let read = Box::pin(shop.receive(None)).await.unwrap();
    let arrived = |wanted: Kind| {
        let events = read.report.events.iter();
        let is_kind = |event: &&AppEvent| matches!(event, AppEvent::MessageReceived { kind, .. } if kind == wanted.as_str());
        events.filter(is_kind).count()
    };
    assert_eq!((to_alice.refused(), to_bob.refused()), (0, 0));
    assert_eq!(to_bob.pushes().len(), 2 * requests.len());
    let arrived = [Kind::PaymentRequestAcceptance, Kind::PaymentProof].map(arrived);
    assert_eq!(arrived, [requests.len(); 2]);

    // A new Allowance offer asks the user for something. A minute on, there is room for it.
    w.clock.advance_ms(MINUTE_MS);
    to_alice.pushes();
    let offer = shop.propose_allowance(wallet.identity(), AllowanceRole::Allowee, terms());
    Box::pin(offer).await.unwrap();
    assert_eq!(to_alice.pushes(), [true]);
}
