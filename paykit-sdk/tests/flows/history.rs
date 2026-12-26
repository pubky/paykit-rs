//! Records that moved to the Homeserver (Paykit spec 6.1): what an app does that finds none where
//! one may have moved, or a copy whose record is deleted, on the payer's side and the payee's,
//! with the move at every step, and after restores and provider losses.

mod after_restore;
mod finished;
mod format;
mod guards;
mod look_up;
mod losses;
mod move_order;
mod mover;
mod payee;
mod payer;
mod periods;
mod random;
mod receipts;
pub(crate) mod shown;

use std::sync::{Arc, Mutex};

use paykit_lib::derive::natural_key;
use paykit_sdk::{HistoryWork, PayOptions, PayOutcome, Paykit, PaymentDoubt, Refusal, RequestRef};
use pubky_dispatch_client::app::{HistoryHomeserver, HomeserverReader, HomeserverWriter};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::testing::TestHomeserver;
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::DAY_MS;
use serde_json::json;

use crate::common::{store, World};
use format::{Kind, Side};
use mover::{Dated, Mover};

/// How old a subject has to be before a record of it may have moved.
const OLD_MS: u64 = 30 * DAY_MS;

/// How much later a record of today, with a deadline a day from now, has moved.
const MONTH_MS: u64 = 32 * DAY_MS;

/// A request bob signed for alice, which her apps get when a test delivers it.
struct Sent {
    plaintext: MessagePlaintext,
    request: RequestRef,
    /// Its date.
    at_ms: u64,
    /// The end of its deadlines, if it has one.
    until_ms: Option<u64>,
}

impl Sent {
    /// Bob signs a request with `reference` now, payable up to `until_ms`, if to any time.
    fn new(w: &World, reference: &str, until_ms: Option<u64>) -> Self {
        let body = json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": reference,
            "proposal_expires_at": until_ms.map(pubky_dispatch_core::time::rfc3339),
            "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
        });
        let body = body.as_object().unwrap().clone();
        let kind = "paykit.payment_request";
        let plaintext = w.sign_as(&w.bob, "shop", &w.alice, kind, Vec::new(), body);
        let request = RequestRef {
            payee: w.bob_id(),
            request_hash: plaintext.hash(),
        };
        let at_ms = w.clock.now_ms();
        Self {
            plaintext,
            request,
            at_ms,
            until_ms,
        }
    }

    /// It comes to alice's `wallet` now, the first time or again, and the wallet reads it.
    async fn comes_to(&self, w: &World, wallet: &mut Paykit) {
        // Under the shop's renewed certificate, if it has one: its first may have run out.
        let shop = w.bob.identity().app_keys("shop").app_id_bytes();
        let shop = w.bob.dispatch().app(&shop);
        let cert = shop.renewed.or(shop.cert).unwrap();
        let (to, targets) = (w.alice.dispatch(), [wallet.app_id()]);
        to.send_plaintext(w.bob_id(), &cert, &self.plaintext, &targets)
            .unwrap();
        read(wallet).await;
    }

    /// The payee cancels it, or else the user of `wallet` rejects it.
    async fn stop(&self, w: &World, wallet: &mut Paykit, by_payee: bool) {
        if !by_payee {
            wallet.reject_request(&self.request, None).await.unwrap();
            return;
        }
        w.inject(
            &w.bob,
            "shop",
            &w.alice,
            &[wallet.app_id()],
            "paykit.payment_request_cancellation",
            vec![self.request.request_hash],
            serde_json::Map::new(),
        );
        read(wallet).await;
    }

    /// The payer's record of it, and when it was over: at the deadline of an attempt on it, the
    /// millisecond after the last it can be paid in (Paykit wire 4.5).
    fn payer_record(&self, mover: &Mover) -> Dated {
        let over_ms = self.until_ms.map_or(self.at_ms, |until| until + 1);
        (mover.key(&self.natural_key()), over_ms)
    }

    fn natural_key(&self) -> Vec<u8> {
        natural_key::request_record(&self.request.payee, &self.request.request_hash)
    }
}

