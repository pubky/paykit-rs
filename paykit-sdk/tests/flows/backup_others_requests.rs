//! An app's recovery backup holds its own requests, and not those that other apps of the identity
//! sent under a label: a plain `paykit_request` app reads the records of every label (Paykit spec
//! 3.1), so a seller's wallet keeps the receipts of all orders their shop's server manages. What refuses a second
//! credit of a settlement stays in the backup, whoever credited it first (Paykit spec 6,
//! "Verified receipts"; 8.1 step 4).

use std::collections::BTreeSet;
use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::Label;
use paykit_sdk::{
    AppScopes, PayeeStatus, Paykit, PaykitBackup, PaykitConfig, Rail, ReceiptDetails, RequestRef,
    RequestedScopes,
};
use pubky_dispatch_client::app::{
    AppEvent, Collection as DispatchCollection, RecordTarget, UserConfirmed,
};
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::TestSigner;
use pubky_dispatch_core::enc::{b64, unb64, unb64_array};
use serde_json::Value;

use crate::common::{inject_raw_value, store, World};
use crate::credit_once::lookup::restored;
use crate::credit_once::{
    credited_without_a_mark, named, paid_period, paid_request, refused_as_credited_elsewhere,
    selling,
};
use crate::provider_loss::{declare_loss, follow_loss};

const BOLT11: &str = "btc-lightning-bolt11";
const BOLT12: &str = "btc-lightning-bolt12";
/// The settlements the wallet's own request, the server's order and its subscription's Billing
/// Period are paid in.
const OWN: [u8; 32] = [0x61; 32];
const ORDER: [u8; 32] = [0x62; 32];
const PERIOD: [u8; 32] = [0x63; 32];

pub(crate) type Records = BTreeSet<[u8; 32]>;

/// What a backup carries, or an app holds, of Paykit's rows, and the records the backup has a
/// seen mark for.
pub(crate) struct Carried {
    rows: Vec<(Vec<u8>, Vec<u8>)>,
    marks: Records,
}

impl Carried {
    pub(crate) async fn by(app: &mut Paykit) -> Self {
        let bytes = app.backup().await.unwrap().to_bytes().unwrap();
        let backup: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(backup["seen_marks_incomplete"], false);
        let layer = unb64(backup["layers"][0]["data"].as_str().unwrap()).unwrap();
        let marks = backup["seen_marks"].as_array().unwrap().iter();
        Self {
            rows: paykit_sdk::read_backup_layer(&layer).unwrap(),
            marks: marks
                .map(|mark| unb64_array(mark["key"].as_str().unwrap()).unwrap())
                .collect(),
        }
    }

    async fn held(app: &Paykit) -> Self {
        Self {
            rows: app.app().protocol_scan("paykit", b"").await.unwrap(),
            marks: Records::new(),
        }
    }

    fn under<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a (Vec<u8>, Vec<u8>)> {
        let under = move |row: &&(Vec<u8>, Vec<u8>)| row.0.starts_with(prefix.as_bytes());
        self.rows.iter().filter(under)
    }

    /// The records of the receipts kept.
    pub(crate) fn receipts(&self) -> Records {
        self.under("rc/")
            .map(|(_, value)| {
                let kept: Value = serde_json::from_slice(value).unwrap();
                unb64_array(kept["d"]["record"].as_str().unwrap()).unwrap()
            })
            .collect()
    }

    /// The records of the recurring requests kept.
    fn requests(&self) -> Records {
        self.under("rq/")
            .map(|(key, _)| unb64_array(std::str::from_utf8(&key[3..]).unwrap()).unwrap())
            .collect()
    }

    /// The records that a copy for the lists is kept of, on the payee's side.
    fn copies(&self) -> Records {
        let prefix = "cp/payee/";
        self.under(prefix)
            .map(|(key, _)| std::str::from_utf8(&key[prefix.len()..]).unwrap())
            .map(|key| unb64_array(key).unwrap())
            .collect()
    }

    /// What is kept of the settlements credited.
    fn settlements(&self) -> Vec<&(Vec<u8>, Vec<u8>)> {
        self.under("sm/").chain(self.under("sb/")).collect()
    }
}

