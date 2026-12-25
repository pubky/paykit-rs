//! Requests of any date, sent again, paid, proved late and moved in any order, on apps that are
//! off for weeks, restored from old backups or joined late, with a Homeserver that comes and
//! goes: money moves once for each request, and is credited once.

use std::sync::Arc;

use paykit_sdk::{AppScopes, PayOptions, PayOutcome, Paykit, PaykitBackup, RequestStatus};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::ScriptedDispatch;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::DAY_MS;

use super::format::{Name, Side};
use super::losses::{comes_after_the_loss, joins, paying};
use super::mover::{Mover, MOVES_AFTER_MS};
use super::payee::Sale;
use super::payer::{renew_shop, restored};
use super::{idle, payments, pays_by_itself, read, wallet_at, NoFolder, Sent, OLD_MS};
use crate::common::{FinishRestore, World};
use crate::credit_once::selling;
use crate::provider_loss::{declare_loss, follow_loss};

/// An order of steps that the seed alone gives, by an xorshift generator.
struct Order(u64);

impl Order {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    /// The next choice, below `n`.
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % n
    }
}

/// One of alice's wallets, with the last backup it made.
struct Device {
    app: Paykit,
    backup: PaykitBackup,
}

impl Device {
    async fn new(mut app: Paykit) -> Self {
        let backup = app.backup().await.unwrap();
        Self { app, backup }
    }
}

/// A request of bob's in a random order, and whether alice has paid it.
struct Asked {
    sent: Sent,
    paid: bool,
}

/// Alice's side of one order.
struct Buying {
    w: World,
    devices: Vec<Device>,
    mover: Mover,
    asked: Vec<Asked>,
    joined: usize,
    /// After a provider loss, the service she uses since and the last index from before.
    next: Option<(Arc<ScriptedDispatch>, Option<Name>)>,
    /// Since when these devices are there.
    since_ms: u64,
}

impl Buying {
    /// She has these `wallets` first.
    async fn new(w: World, wallets: [Paykit; 2]) -> Self {
        w.shop().await;
        let mut devices = Vec::new();
        for wallet in wallets {
            devices.push(Device::new(wallet).await);
        }
        let mover = Mover::join(&w, &w.alice, "mover-0", Side::Payer, &devices[0].app);
        Self {
            since_ms: w.clock.now_ms(),
            w,
            devices,
            mover,
            asked: Vec::new(),
            joined: 2,
            next: None,
        }
    }

    async fn join(&mut self) {
        let name = format!("wallet-{}", self.joined);
        self.joined += 1;
        let app = match &self.next {
            Some((next, _)) => joins(&self.w, next, &name, paying()).await,
            None => self.w.wallet(&name).await,
        };
        self.devices.push(Device::new(app).await);
    }

    /// Bob asks for a payment, and the request comes to device `on`.
    async fn asks(&mut self, on: usize) {
        let reference = format!("request-{}", self.asked.len());
        let sent = Sent::new(&self.w, &reference, None);
        self.asked.push(Asked { sent, paid: false });
        self.comes(on, self.asked.len() - 1).await;
    }

    /// Request `index` comes to device `on`, the first time or again.
    async fn comes(&mut self, on: usize, index: usize) {
        let app = &mut self.devices[on].app;
        let sent = &self.asked[index].sent;
        match &self.next {
            Some((next, _)) => {
                comes_after_the_loss(&self.w, next, "shop", app, &sent.plaintext).await;
            }
            None => sent.comes_to(&self.w, app).await,
        }
    }

    /// Her provider is lost, and with it one of the devices, if `one`. The others bring what
    /// they have to the next service.
    async fn is_lost(&mut self, one: Option<usize>) {
        let root = self.mover.root();
        let next = declare_loss(&self.w);
        let now_ms = self.w.clock.now_ms();
        self.mover.goes_on_at(Arc::clone(&next), now_ms);
        if let Some(one) = one {
            self.devices.remove(one);
        }
        for device in &mut self.devices {
            follow_loss(&mut device.app).await;
        }
        self.next = Some((next, root));
    }

    /// Every record that holds alice's proof and is old enough moves, as long as the service
    /// allows its delete.
    fn moves(&self) {
        let now = self.w.clock.now_ms();
        for asked in self.asked.iter().filter(|asked| asked.paid) {
            let record = asked.sent.payer_record(&self.mover);
            let due = self.mover.due_ms(&record).is_some_and(|due| due <= now);
            if due {
                let before = self.next.as_ref().and_then(|(_, root)| *root);
                self.mover.run_joining(&[record], before);
            }
        }
    }

    /// More than a year on, the user has other devices, and the service has forgotten every
    /// claim of before.
    async fn years_on(&mut self) {
        self.w.clock.advance_ms(401 * DAY_MS);
        renew_shop(&self.w);
        self.since_ms = self.w.clock.now_ms();
        self.devices.clear();
        self.join().await;
        let name = format!("mover-{}", self.joined);
        let reader = &self.devices[0].app;
        self.mover = Mover::join(&self.w, &self.w.alice, &name, Side::Payer, reader);
    }