/// `app` reads its feed to the end.
async fn read(app: &mut Paykit) {
    for _ in 0..100 {
        let summary = app.receive(None).await.unwrap();
        let ended = !summary.report.more && !summary.report.stopped;
        if ended && summary.records_unlisted.is_none() {
            return;
        }
    }
    panic!("the feed doesn't end");
}

/// The host is idle: `app` does what it has to do at the user's Homeserver, and moves what is
/// finished.
pub(crate) async fn idle(w: &World, app: &mut Paykit) {
    idle_at(&*w.homeserver, app).await;
}

/// [`idle`], with `homeserver` for the user's.
async fn idle_at(homeserver: &dyn HistoryHomeserver, app: &mut Paykit) {
    read(app).await;
    works(homeserver, app, HistoryWork::idle()).await;
}

/// `app` does `work` at `homeserver`.
async fn works(homeserver: &dyn HistoryHomeserver, app: &mut Paykit, mut work: HistoryWork) {
    while let Some(step) = app.next_history_step(&mut work).await.unwrap() {
        let answer = step.run(homeserver).await;
        app.finish_history_step(&mut work, answer).await.unwrap();
    }
}

/// What the Homeserver says to an app that asks for a file in one of the history folders.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Folder {
    /// The app's approval doesn't have the folder.
    NotApproved,
    /// No answer comes.
    Away,
    /// What is there.
    There,
}

/// The Homeserver for an app that can't read the history folders, while the rest is there.
struct NoFolder {
    homeserver: Arc<TestHomeserver>,
    says: Mutex<Folder>,
    /// The path of a file it doesn't answer for.
    held_back: Mutex<Option<String>>,
    /// What the app asked for in the folders.
    asked: Mutex<Vec<String>>,
}

impl NoFolder {
    /// The app's approval doesn't have the folders.
    fn of(w: &World) -> Arc<Self> {
        Arc::new(Self {
            homeserver: Arc::clone(&w.homeserver),
            says: Mutex::new(Folder::NotApproved),
            held_back: Mutex::default(),
            asked: Mutex::default(),
        })
    }

    /// It says `folder` from now on.
    fn says(&self, folder: Folder) {
        *self.says.lock().unwrap() = folder;
    }

    /// It doesn't answer for the file at `path` from now on.
    fn holds_back(&self, path: String) {
        *self.held_back.lock().unwrap() = Some(path);
    }

    /// Whether the app ever asked for a file in one of the folders.
    fn asked(&self) -> bool {
        !self.asked.lock().unwrap().is_empty()
    }

    /// How often it asked for a file with records of `side`.
    fn files_asked(&self, side: &Side) -> usize {
        let folder = side.folder(Kind::Records);
        let asked = self.asked.lock().unwrap();
        asked
            .iter()
            .filter(|path| path.starts_with(&folder))
            .count()
    }
}

impl NoFolder {
    /// The answer to a call at `path`: the one of the Homeserver, `there`, unless the path is in
    /// a history folder that says something else.
    fn answer<'a, T: Send + 'a>(
        &'a self,
        path: &str,
        there: impl FnOnce(&'a TestHomeserver) -> BoxFuture<'a, Result<T, TransportError>>,
    ) -> BoxFuture<'a, Result<T, TransportError>> {
        if !path.contains("/history/") {
            return there(&self.homeserver);
        }
        self.asked.lock().unwrap().push(path.to_owned());
        let is_held_back = self.held_back.lock().unwrap().as_deref() == Some(path);
        let folder = *self.says.lock().unwrap();
        match folder {
            _ if is_held_back => Box::pin(async { Err(TransportError::Timeout) }),
            Folder::NotApproved => Box::pin(async { Err(TransportError::Refused("403".into())) }),
            Folder::Away => Box::pin(async { Err(TransportError::Timeout) }),
            Folder::There => there(&self.homeserver),
        }
    }
}