pub(crate) fn labelled(label: &str) -> RequestedScopes {
    let label = Label::parse(label).unwrap();
    AppScopes::new().request_label(&label).build().unwrap()
}

/// Where alice's or bob's records of a `request` under the label `shop1` are.
fn order_target(payee: [u8; 32], request: &RequestRef) -> RecordTarget {
    let policy = Collection::PayeeActivity.policy(Some(&Label::parse("shop1").unwrap()));
    RecordTarget::new(
        DispatchCollection::new(Collection::PayeeActivity.name(), policy),
        &natural_key::request_record(&payee, &request.request_hash),
    )
}

/// The value of `record` in `app`'s copy.
async fn value_of(app: &Paykit, record: &[u8; 32]) -> Vec<u8> {
    let held = app.app().shared_record(record).await.unwrap().unwrap();
    held.content.value().unwrap().to_vec()
}

/// The request record of the one subscription `app` holds.
async fn subscription(app: &Paykit) -> [u8; 32] {
    let activity = app.payee_activity().await.unwrap();
    let recurring: Vec<_> = activity.iter().filter(|one| one.recurring).collect();
    assert_eq!(recurring.len(), 1);
    recurring[0].record
}

/// `app` sends `payer` a subscription, whose first Billing Period is paid in [`PERIOD`].
/// Returns the period's record as `app` lists it: under a label it has a key of its own.
async fn labelled_period(w: &World, app: &mut Paykit, payer: &mut Paykit) -> [u8; 32] {
    paid_period(w, app, payer, PERIOD).await;
    let activity = app.payee_activity().await.unwrap();
    let recurring = activity.iter().find(|one| one.recurring).unwrap();
    recurring.periods[0].record
}

/// Bob's wallet, which sends requests without a label, and his shop's server, which sends them
/// under one, and what alice paid each, all credited: `own` by the wallet, `order` and a
/// subscription's `period` by the server. The wallet, over `storage`, has read it all.
struct Orders {
    w: World,
    storage: Arc<dyn StateStore>,
    phone: Paykit,
    server: Paykit,
    wallet: Paykit,
    own: [u8; 32],
    order: [u8; 32],
    period: [u8; 32],
}

async fn orders() -> Orders {
    let w = World::new();
    let storage: Arc<dyn StateStore> = store();
    let config = PaykitConfig::default();
    let phone = w.join_with(&w.bob, "phone", selling(), config, Arc::clone(&storage));
    let mut phone = phone.await;
    let mut server = w.labelled_shop("server", "shop1").await;
    let mut wallet = w.wallet("wallet").await;
    let (_, own) = paid_request(&w, &mut phone, &mut wallet, BOLT11, OWN).await;
    let (_, order) = paid_request(&w, &mut server, &mut wallet, BOLT11, ORDER).await;
    let period = labelled_period(&w, &mut server, &mut wallet).await;
    assert!(phone.confirm_payment(&own).await.unwrap().is_some());
    for one in [order, period] {
        assert!(server.confirm_payment(&one).await.unwrap().is_some());
    }
    phone.receive(None).await.unwrap();
    Orders {
        w,
        storage,
        phone,
        server,
        wallet,
        own,
        order,
        period,
    }
}

/// A new phone of `signer`, restored from `backup` onto an empty store.
async fn new_phone(w: &World, signer: &TestSigner, backup: &PaykitBackup) -> Paykit {
    restored_unread(w, signer, store(), backup).await
}

/// `signer`'s app restored from `backup` onto `device`, with nothing read yet.
async fn restored_unread(
    w: &World,
    signer: &TestSigner,
    device: Arc<dyn StateStore>,
    backup: &PaykitBackup,
) -> Paykit {
    let rail = Arc::clone(&w.rail) as Arc<dyn Rail>;
    let env = w.env(signer, device);
    Box::pin(Paykit::restore(
        env,
        PaykitConfig::default(),
        backup,
        rail,
        w.timer(),
    ))
    .await
    .unwrap()
}