    /// Whether the certificates of these devices, which last a year, still have a month.
    fn is_young(&self) -> bool {
        self.w.clock.now_ms() - self.since_ms < 330 * DAY_MS
    }

    /// Device `on` pays request `index`, by itself or as its user asks it to, who confirms no
    /// doubt.
    async fn pays(&mut self, on: usize, index: usize, alone: bool, order: u64) {
        let device = &mut self.devices[on];
        let asked = &mut self.asked[index];
        let before = payments(&self.w);
        let paid = match alone {
            true => pays_by_itself(&mut device.app, &asked.sent.request).await,
            false => {
                let paid = device
                    .app
                    .pay_request(&asked.sent.request, PayOptions::default());
                matches!(paid.await.outcome, Ok(PayOutcome::Paid { .. }))
            }
        };
        assert_eq!(payments(&self.w) - before, u64::from(paid));
        assert!(!(paid && asked.paid), "seed {order}: request {index} twice");
        asked.paid |= paid;
    }
}

#[tokio::test]
async fn test_history_no_order_pays_a_request_twice() {
    for seed in 1..=10 {
        let mut order = Order::new(seed);
        let w = World::new();
        let wallets = [w.wallet("wallet-0").await, w.wallet("wallet-1").await];
        let mut all = Buying::new(w, wallets).await;
        for _ in 0..70 {
            let on = order.next(all.devices.len());
            match order.next(16) {
                0..=2 => all.asks(on).await,
                3..=5 if !all.asked.is_empty() => {
                    let index = order.next(all.asked.len());
                    all.comes(on, index).await;
                }
                6..=9 if !all.asked.is_empty() => {
                    let index = order.next(all.asked.len());
                    let alone = order.next(2) == 0;
                    all.pays(on, index, alone, seed).await;
                }
                10 => {
                    let device = &mut all.devices[on];
                    device.backup = device.app.backup().await.unwrap();
                }
                11 => {
                    let backup = all.devices[on].backup.clone();
                    // A restore needs the user's `identity.json`.
                    all.w.homeserver.set_down(false);
                    let mut app = restored(&all.w, &all.w.alice, &backup).await;
                    read(&mut app).await;
                    app.finish_restore().await.unwrap();
                    all.devices[on] = Device { app, backup };
                }
                12 if all.devices.len() < 4 => all.join().await,
                13 => all.w.homeserver.set_down(order.next(3) == 0),
                14 if order.next(6) == 0 || !all.is_young() => all.years_on().await,
                _ if !all.is_young() => {}
                _ => {
                    let days = 1 + order.next(20) as u64;
                    all.w.clock.advance_ms(days * DAY_MS);
                    all.w.homeserver.set_down(false);
                    all.moves();
                    idle(&all.w, &mut all.devices[0].app).await;
                }
            }
        }
        all.w.homeserver.set_down(false);
        let paid = all.asked.iter().filter(|asked| asked.paid).count();
        assert_eq!(payments(&all.w), paid as u64, "seed {seed}");
        assert!(paid > 0, "seed {seed}");
        // Whoever reads everything now shows none of the paid ones as open.
        let mut last = all.w.wallet("last").await;
        idle(&all.w, &mut last).await;
        for asked in all.asked.iter().filter(|asked| asked.paid) {
            asked.sent.comes_to(&all.w, &mut last).await;
            idle(&all.w, &mut last).await;
            let shown = last.request(&asked.sent.request).await.unwrap().status;
            assert_ne!(shown, RequestStatus::Open, "seed {seed}");
        }
    }
}

/// The provider is lost at some moment of such an order, often with one of the devices. The others
/// bring copies of any age and go on, new ones join, and nothing is paid twice.
#[tokio::test]
async fn test_history_no_order_with_a_loss_pays_a_request_twice() {
    for seed in 1..=10 {
        let mut order = Order::new(seed);
        let w = World::new();
        let wallets = [w.wallet("wallet-0").await, w.wallet("wallet-1").await];
        let mut all = Buying::new(w, wallets).await;
        let lost_at = 15 + order.next(25);
        for step in 0..60 {
            if step == lost_at {
                let one = (order.next(3) > 0).then(|| order.next(all.devices.len()));
                all.is_lost(one).await;
            }
            let on = order.next(all.devices.len());
            match order.next(12) {
                0..=1 => all.asks(on).await,
                2..=3 if !all.asked.is_empty() => {
                    let index = order.next(all.asked.len());
                    all.comes(on, index).await;
                }
                4..=7 if !all.asked.is_empty() => {
                    let index = order.next(all.asked.len());
                    let alone = order.next(2) == 0;
                    all.pays(on, index, alone, seed).await;
                }
                8 if all.devices.len() < 4 => all.join().await,
                _ if !all.is_young() => {}
                _ => {
                    let days = 1 + order.next(20) as u64;
                    all.w.clock.advance_ms(days * DAY_MS);
                    all.moves();
                    idle(&all.w, &mut all.devices[0].app).await;
                }
            }
        }
        let paid = all.asked.iter().filter(|asked| asked.paid).count();
        assert!(paid > 0, "seed {seed}");
        assert_eq!(payments(&all.w), paid as u64, "seed {seed}");
    }
}