impl HomeserverReader for NoFolder {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        self.answer(&path.clone(), |there| there.get(identity, path, limit_ms))
    }
}

impl HomeserverWriter for NoFolder {
    fn put(
        &self,
        identity: [u8; 32],
        path: String,
        bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<(), TransportError>> {
        self.answer(&path.clone(), |there| {
            HomeserverWriter::put(there, identity, path, bytes)
        })
    }

    fn delete(
        &self,
        identity: [u8; 32],
        path: String,
    ) -> BoxFuture<'_, Result<(), TransportError>> {
        self.answer(&path.clone(), |there| there.delete(identity, path))
    }
}

impl HistoryHomeserver for NoFolder {
    fn list(
        &self,
        identity: [u8; 32],
        folder: String,
    ) -> BoxFuture<'_, Result<Vec<String>, TransportError>> {
        self.answer(&folder.clone(), |there| there.list(identity, folder))
    }

    fn is_current(&self, identity: [u8; 32]) -> BoxFuture<'_, Result<bool, TransportError>> {
        self.homeserver.is_current(identity)
    }
}

/// Alice's wallet `name`, with `homeserver` for one.
async fn wallet_at(w: &World, name: &str, homeserver: Arc<NoFolder>) -> Paykit {
    let kept = store();
    let app_id = w.wallet_on(name, Arc::clone(&kept)).await.app_id();
    w.load_with_homeserver(&w.alice, kept, app_id, homeserver)
        .await
}

/// Bob's shop sells to alice, whose wallet has read all there is: day 0.
async fn day_0() -> (World, Paykit, Paykit) {
    let w = World::new();
    let shop = w.shop().await;
    let wallet = w.wallet("wallet").await;
    (w, shop, wallet)
}

/// A month on, when another own app of alice moved a request of today that nobody paid. So her
/// payer side has a history record, and it lists none of the test's own requests.
async fn a_month_on(w: &World, wallet: &mut Paykit) -> Mover {
    let other = Sent::new(w, "another", Some(w.clock.now_ms() + DAY_MS));
    other.comes_to(w, wallet).await;
    let mover = Mover::join(w, &w.alice, "mover", Side::Payer, wallet);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[other.payer_record(&mover)]);
    read(wallet).await;
    mover
}

/// `wallet` pays `request` without its user: whether it was paid.
async fn pays_by_itself(wallet: &mut Paykit, request: &RequestRef) -> bool {
    let options = PayOptions::default();
    let result = wallet.pay_request_automatically(request, options).await;
    matches!(result.outcome, Ok(PayOutcome::Paid { .. }))
}

/// The user pays `request` at `wallet` by hand, without having seen any doubt.
async fn by_hand(w: &World, wallet: &mut Paykit, request: &RequestRef) -> Result<(), Refusal> {
    by_hand_over(&*w.homeserver, wallet, request, PayOptions::default()).await
}

/// [`by_hand`], with `options`, and `homeserver` for the user's.
async fn by_hand_over(
    homeserver: &dyn HistoryHomeserver,
    wallet: &mut Paykit,
    request: &RequestRef,
    options: PayOptions,
) -> Result<(), Refusal> {
    works(homeserver, wallet, HistoryWork::before(*request, None)).await;
    match wallet.pay_request(request, options).await.outcome {
        Ok(outcome) => {
            assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
            Ok(())
        }
        Err(error) => Err(error
            .refusal()
            .unwrap_or_else(|| panic!("{error:?}"))
            .clone()),
    }
}

/// The doubt `refused` shows the user, who may pay over it.
fn doubt(refused: Result<(), Refusal>) -> PaymentDoubt {
    match refused {
        Err(Refusal::MayBePaid {
            doubt: Some(doubt), ..
        }) => *doubt,
        other => panic!("{other:?}"),
    }
}

/// How often money moved at all.
fn payments(w: &World) -> u64 {
    w.rail.all_executions().values().sum()
}