#[tokio::test]
async fn test_backup_others_requests_leaves_out_what_the_shops_server_manages() {
    let mut s = Box::pin(orders()).await;
    let subscription = subscription(&s.phone).await;
    let held = Carried::held(&s.phone).await;
    assert_eq!(held.receipts(), [s.own, s.order, s.period].into());
    assert_eq!(held.requests(), [subscription].into());
    assert!(held.under("sm/").count() >= 3);

    let carried = Carried::by(&mut s.phone).await;
    assert_eq!(carried.receipts(), [s.own].into());
    assert!(carried.requests().is_empty());
    assert!(carried.marks.contains(&s.own));
    for record in [s.order, subscription, s.period] {
        assert!(!carried.marks.contains(&record));
    }
    // What refuses a second credit of these settlements is all there, and the phone itself
    // keeps everything.
    assert_eq!(carried.settlements(), held.settlements());
    assert_eq!(Carried::held(&s.phone).await.rows, held.rows);

    // The server's own backup carries its requests, and none of the phone's, which it can't read.
    let servers = Carried::by(&mut s.server).await;
    assert_eq!(servers.receipts(), [s.order, s.period].into());
    assert_eq!(servers.requests(), [subscription].into());
    assert!(servers
        .marks
        .is_superset(&[s.order, subscription, s.period].into()));
}

/// Nobody has credited what alice paid the wallet and the server, and she accepted a subscription
/// of the server's: the wallet keeps a copy of each for its lists. Its backup has only that of its
/// own request. A new phone shows that one at once, and the server's once it has read the records.
#[tokio::test]
async fn test_backup_others_requests_leaves_out_their_copies() {
    let w = World::new();
    let mut phone = w.join(&w.bob, "phone", selling()).await;
    let mut server = w.labelled_shop("server", "shop1").await;
    let mut wallet = w.wallet("wallet").await;
    let (_, own) = paid_request(&w, &mut phone, &mut wallet, BOLT11, OWN).await;
    let (_, order) = paid_request(&w, &mut server, &mut wallet, BOLT11, ORDER).await;
    let period = labelled_period(&w, &mut server, &mut wallet).await;
    phone.receive(None).await.unwrap();
    let subscription = subscription(&phone).await;
    let of_the_server = [order, period, subscription];
    let held = Carried::held(&phone).await;
    assert_eq!(held.copies(), [own, order, period, subscription].into());
    let carried = Carried::by(&mut phone).await;
    assert_eq!(carried.copies(), [own].into());
    assert!(carried.marks.contains(&own));
    assert!(of_the_server.iter().all(|one| !carried.marks.contains(one)));
    let servers = Carried::by(&mut server).await;
    assert_eq!(servers.copies(), of_the_server.into());

    let before = phone.payee_activity().await.unwrap();
    let backup = phone.backup().await.unwrap();
    drop(phone);
    let mut phone = new_phone(&w, &w.bob, &backup).await;
    let now = phone.payee_activity().await.unwrap();
    let shown: Vec<_> = now.iter().map(|one| one.record).collect();
    assert_eq!((shown, now.complete), (vec![own], false));
    phone.receive(None).await.unwrap();
    crate::common::finish_listing(&mut phone).await;
    let now = phone.payee_activity().await.unwrap();
    assert!(now.complete);
    assert_eq!(now.entries, before.entries);
}

#[tokio::test]
async fn test_backup_others_requests_goes_by_the_app_that_sent_each() {
    // The wallet sends a request under a label itself, which its certificate doesn't name, and
    // is paid without a request, which has no label. Another app holds the server's label.
    let w = World::new();
    let label = Label::parse("shop2").unwrap();
    let config = PaykitConfig::default().with_selling_label(label);
    let mut phone = w
        .join_with(&w.bob, "shop", selling(), config, store())
        .await;
    let mut server = w.labelled_shop("server", "shop1").await;
    let mut till = w.labelled_shop("till", "shop1").await;
    let mut wallet = w.wallet("wallet").await;
    let (_, own) = paid_request(&w, &mut phone, &mut wallet, BOLT11, OWN).await;
    let (_, order) = paid_request(&w, &mut server, &mut wallet, BOLT11, ORDER).await;
    crate::waiting_proofs::paid(&w, &mut wallet, &mut phone).await;
    phone.receive(None).await.unwrap();
    let activity = phone.payee_activity().await.unwrap();
    assert!(activity
        .iter()
        .any(|one| one.record == own && one.label.as_deref() == Some("shop2")));
    let gift = activity.iter().find(|one| one.request_hash.is_none());
    let gift = gift.unwrap().record;
    for one in [own, gift] {
        assert!(phone.confirm_payment(&one).await.unwrap().is_some());
    }
    assert!(server.confirm_payment(&order).await.unwrap().is_some());
    phone.receive(None).await.unwrap();
    till.receive(None).await.unwrap();

    let held = Carried::held(&phone).await;
    assert_eq!(held.receipts(), [own, gift, order].into());
    let carried = Carried::by(&mut phone).await;
    assert_eq!(carried.receipts(), [own, gift].into());
    assert!(carried.marks.is_superset(&[own, gift].into()));
    assert!(!carried.marks.contains(&order));
    let carried = Carried::by(&mut till).await;
    assert_eq!(carried.receipts(), [order].into());
    assert!(carried.marks.contains(&order));
}