/// Whatever moved before, a request of less than 30 days that nobody paid is paid by itself, and
/// no folder is asked, at a device that was never restored.
#[tokio::test]
async fn test_history_no_young_request_ever_waits_for_a_look_up() {
    for seed in 1..=10 {
        let mut order = Order::new(seed);
        let w = World::new();
        let folder = NoFolder::of(&w);
        let wallets = [
            wallet_at(&w, "wallet-0", Arc::clone(&folder)).await,
            wallet_at(&w, "wallet-1", Arc::clone(&folder)).await,
        ];
        let mut all = Buying::new(w, wallets).await;
        for index in 0..12 {
            let sent = Sent::new(&all.w, &format!("request-{index}"), None);
            all.w
                .clock
                .advance_ms(order.next(OLD_MS as usize - 1) as u64);
            let on = order.next(all.devices.len());
            sent.comes_to(&all.w, &mut all.devices[on].app).await;
            // Some are read by another device first.
            let on = order.next(all.devices.len());
            sent.comes_to(&all.w, &mut all.devices[on].app).await;
            all.asked.push(Asked { sent, paid: false });
            all.pays(on, index, true, seed).await;
            assert!(all.asked[index].paid, "seed {seed}: request {index} waits");
            all.moves();
            if !all.is_young() {
                break;
            }
        }
        assert!(!folder.asked(), "seed {seed}");
    }
}

/// One payment of bob's sales, by the settlement its proof names.
struct Sold {
    sale: Sale,
    record: [u8; 32],
    proof: MessagePlaintext,
    receipt: Option<String>,
}

/// Bob's apps get the proofs in any order, once or often, before and after the requests moved:
/// each payment is credited once, and none is lost.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_no_order_loses_a_payment_or_credits_it_twice() {
    for seed in 1..=10 {
        let mut order = Order::new(seed);
        let w = World::new();
        let shop = w.shop().await;
        let wallet = w
            .join(&w.alice, "wallet", AppScopes::new().pay().build().unwrap())
            .await;
        drop(wallet);
        let till = w.join(&w.bob, "till", selling()).await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        let mut apps = vec![shop, till];
        let mut sold: Vec<Sold> = Vec::new();
        for step in 0..60 {
            let on = order.next(apps.len());
            match order.next(10) {
                0..=2 => {
                    let sale = Sale::new(&w, &mut apps[on]).await;
                    let attempt = u8::try_from(sold.len() + 1).unwrap();
                    let proof = sale.paid(&w, &apps[on], attempt).await;
                    let (record, _) = sale.record(&mover);
                    sold.push(Sold {
                        sale,
                        record,
                        proof,
                        receipt: None,
                    });
                }
                3..=7 if !sold.is_empty() => {
                    let index = order.next(sold.len());
                    credits(&w, &mut apps[on], &mut sold[index], seed).await;
                }
                8 => w.homeserver.set_down(order.next(2) == 0),
                9 if apps.len() < 4 => {
                    let name = format!("till-{step}");
                    apps.push(w.join(&w.bob, &name, selling()).await);
                }
                _ => {
                    w.clock.advance_ms((1 + order.next(12) as u64) * DAY_MS / 2);
                    w.homeserver.set_down(false);
                    moves_sales(&w, &mover, &sold);
                }
            }
        }
        // In the end everybody can read everything, and every proof comes once more.
        w.homeserver.set_down(false);
        w.clock.advance_ms(MOVES_AFTER_MS);
        moves_sales(&w, &mover, &sold);
        for one in &mut sold {
            for app in &mut apps {
                credits(&w, app, one, seed).await;
            }
            assert!(one.receipt.is_some(), "seed {seed}: a payment is lost");
        }
    }
}

/// The proof of `one` comes to `app`, which credits what it can.
async fn credits(w: &World, app: &mut Paykit, one: &mut Sold, seed: u64) {
    w.deliver(&w.alice, "wallet", &w.bob, &[app.app_id()], &one.proof);
    read(app).await;
    idle(w, app).await;
    if let Ok(Some(receipt)) = app.confirm_payment(&one.record).await {
        let first = one.receipt.get_or_insert_with(|| receipt.clone());
        assert_eq!(*first, receipt, "seed {seed}: credited twice");
    }
}

/// The mover takes every sale that is over: credited, or past its deadline without a proof.
fn moves_sales(w: &World, mover: &Mover, sold: &[Sold]) {
    let now = w.clock.now_ms();
    for one in sold {
        let record = one.sale.record(mover);
        let due = mover.due_ms(&record).is_some_and(|due| due <= now);
        if due && (one.receipt.is_some() || !mover.has_proof(&one.record)) {
            mover.run(&[record]);
        }
    }
}
