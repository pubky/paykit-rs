//! A recovery backup leaves out the rows of Paykit's local state that a restore makes anew, and
//! holds all others. The restored app has the index rows again, shows what it showed, and neither
//! pays nor credits anything a second time.

use std::collections::BTreeSet;
use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_sdk::{PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitConfig, Rail, Refusal};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::TestSigner;
use serde_json::Value;

use crate::allowance_executor::first_grant;
use crate::common::{draft, request_from, store, FinishRestore, World};
use crate::credit_once::{paid_request, payee_target, refused_as_credited_elsewhere};
use crate::history::shown::{all, difference};
use crate::period_payments::{by_policy, january, monthly, period_natural, subscribed_to};
use crate::restore::layer_of;

const ON: &str = "btc-lightning-bolt11";
const SETTLEMENT: [u8; 32] = [0x61; 32];

/// The families of rows, by the first part of their keys, that no backup has.
const LEFT_OUT: [&str; 31] = [
    "nl", "ml", "lc", "pp", "ro", "ld", "rm", "rr", "sl", "lr", "lu", "lt", "fg", "lf", "sv", "se",
    "dt", "hw", "ub", "ob", "eo", "jo", "rcr", "rcs", "rcu", "ur", "oc", "op", "oa", "pb", "rco",
];
/// Those of them that index what the backup or the shared records hold.
const INDEXES: [&str; 7] = ["jo", "rcr", "rcs", "oc", "op", "oa", "pb"];

type Rows = Vec<(Vec<u8>, Value)>;

async fn held(app: &Paykit) -> Rows {
    let rows = app.app().protocol_scan("paykit", b"").await.unwrap();
    let read = |row: Vec<u8>| serde_json::from_slice(&row).unwrap();
    rows.into_iter()
        .map(|(key, row)| (key, read(row)))
        .collect()
}

fn is_in(key: &[u8], families: &[&str]) -> bool {
    let family = key.split(|byte| *byte == b'/').next().unwrap();
    families.iter().any(|name| name.as_bytes() == family)
}

/// The rows of `family`, only their keys for the journal's index: a restore lists each as open.
fn index(rows: &Rows, family: &str) -> Rows {
    let of_family = rows.iter().filter(|(key, _)| is_in(key, &[family]));
    let row = |(key, value): &(Vec<u8>, Value)| match family {
        "jo" => (key.clone(), Value::Null),
        _ => (key.clone(), value.clone()),
    };
    of_family.map(row).collect()
}

/// A backup of `app`, which holds every row the app does but those left out.
async fn backed_up(app: &mut Paykit) -> PaykitBackup {
    let bytes = app.backup().await.unwrap().to_bytes().unwrap();
    let carried = layer_of(&serde_json::from_slice(&bytes).unwrap());
    let mut rows = held(app).await;
    rows.retain(|(key, _)| !is_in(key, &LEFT_OUT));
    assert!(!rows.is_empty());
    assert_eq!(carried, rows);
    PaykitBackup::from_bytes(&bytes).unwrap()
}

/// `signer`'s app restored from `backup` on a new device, once it is done with it.
async fn restored(w: &World, signer: &TestSigner, backup: &PaykitBackup) -> Paykit {
    let rail = Arc::clone(&w.rail) as Arc<dyn Rail>;
    let env = w.env(signer, store());
    let config = PaykitConfig::default();
    let restore = Paykit::restore(env, config, backup, rail, w.timer());
    let mut app = Box::pin(restore).await.unwrap();
    app.receive(None).await.unwrap();
    app.finish_restore().await.unwrap();
    app
}

/// A wallet paid a request and a Billing Period of a shop that credited both, holds another request
/// and the user's Allowance. Each app is lost and restored from a backup on a new device.
#[tokio::test]
async fn test_backup_rows_left_out_are_made_anew() {
    let (w, mut wallet, mut shop, _) = Box::pin(first_grant()).await;
    let subscribed = subscribed_to(&w, &mut shop, &mut wallet, monthly());
    let (monthly, _) = Box::pin(subscribed).await;
    let period = by_policy(&mut wallet, &monthly, january()).await;
    assert!(matches!(period, Ok(PayOutcome::Paid { .. })), "{period:?}");
    shop.receive(None).await.unwrap();
    let paid = paid_request(&w, &mut shop, &mut wallet, ON, SETTLEMENT);
    let (paid, credited) = Box::pin(paid).await;
    let january_of = payee_target(
        Collection::PayeeActivity,
        &period_natural(&monthly, january()),
    );
    let january_of = shop.app().record_key(&january_of).unwrap();
    for record in [credited, january_of] {
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    }
    let open = draft("2", w.clock.now_ms());
    let open = request_from(&mut shop, wallet.identity(), open).await;
    wallet.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();

    let requests = [monthly, paid, open];
    let mut had = BTreeSet::new();
    for (signer, app) in [(&w.bob, &mut shop), (&w.alice, &mut wallet)] {
        let backup = Box::pin(backed_up(app)).await;
        let before = (all(app, &requests).await, held(app).await);
        *app = restored(&w, signer, &backup).await;
        let mut now = (all(app, &requests).await, held(app).await);
        now.0.payments_as_before(&before.0);
        let changed = difference(&before.0, &now.0);
        assert!(changed.is_none(), "{}", changed.unwrap());
        for family in INDEXES {
            let rows = index(&before.1, family);
            assert_eq!(index(&now.1, family), rows, "{family}");
            had.extend((!rows.is_empty()).then_some(family));
        }
    }
    assert_eq!(had, INDEXES.into(), "a family that neither app held");

    let again = wallet.pay_request(&paid, PayOptions::default()).await;
    let again = again.outcome.unwrap_err();
    assert_eq!(again.refusal(), Some(&Refusal::AlreadyPaid));
    let again = by_policy(&mut wallet, &monthly, january()).await;
    let again = again.unwrap_err();
    assert_eq!(again.refusal(), Some(&Refusal::AlreadyPaid));
    let second = paid_request(&w, &mut shop, &mut wallet, ON, SETTLEMENT);
    let (_, second) = Box::pin(second).await;
    refused_as_credited_elsewhere(&mut shop, &second).await;
}