/// The seller stops the server and gives its label to the wallet, whose requests they are from
/// then on: the next backup carries them. The wallet takes its renewed certificate in a
/// receive or, with `late`, in a read of the client's, after which nothing but the backup comes.
async fn label_taken_over_carries_its_requests(late: bool) {
    let mut s = Box::pin(orders()).await;
    let subscription = subscription(&s.phone).await;
    let (old, app_id) = (s.phone.app().cert().clone(), s.phone.app_id());
    let renewed =
        crate::certificate::renew_for(&s.w, &s.w.bob, "phone", app_id, &labelled("shop1"), 1_000);
    crate::certificate::store_bundle_for(&s.w.bob, app_id, &renewed);
    crate::certificate::list_for(&s.w.bob, app_id, &old, &renewed);
    if late {
        s.phone.app_mut().receive(None).await.unwrap();
    } else {
        s.phone.receive(None).await.unwrap();
    }
    assert_eq!(s.phone.app().cert().hash(), renewed.hash());
    let carried = Carried::by(&mut s.phone).await;
    assert!(carried.receipts().is_superset(&[s.order, s.period].into()));
    assert_eq!(carried.requests(), [subscription].into());
    assert!(carried
        .marks
        .is_superset(&[s.order, subscription, s.period].into()));
}

#[tokio::test]
async fn test_backup_others_requests_label_taken_over_carries_its_requests() {
    Box::pin(label_taken_over_carries_its_requests(false)).await;
}

#[tokio::test]
async fn test_backup_others_requests_label_taken_over_just_before_carries_its_requests() {
    Box::pin(label_taken_over_carries_its_requests(true)).await;
}

#[tokio::test]
async fn test_backup_others_requests_store_put_back_keeps_every_receipt() {
    // A restore from the wallet's own store takes a backup of it, without the server's requests:
    // the wallet keeps those the store holds.
    let s = Box::pin(orders()).await;
    let held = Carried::held(&s.phone).await;
    let app_id = s.phone.app_id();
    drop(s.phone);
    let phone = Box::pin(Paykit::restore_from_store(
        s.w.env(&s.w.bob, s.storage),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&s.w.rail) as Arc<dyn Rail>,
        s.w.timer(),
    ))
    .await
    .unwrap();
    let kept = Carried::held(&phone).await;
    assert_eq!(kept.receipts(), [s.own, s.order, s.period].into());
    assert_eq!(kept.requests(), held.requests());
    assert!(kept.under("sm/").eq(held.under("sm/")));
}

#[tokio::test]
async fn test_backup_others_requests_receipt_whose_settlement_is_marked_for_another_order_stays() {
    // Two labelled apps, which don't read each other's records, credit one settlement each to
    // an order of its own: the till without a mark, then the server with one. The mark tells
    // of the server's credit alone, so the till's receipt stays.
    let w = World::new();
    let mut phone = w.join(&w.bob, "phone", selling()).await;
    let mut server = w.labelled_shop("server", "shop1").await;
    let mut till = w.labelled_shop("till", "shop2").await;
    let mut wallet = w.wallet("wallet").await;
    let (_, unmarked) = paid_request(&w, &mut till, &mut wallet, BOLT11, ORDER).await;
    credited_without_a_mark(&w.bob, &mut till, &unmarked).await;
    let (_, marked) = paid_request(&w, &mut server, &mut wallet, BOLT11, ORDER).await;
    assert!(server.confirm_payment(&marked).await.unwrap().is_some());
    phone.receive(None).await.unwrap();
    let held = Carried::held(&phone).await;
    assert_eq!(held.receipts(), [unmarked, marked].into());
    assert_eq!(held.under("sm/").count(), 1);
    let carried = Carried::by(&mut phone).await;
    assert_eq!(carried.receipts(), [unmarked].into());
    assert!(carried.marks.contains(&unmarked) && !carried.marks.contains(&marked));
}

