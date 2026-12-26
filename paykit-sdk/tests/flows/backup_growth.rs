//! What a finished payment adds to a recovery backup (`Paykit::backup`). A wallet uploads its
//! whole backup after its state changes, and where it keeps the backup takes only so much, so a
//! payment that adds many times what it has to say ends in a backup that can't be stored.

use paykit_sdk::{PayOptions, PayOutcome, PayeeStatus, Paykit};
use pubky_dispatch_client::clock::Clock;

use crate::common::{draft, request_from, World};

const MINUTE_MS: u64 = 60_000;

/// The most a finished payment may add on each side, in bytes of `PaykitBackup::to_bytes`: well
/// over what it adds, and well under the 18,000 and more that its signed messages take when a
/// backup holds them more than once or as they are.
const MOST_PER_PAYMENT: usize = 5_000;

async fn backup_size(app: &mut Paykit) -> usize {
    app.backup().await.unwrap().to_bytes().unwrap().len()
}

/// `count` requests, each paid, confirmed and with its receipt read.
async fn payments(w: &World, wallet: &mut Paykit, shop: &mut Paykit, count: usize) {
    for _ in 0..count {
        w.clock.advance_ms(MINUTE_MS);
        let request = request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let paid = wallet.pay_request(&request, PayOptions::default()).await;
        assert!(matches!(paid.outcome.unwrap(), PayOutcome::Paid { .. }));
        shop.receive(None).await.unwrap();
        let sales = shop.payee_activity().await.unwrap();
        let sale = sales
            .iter()
            .find(|sale| sale.status == PayeeStatus::ProofReceived);
        let confirmed = shop.confirm_payment(&sale.unwrap().record).await.unwrap();
        assert!(confirmed.is_some());
        wallet.receive(None).await.unwrap();
    }
}

#[tokio::test]
async fn test_backup_grows_little_with_each_finished_payment() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.labelled_shop("shop1", "shop1").await;
    // The first ones add what is there once, such as the other side's certificate.
    payments(&w, &mut wallet, &mut shop, 5).await;
    let before = (backup_size(&mut wallet).await, backup_size(&mut shop).await);
    let count = 15;
    payments(&w, &mut wallet, &mut shop, count).await;
    let after = (backup_size(&mut wallet).await, backup_size(&mut shop).await);
    let payer = (after.0 - before.0) / count;
    let payee = (after.1 - before.1) / count;
    assert!(
        payer < MOST_PER_PAYMENT && payee < MOST_PER_PAYMENT,
        "a payment adds {payer} bytes to the payer's backup and {payee} to the payee's"
    );
}