#[tokio::test]
async fn test_backup_others_requests_receipt_that_alone_tells_of_its_credit_stays() {
    // The server credits a Billing Period without a settlement mark, an order in a settlement
    // the wallet's payment method can't name, and one whose record names another settlement than
    // that method does. Nothing but the receipt tells the wallet of all of each credit, so they
    // stay, the subscription's request with its period's. An order whose settlement is marked
    // goes.
    let w = World::new();
    let mut phone = w.join(&w.bob, "phone", selling()).await;
    let mut server = w.labelled_shop("server", "shop1").await;
    let mut wallet = w.wallet("wallet").await;
    let (_, order) = paid_request(&w, &mut server, &mut wallet, BOLT11, ORDER).await;
    let (_, unnamed) = paid_request(&w, &mut server, &mut wallet, BOLT12, OWN).await;
    let (request, renamed) = paid_request(&w, &mut server, &mut wallet, BOLT11, [0x64; 32]).await;
    let period = labelled_period(&w, &mut server, &mut wallet).await;
    for one in [order, unnamed, renamed] {
        assert!(server.confirm_payment(&one).await.unwrap().is_some());
    }
    let mut value: Value = serde_json::from_slice(&value_of(&server, &renamed).await).unwrap();
    value["settlement_id"] = b64(&named(&w, [0x65; 32])).into();
    let value = serde_json::to_vec(&value).unwrap();
    let target = order_target(w.bob_id(), &request);
    inject_raw_value(&w.bob, "server", &mut server, &target, &value).await;
    credited_without_a_mark(&w.bob, &mut server, &period).await;
    w.rail.settlement_not_now_on(BOLT12, true);
    phone.receive(None).await.unwrap();
    let subscription = subscription(&phone).await;
    let held = Carried::held(&phone).await;
    assert_eq!(held.receipts(), [order, unnamed, renamed, period].into());

    let carried = Carried::by(&mut phone).await;
    assert_eq!(carried.receipts(), [unnamed, renamed, period].into());
    assert_eq!(carried.requests(), [subscription].into());
    assert!(carried
        .marks
        .is_superset(&[unnamed, renamed, period, subscription].into()));
    assert!(!carried.marks.contains(&order));
}

#[tokio::test]
async fn test_backup_others_requests_receipt_that_another_settlement_finds_stays() {
    // The server's credited order also stood under a settlement that its proof isn't of, as
    // another own app wrote it. The wallet read both values: a restore in place of an earlier
    // backup lost the mark of the first, so it took the second too. Its receipt alone tells it of
    // both settlements, whichever it read first, so the receipt stays, and a new phone credits
    // nothing in the other settlement. Nor does one that takes the earlier backup before it listed
    // a record, once the record says no more than the first credit: it keeps what it had.
    const OTHER: [u8; 32] = [0x64; 32];
    for other_first in [true, false] {
        let w = World::new();
        let device: Arc<dyn StateStore> = store();
        let config = PaykitConfig::default();
        let phone = w.join_with(&w.bob, "phone", selling(), config, Arc::clone(&device));
        let mut phone = phone.await;
        let early = phone.backup().await.unwrap();
        let mut server = w.labelled_shop("server", "shop1").await;
        let mut wallet = w.wallet("wallet").await;
        let (request, order) = paid_request(&w, &mut server, &mut wallet, BOLT11, ORDER).await;
        assert!(server.confirm_payment(&order).await.unwrap().is_some());
        let credited = value_of(&server, &order).await;
        let mut other: Value = serde_json::from_slice(&credited).unwrap();
        other["settlement_id"] = b64(&named(&w, OTHER)).into();
        let mut values = [serde_json::to_vec(&other).unwrap(), credited.clone()];
        if !other_first {
            values.reverse();
        }
        let target = order_target(w.bob_id(), &request);
        inject_raw_value(&w.bob, "server", &mut server, &target, &values[0]).await;
        phone.receive(None).await.unwrap();
        drop(phone);
        inject_raw_value(&w.bob, "server", &mut server, &target, &values[1]).await;
        let mut phone = restored(&w, &device, &early).await;
        let held = Carried::held(&phone).await;
        assert_eq!(held.receipts(), [order].into(), "{other_first}");
        let found = [held.under("rcs/").count(), held.under("rco/").count()];
        assert_eq!(found, [2, 1], "{other_first}");

        let backup = phone.backup().await.unwrap();
        let carried = Carried::by(&mut phone).await;
        assert_eq!(carried.receipts(), [order].into(), "{other_first}");
        assert!(carried.marks.contains(&order), "{other_first}");
        drop(phone);
        let mut phone = restored(&w, &store(), &backup).await;
        let (_, second) = paid_request(&w, &mut phone, &mut wallet, BOLT11, OTHER).await;
        refused_as_credited_elsewhere(&mut phone, &second).await;
        drop(phone);

        inject_raw_value(&w.bob, "server", &mut server, &target, &credited).await;
        let device: Arc<dyn StateStore> = store();
        drop(restored_unread(&w, &w.bob, Arc::clone(&device), &backup).await);
        let mut phone = restored(&w, &device, &early).await;
        let carried = Carried::by(&mut phone).await;
        assert_eq!(carried.receipts(), [order].into(), "{other_first}");
        refused_as_credited_elsewhere(&mut phone, &second).await;
    }
}

#[tokio::test]
async fn test_backup_others_requests_new_phone_reads_them_again() {
    // Nothing tells the host that something is missing: the records are where they were.
    let mut s = Box::pin(orders()).await;
    let backup = s.phone.backup().await.unwrap();
    let before = s.phone.payee_activity().await.unwrap();
    let mut phone = new_phone(&s.w, &s.w.bob, &backup).await;
    let read = phone.receive(None).await.unwrap();
    let incomplete = |event: &AppEvent| matches!(event, AppEvent::SeenMarksIncomplete { .. });
    assert!(!read.report.events.iter().any(incomplete));
    crate::common::finish_listing(&mut phone).await;
    let after = phone.payee_activity().await.unwrap();
    assert_eq!((before.left_out, after.left_out), (0, 0));
    let listed = |activity: &[paykit_sdk::PayeeActivity]| -> Vec<_> {
        let mut activity: Vec<_> = activity
            .iter()
            .map(|one| {
                let paid = one.periods.iter().filter(|p| p.receipt.is_some());
                (one.record, one.status.clone(), paid.count())
            })
            .collect();
        activity.sort_by_key(|(record, ..)| *record);
        activity
    };
    assert_eq!(listed(&after), listed(&before));
    assert_eq!(
        Carried::held(&phone).await.receipts(),
        [s.own, s.order, s.period].into()
    );
    let (_, again) = paid_request(&s.w, &mut phone, &mut s.wallet, BOLT11, ORDER).await;
    refused_as_credited_elsewhere(&mut phone, &again).await;
}

/// The records of the requests that `app` lists as credited.
async fn credited(app: &Paykit) -> Vec<[u8; 32]> {
    let activity = app.payee_activity().await.unwrap();
    let credited = activity.iter();
    let credited = credited.filter(|one| one.status == PayeeStatus::Receipted);
    credited.map(|one| one.record).collect()
}

/// The server credits an order, with a settlement mark or, as its user confirmed, without one.
/// The wallet reads it and takes a backup. Then alice's Dispatch is lost, and the wallet's
/// phone with it. On a new phone a request of the wallet's own, paid in the settlement of the
/// order, is never credited, whatever the user confirms. Nor is the order itself, uploaded as
/// it was before its credit. The phone lists it as credited while it has its receipt: from the
/// backup, where that alone tells of the credit, or once uploaded with it.
async fn not_credited_again_after_a_loss(marked: bool) {
    let w = World::new();
    let mut phone = w.join(&w.alice, "phone", selling()).await;
    let mut server = w.join(&w.alice, "server", labelled("shop1")).await;
    let pay = AppScopes::new().pay().build().unwrap();
    let mut wallet = w.join(&w.bob, "wallet", pay).await;
    wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    let (request, order) = paid_request(&w, &mut server, &mut wallet, BOLT11, ORDER).await;
    let before = value_of(&server, &order).await;
    let receipt = if marked {
        server.confirm_payment(&order).await.unwrap().unwrap()
    } else {
        credited_without_a_mark(&w.alice, &mut server, &order).await
    };
    phone.receive(None).await.unwrap();
    let carried = Carried::by(&mut phone).await;
    assert_eq!(carried.receipts().contains(&order), !marked);
    assert_eq!(carried.under("sm/").count(), usize::from(marked));
    let backup = phone.backup().await.unwrap();
    drop(phone);
    let after = value_of(&server, &order).await;

    declare_loss(&w);
    let mut phone = new_phone(&w, &w.alice, &backup).await;
    follow_loss(&mut phone).await;
    let kept: &[_] = if marked { &[] } else { &[order] };
    assert_eq!(credited(&phone).await, kept);
    crate::common::homeserver_copy(&mut wallet, &w.alice_id(), true).await;
    let (_, again) = paid_request(&w, &mut phone, &mut wallet, BOLT11, ORDER).await;
    refused_as_credited_elsewhere(&mut phone, &again).await;
    assert_eq!(credited(&phone).await, kept);

    follow_loss(&mut server).await;
    let target = order_target(w.alice_id(), &request);
    for (uploaded, with_receipt) in [(before, false), (after, true)] {
        let put = server.app_mut().put_record(&target, &uploaded, Vec::new());
        put.await.unwrap();
        phone.receive(None).await.unwrap();
        for details in [
            ReceiptDetails::new(),
            ReceiptDetails::new()
                .with_maybe_credited_confirmed(UserConfirmed::new())
                .with_unmarked_credit_confirmed(UserConfirmed::new()),
        ] {
            let credit = phone.confirm_payment_with(&order, details).await;
            let credit = credit.ok().flatten();
            assert_eq!(credit, with_receipt.then(|| receipt.clone()));
        }
        let shown: &[_] = if with_receipt { &[order] } else { kept };
        assert_eq!(credited(&phone).await, shown);
    }
}

#[tokio::test]
async fn test_backup_others_requests_order_marked_not_credited_again_after_a_loss() {
    Box::pin(not_credited_again_after_a_loss(true)).await;
}

#[tokio::test]
async fn test_backup_others_requests_order_without_a_mark_not_credited_again_after_a_loss() {
    Box::pin(not_credited_again_after_a_loss(false)).await;
}

/// The most an order of the shop server may add to the wallet's backup, in bytes of
/// `PaykitBackup::to_bytes`: its settlement's mark, its look-up rows and what the client keeps
/// of a message. With its receipt and seen mark it adds about 2,400.
const MOST_PER_ORDER: usize = 1_500;

#[tokio::test]
async fn test_backup_others_requests_grows_little_with_each_order_of_the_server() {
    let mut s = Box::pin(orders()).await;
    let count = 15;
    let mut sizes = Vec::new();
    for round in 0..2u8 {
        for n in 0..count {
            let settlement = [0x80 | (round << 4) | n; 32];
            let (_, order) =
                paid_request(&s.w, &mut s.server, &mut s.wallet, BOLT11, settlement).await;
            assert!(s.server.confirm_payment(&order).await.unwrap().is_some());
        }
        s.phone.receive(None).await.unwrap();
        sizes.push(s.phone.backup().await.unwrap().to_bytes().unwrap().len());
    }
    let order = (sizes[1] - sizes[0]) / usize::from(count);
    println!("an order adds {order} bytes to the wallet's backup");
    assert!(order < MOST_PER_ORDER, "an order adds {order} bytes");
    let carried = Carried::by(&mut s.phone).await;
    assert_eq!(carried.receipts(), [s.own].into());
    assert!(carried
        .marks
        .iter()
        .all(|record| b64(record) != b64(&s.order)));
}
