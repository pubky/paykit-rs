//! Two wallets of the same seller confirm the same invoice settlement.
#![recursion_limit = "256"]

#[path = "settlement_credit/first_handoff.rs"]
mod first_handoff;
#[path = "settlement_credit/quota.rs"]
mod quota;
#[path = "settlement_credit/reused_proof.rs"]
mod reused_proof;

use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use paykit_lib::bodies::RequestDestination;
use paykit_lib::collections::Collection;
use paykit_lib::derive::{
    mark_settlement_tag, natural_key, occurrence_tag, settlement_bucket, settlement_tag,
};
use paykit_lib::identifiers::{
    PaymentEndpointIdentifier, PaymentEndpointPayload, PaymentReference,
};
use paykit_lib::records::{OccurrenceKind, SettlementBucket, SettlementMark};
use paykit_lib::{Asset, Decimal, Label, PaymentAmount};
use paykit_sdk::rail::{Behaviour, FakeRail, Rail};
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, PayeeStatus, Paykit, ReceiptDetails, ReceiptsOf,
    RequestDraft, RequestRef, RequestedScopes, Timer,
};
use pubky_dispatch_client::store::MemoryStore;
use pubky_dispatch_client::testing::TestIdentity;
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use pubky_dispatch_signer::{Protocols, Signer};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct TestTimer;
impl Timer for TestTimer {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(Duration::from_millis(ms)))
    }
}

async fn setup_identity(world: &World, name: &str, origin: &str) -> TestResult<Signer> {
    let identity = world.identity(name)?;
    world.add_dispatch(origin, &[&identity]).await?;
    signer_on(world, &identity, origin).await
}

async fn signer_on(world: &World, identity: &TestIdentity, origin: &str) -> TestResult<Signer> {
    paykit_sdk::send_before_return();
    let mut env = world.signer_env(identity, Arc::new(MemoryStore::new()))?;
    env.protocols = Protocols::new(vec![Arc::new(paykit_lib::signer::PaykitProtocol)])?;
    let keyring = world.keyring(identity)?;
    let origin = origin.to_owned();
    Ok(tokio::spawn(Box::pin(async move {
        let mut signer = Signer::create(env, keyring, &origin).await?;
        signer.resume().await?;
        Ok::<_, pubky_dispatch_signer::SignerError>(signer)
    }))
    .await??)
}

async fn join(
    world: &World,
    mut signer: Signer,
    identity: &str,
    name: &str,
    scopes: RequestedScopes,
    store: Arc<MemoryStore>,
    rail: &Arc<FakeRail>,
) -> TestResult<(Paykit, Signer)> {
    let owner = world.identity(identity)?;
    let keys = world.app_keys(&owner, name)?;
    let auth = pubky_dispatch_core::enc::hash(name.as_bytes());
    let names: Vec<_> = scopes.scopes.iter().map(String::as_str).collect();
    let request = Asking::for_scopes_with_paths(keys, &names, &[], auth)?;
    let review = signer.review(request.request.signed(), &request.auth)?;
    let (signer, approved) = tokio::spawn(Box::pin(async move {
        let approved = signer.approve(review).await?;
        signer.claim_delivered(&approved.request).await?;
        Ok::<_, pubky_dispatch_signer::SignerError>((signer, approved))
    }))
    .await??;
    let join = request.join_request(owner.public(), &approved)?;
    world.advance_ms(1000);
    let env = world.app_env(store);
    let rail = Arc::clone(rail);
    let wallet = tokio::spawn(Box::pin(async move {
        let mut wallet =
            Paykit::join(env, Default::default(), join, rail, Arc::new(TestTimer)).await?;
        // The task may have moved to another thread meanwhile.
        wallet.send_apart(false);
        wallet.receive(None).await?;
        Ok::<_, paykit_sdk::PaykitError>(wallet)
    }))
    .await??;
    Ok((wallet, signer))
}

fn invoice(endpoint_id: &str, payload: &str) -> TestResult<RequestDraft> {
    let endpoints = BTreeMap::from([(
        PaymentEndpointIdentifier::new(endpoint_id)?,
        PaymentEndpointPayload::new(payload)?,
    )]);
    Ok(RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("0.00025")?,
        },
        PaymentReference::new("invoice")?,
        RequestDestination::Endpoints(endpoints),
    ))
}

/// The notices `wallet` holds that a proof's settlement is credited to another occurrence
/// (Paykit spec 8.1 step 4).
async fn credited_elsewhere(wallet: &Paykit) -> TestResult<Vec<paykit_sdk::Notice>> {
    Ok(wallet
        .notices()
        .await?
        .into_iter()
        .filter(|n| n.kind == paykit_sdk::NoticeKind::SettlementCreditedElsewhere)
        .collect())
}

/// How many times [`paid_request`]'s buyer pays again after a payment held at the last check.
const MAX_HELD_PAYMENTS: usize = 3;

async fn paid_request(
    shop: &mut Paykit,
    mut buyer: Paykit,
    endpoint_id: &str,
    payload: &str,
) -> TestResult<(Paykit, RequestRef, [u8; 32])> {
    let draft = invoice(endpoint_id, payload)?;
    let request = shop
        .send_request(buyer.identity(), draft)
        .await?
        .request
        .ok_or("request was not sent")?;
    // The payer drives its own wallet task, just as each seller wallet does.
    // The shop's orchestration frame need not stay on the payer's native stack.
    let buyer = tokio::spawn(Box::pin(async move {
        buyer.receive(None).await?;
        // The buyer follows its attempt as a host does. A lookup of the seller that ends at
        // the last check before money moves can hold a payment by hand there: the payment
        // answers Pending, and the next resume closes the attempt unpaid. The host then pays
        // again. A few rounds at most; a payment that never goes through still fails here.
        // Only that hold is followed: the resume must close this very attempt as never
        // started, and any other outcome fails the test.
        let mut held = 0;
        let id = loop {
            let payment = buyer
                .pay_request(&request, PayOptions::default())
                .await
                .outcome?;
            match payment {
                PayOutcome::Paid {
                    proof_msg_id: Some(id),
                    ..
                } => break id,
                PayOutcome::Pending { attempt_id, .. } if held < MAX_HELD_PAYMENTS => {
                    held += 1;
                    let resumed = buyer.resume_payments().await?;
                    assert!(
                        matches!(
                            resumed.as_slice(),
                            [PayOutcome::Failed { attempt_id: closed, reason, .. }]
                                if *closed == attempt_id
                                    && reason == "Paykit spec 7.2: no payment started"
                        ),
                        "a payment held at the last check must close unpaid, got {resumed:?}"
                    );
                }
                payment => panic!("the wallet must report its actual proof, got {payment:?}"),
            }
        };
        Ok::<_, paykit_sdk::PaykitError>((buyer, id))
    }))
    .await??;
    let (buyer, proof_id) = buyer;
    let read = shop.receive(None).await?;
    let sale = shop
        .payee_activity()
        .await?
        .into_iter()
        .find(|a| a.request_hash == Some(request.request_hash))
        .ok_or("request missing")?;
    assert_eq!(
        sale.status,
        PayeeStatus::ProofReceived,
        "proof {proof_id} delivery {:?}; shop read {read:?}",
        buyer.app().delivery(&proof_id).await?
    );
    Ok((buyer, request, sale.record))
}

#[tokio::test]
async fn test_two_seller_wallets_confirm_one_paid_request() -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(competing_seller_wallets(&world)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

struct SellerWallets {
    buyer: Paykit,
    other: Paykit,
    seller_wallet: Paykit,
    labelled: Paykit,
    rail: Arc<FakeRail>,
    seller_wallet_store: Arc<MemoryStore>,
    labelled_store: Arc<MemoryStore>,
    signer: Box<Signer>,
}

async fn enrolled_seller_wallets(world: &World) -> TestResult<SellerWallets> {
    Box::pin(enrolled_merchant_wallets(world, None)).await
}

async fn enrolled_merchant_wallets(
    world: &World,
    shop: Option<Signer>,
) -> TestResult<SellerWallets> {
    let first = setup_identity(world, "buyer", "https://buyer.payment.test").await?;
    let second = setup_identity(world, "other-buyer", "https://other-buyer.payment.test").await?;
    let shop = match shop {
        Some(signer) => signer,
        None => setup_identity(world, "shop", "https://shop.payment.test").await?,
    };
    let rail = Arc::new(FakeRail::with_clock(world.clock().clone()));
    let (mut buyer, _) = join(
        world,
        first,
        "buyer",
        "first-buyer",
        AppScopes::new().pay().manage_contacts().build()?,
        Arc::new(MemoryStore::new()),
        &rail,
    )
    .await?;
    let (mut other, _) = join(
        world,
        second,
        "other-buyer",
        "second-buyer",
        AppScopes::new().pay().manage_contacts().build()?,
        Arc::new(MemoryStore::new()),
        &rail,
    )
    .await?;
    let seller_wallet_store = Arc::new(MemoryStore::new());
    let (mut seller_wallet, shop) = join(
        world,
        shop,
        "shop",
        "plain-wallet",
        AppScopes::new().request().manage_contacts().build()?,
        seller_wallet_store.clone(),
        &rail,
    )
    .await?;
    let labelled_store = Arc::new(MemoryStore::new());
    let (labelled, signer) = join(
        world,
        shop,
        "shop",
        "labelled-wallet",
        AppScopes::new()
            .request_label(&Label::parse("shop1")?)
            .manage_contacts()
            .build()?,
        labelled_store.clone(),
        &rail,
    )
    .await?;
    for wallet in [&mut buyer, &mut other] {
        wallet.app_mut().invite(&seller_wallet.identity()).await?;
        seller_wallet.app_mut().invite(&wallet.identity()).await?;
    }
    Ok(SellerWallets {
        buyer,
        other,
        seller_wallet,
        labelled,
        rail,
        seller_wallet_store,
        labelled_store,
        signer: Box::new(signer),
    })
}

async fn competing_seller_wallets(world: &World) -> TestResult {
    let SellerWallets {
        buyer,
        other,
        mut seller_wallet,
        mut labelled,
        rail,
        seller_wallet_store,
        labelled_store,
        ..
    } = Box::pin(enrolled_seller_wallets(world)).await?;
    let before_credit = seller_wallet.backup().await?;
    // Both authorized wallets see the same legitimate purchase in the shop's labelled activity.
    let (mut buyer, winner, first_record) = Box::pin(paid_request(
        &mut labelled,
        buyer,
        "btc-lightning-bolt11",
        "ln-one-invoice",
    ))
    .await?;
    seller_wallet.receive(None).await?;
    assert_eq!(rail.all_executions().values().sum::<u64>(), 1);
    assert!(seller_wallet.verify_payment(&first_record).await?.is_some());
    assert!(labelled.verify_payment(&first_record).await?.is_some());
    let (first_receipt, second_receipt) = tokio::join!(
        Box::pin(seller_wallet.confirm_payment(&first_record)),
        Box::pin(labelled.confirm_payment(&first_record))
    );
    let receipt = first_receipt?.ok_or("first seller wallet could not confirm the paid request")?;
    assert_eq!(second_receipt?, Some(receipt.clone()));
    // Both credited the same occurrence: neither tells of a credit elsewhere.
    for wallet in [&seller_wallet, &labelled] {
        assert!(credited_elsewhere(wallet).await?.is_empty());
    }
    buyer.receive(None).await?;
    let receipts = buyer.receipts(ReceiptsOf::Request(winner)).await?;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].msg_id, receipt);
    let first_id = seller_wallet.app_id();
    let second_id = labelled.app_id();
    drop((seller_wallet, labelled));
    let mut reopened = Paykit::load(
        world.app_env(seller_wallet_store.clone()),
        Default::default(),
        first_id,
        rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    let mut other_wallet = Paykit::load(
        world.app_env(labelled_store),
        Default::default(),
        second_id,
        rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    reopened.receive(None).await?;
    other_wallet.receive(None).await?;
    assert_eq!(
        Box::pin(reopened.confirm_payment(&first_record)).await?,
        Some(receipt.clone())
    );
    assert_eq!(
        Box::pin(other_wallet.confirm_payment(&first_record)).await?,
        Some(receipt.clone())
    );
    for wallet in [&reopened, &other_wallet] {
        assert!(credited_elsewhere(wallet).await?.is_empty());
    }
    let checks = rail.proof_checks();
    let id = rail
        .settlement_id(&checks[0].endpoint_id, &checks[0].proof)
        .ok_or("verified invoice has no settlement")?;
    for reader in [&reopened, &other_wallet] {
        let naming = reader.app().naming_key();
        let tag = settlement_tag(naming, &id);
        let number = settlement_bucket(&tag);
        let key = SettlementBucket::record_key(number, &reader.identity(), naming)?;
        let records = reader
            .app()
            .records_of(Collection::Settlements.name())
            .await?;
        let bucket = records
            .iter()
            .find(|r| r.key == key)
            .ok_or("settlement record missing")?;
        assert_eq!(bucket.policy, Collection::Settlements.fixed_policy());
        let view = SettlementBucket::bind(
            bucket.content.value().ok_or("bucket unreadable")?,
            number,
            &reader.identity(),
            naming,
            &key,
        )?;
        let occurrence = occurrence_tag(
            naming,
            &natural_key::request_record(&reader.identity(), &winner.request_hash),
        );
        let [mark] = view.marks() else {
            return Err("expected one settlement mark".into());
        };
        assert_eq!(mark.settlement, mark_settlement_tag(&tag));
        assert!(mark.names(OccurrenceKind::OneTimeRequest, &occurrence));
        let retained = format!(
            "sm/{}/{}",
            pubky_dispatch_core::enc::b64(&key),
            pubky_dispatch_core::enc::b64(&mark.to_bytes())
        );
        assert!(reader
            .app()
            .protocol_get("paykit", retained.as_bytes())
            .await?
            .is_some());
    }
    assert_eq!(rail.all_executions().values().sum::<u64>(), 1);

    let (mut other, second, second_record) = Box::pin(paid_request(
        &mut reopened,
        other,
        "btc-lightning-bolt11",
        "ln-independent-paid",
    ))
    .await?;
    let second_receipt = reopened
        .confirm_payment(&second_record)
        .await?
        .ok_or("second receipt missing")?;
    other.receive(None).await?;
    let receipts = other.receipts(ReceiptsOf::Request(second)).await?;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].msg_id, second_receipt);
    assert_ne!(receipts[0].msg_id, receipt);
    assert_eq!(rail.all_executions().values().sum::<u64>(), 2);

    let (mut other, independent, third_record) = Box::pin(paid_request(
        &mut other_wallet,
        other,
        "btc-lightning-bolt11",
        "ln-independent-invoice",
    ))
    .await?;
    let stored = other_wallet
        .confirm_payment_with(&third_record, ReceiptDetails::new().store_only())
        .await?
        .ok_or("independent credit missing")?;
    assert!(other_wallet.app().delivery(&stored).await?.is_none());
    other.receive(None).await?;
    assert!(other
        .receipts(ReceiptsOf::Request(independent))
        .await?
        .is_empty());
    let backup = other_wallet.backup().await?;
    drop(other_wallet);
    let mut restored = Paykit::restore(
        world.app_env(Arc::new(MemoryStore::new())),
        Default::default(),
        &backup,
        rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    restored.receive(None).await?;
    assert_eq!(
        restored.confirm_payment(&third_record).await?,
        Some(stored.clone())
    );
    assert!(restored.app().delivery(&stored).await?.is_none());
    assert!(restored
        .notices()
        .await?
        .iter()
        .all(|n| { n.msg_id.as_deref() != Some(stored.as_str()) }));
    other.receive(None).await?;
    assert!(other
        .receipts(ReceiptsOf::Request(independent))
        .await?
        .is_empty());
    assert_eq!(rail.all_executions().values().sum::<u64>(), 3);
    // Selecting a backup predating these credits keeps the marks this installation
    // already saw. A new store learns them from its own authenticated read.
    reopened.receive(None).await?;
    let marks = reopened.app().protocol_scan("paykit", b"sm/").await?;
    assert_eq!(marks.len(), 3);
    drop(reopened);
    let in_place = Paykit::restore(
        world.app_env(seller_wallet_store),
        Default::default(),
        &before_credit,
        rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    assert_eq!(in_place.app().protocol_scan("paykit", b"sm/").await?, marks);
    drop(in_place);
    let mut fresh = Paykit::restore(
        world.app_env(Arc::new(MemoryStore::new())),
        Default::default(),
        &before_credit,
        rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    assert!(fresh
        .app()
        .protocol_scan("paykit", b"sm/")
        .await?
        .is_empty());
    fresh.receive(None).await?;
    assert_eq!(fresh.app().protocol_scan("paykit", b"sm/").await?, marks);
    Ok(())
}

#[tokio::test]
async fn test_different_requests_compete_for_one_transaction_in_a_new_and_current_bucket(
) -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(two_transactions(&world)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

async fn confirm_after_other_credit(
    loser: &mut Paykit,
    losing_key: &[u8; 32],
    rail: &FakeRail,
) -> TestResult {
    let original = loser
        .app()
        .shared_record(losing_key)
        .await?
        .ok_or("missing losing occurrence")?;
    let activity = paykit_lib::records::ActivityRecord::read(
        original
            .content
            .value()
            .ok_or("unreadable losing occurrence")?,
        &loser.identity(),
        paykit_lib::records::ActivitySide::Payee,
    )?;
    assert!(activity.receipt.is_none());
    let signed = activity
        .proof
        .as_ref()
        .ok_or("missing losing occurrence's proof")?;
    let paykit_lib::Body::PaymentProof(proof) = signed.body() else {
        return Err("missing losing occurrence's proof".into());
    };
    let checked = rail.proof_checks().len();
    let consent = ReceiptDetails::new()
        .with_unmarked_credit_confirmed(pubky_dispatch_client::app::UserConfirmed::new());
    assert!(Box::pin(loser.confirm_payment_with(losing_key, consent))
        .await?
        .is_none());
    let checks = rail.proof_checks();
    assert_eq!(checks.len(), checked + 1);
    assert_eq!(checks[checked].attempt_id, proof.attempt_id);
    assert_eq!(checks[checked].proof, proof.proof);
    // The bucket's mark decided it after the method's check, and the loser shows its user,
    // once, that the settlement is credited to another occurrence (Paykit spec 8.1 step 4).
    let subject = paykit_sdk::SettlementSubject::CreditedElsewhere {
        record: *losing_key,
        proof: signed.hash(),
    };
    let told: Vec<_> = credited_elsewhere(loser)
        .await?
        .into_iter()
        .filter(|n| n.settlement == Some(subject))
        .collect();
    let [notice] = told.as_slice() else {
        return Err(format!("expected one credited-elsewhere notice, got {told:?}").into());
    };
    assert_eq!(notice.counterparty, Some(signed.sender()));
    let current = loser
        .app()
        .shared_record(losing_key)
        .await?
        .ok_or("missing checked occurrence")?;
    assert_eq!(original.version, current.version);
    assert_eq!(original.content, current.content);
    Ok(())
}

/// Distinct fake rail settlements whose marks share a physical bucket, each with the
/// settlement ID the fake rail names it by.
fn transactions_in_one_bucket<const N: usize>(
    naming: &pubky_dispatch_core::ident::NamingKey,
) -> TestResult<[([u8; 32], [u8; 32]); N]> {
    let fake_id = |number: u64| {
        let mut proof = serde_json::Map::new();
        proof.insert("rail".into(), "fake".into());
        proof.insert("tx".into(), format!("{number:064x}").into());
        paykit_sdk::rail::fake_settlement_id(&proof).ok_or("no fake settlement")
    };
    let first = settlement_tag(naming, &fake_id(1)?);
    let mut same = Vec::new();
    for number in 1..100_000u64 {
        let tag = settlement_tag(naming, &fake_id(number)?);
        if settlement_bucket(&tag) == settlement_bucket(&first) {
            let mut id = [0; 32];
            id[24..].copy_from_slice(&number.to_be_bytes());
            same.push((id, tag));
            if same.len() == N {
                break;
            }
        }
    }
    same.try_into()
        .map_err(|_| "too few test transactions in the bucket".into())
}

async fn finish_seller_lookups(wallets: &mut SellerWallets) -> TestResult {
    let seller = wallets.seller_wallet.identity();
    for buyer in [&mut wallets.buyer, &mut wallets.other] {
        let identity = buyer.app_mut().identity_of(&seller, true).await?;
        assert_eq!(
            identity.dispatch_copy,
            pubky_dispatch_client::app::DispatchCopy::Read
        );
    }
    Ok(())
}

/// Two independent transactions in the same bucket. Each has two payments, which the fake
/// rail names in one settlement.
async fn two_transactions(world: &World) -> TestResult {
    let mut wallets = Box::pin(enrolled_seller_wallets(world)).await?;
    // Finish each buyer's authenticated seller lookup before the two seller wallets compete.
    Box::pin(finish_seller_lookups(&mut wallets)).await?;
    let naming = wallets.seller_wallet.app().naming_key();
    let [first, second] = transactions_in_one_bucket(naming)?;
    let number = settlement_bucket(&first.1);
    let key = SettlementBucket::record_key(number, &wallets.seller_wallet.identity(), naming)?;
    assert!(wallets
        .seller_wallet
        .app()
        .shared_record(&key)
        .await?
        .is_none());
    let mut credited = Vec::new();
    for (txid, tag) in [first, second] {
        wallets.rail.next(Behaviour::InSettlement(txid));
        let (buyer, plain, plain_key) = Box::pin(paid_request(
            &mut wallets.seller_wallet,
            wallets.buyer,
            "btc-bitcoin-p2wpkh",
            "bcrt1qqyqszqgpqyqszqgpqyqszqgpqyqszqgpvxat9t",
        ))
        .await?;
        wallets.rail.next(Behaviour::InSettlement(txid));
        wallets.buyer = buyer;
        let (other, label, label_key) = Box::pin(paid_request(
            &mut wallets.labelled,
            wallets.other,
            "btc-bitcoin-p2wpkh",
            "bcrt1qqgpqyqszqgpqyqszqgpqyqszqgpqyqszazmwwa",
        ))
        .await?;
        wallets.other = other;
        assert_ne!(plain_key, label_key);
        let (a, b) = tokio::join!(
            Box::pin(wallets.seller_wallet.confirm_payment(&plain_key)),
            Box::pin(wallets.labelled.confirm_payment(&label_key)),
        );
        let (a, b) = (a?, b?);
        assert_ne!(a.is_some(), b.is_some());
        let (winning_wallet, winning_key) = if a.is_some() {
            (&wallets.seller_wallet, &plain_key)
        } else {
            (&wallets.labelled, &label_key)
        };
        // The app whose credit applied is told nothing about its own occurrence.
        assert!(!credited_elsewhere(winning_wallet)
            .await?
            .iter()
            .any(|n| matches!(
                n.settlement,
                Some(paykit_sdk::SettlementSubject::CreditedElsewhere { record, .. })
                    if record == *winning_key
            )));
        let (loser, losing_key) = if a.is_some() {
            (&mut wallets.labelled, &label_key)
        } else {
            (&mut wallets.seller_wallet, &plain_key)
        };
        // The racing call whose credit batch did not apply has shown its user already that
        // the settlement is credited to another occurrence (Paykit spec 8.1 step 4).
        let about_loser = |notices: Vec<paykit_sdk::Notice>| {
            notices
                .into_iter()
                .filter(|n| {
                    matches!(
                        n.settlement,
                        Some(paykit_sdk::SettlementSubject::CreditedElsewhere { record, .. })
                            if record == *losing_key
                    )
                })
                .map(|n| n.id)
                .collect::<Vec<_>>()
        };
        let raced = about_loser(credited_elsewhere(loser).await?);
        assert_eq!(raced.len(), 1);
        Box::pin(confirm_after_other_credit(loser, losing_key, &wallets.rail)).await?;
        // The second confirm raised no other notice, so the raced one names the losing proof.
        assert_eq!(about_loser(credited_elsewhere(loser).await?), raced);
        wallets.buyer.receive(None).await?;
        wallets.other.receive(None).await?;
        let receipt_ids = |receipts: paykit_sdk::ActivityList<paykit_sdk::ReceivedReceipt>| {
            receipts
                .entries
                .into_iter()
                .map(|r| r.msg_id)
                .collect::<Vec<_>>()
        };
        let observed = wallets.buyer.receipts(ReceiptsOf::Request(plain)).await?;
        assert_eq!(receipt_ids(observed), a.iter().cloned().collect::<Vec<_>>());
        let observed = wallets.other.receipts(ReceiptsOf::Request(label)).await?;
        assert_eq!(receipt_ids(observed), b.iter().cloned().collect::<Vec<_>>());
        let winner = if a.is_some() { plain } else { label };
        let natural =
            natural_key::request_record(&wallets.seller_wallet.identity(), &winner.request_hash);
        let winner_tag = occurrence_tag(wallets.seller_wallet.app().naming_key(), &natural);
        credited.push((
            mark_settlement_tag(&tag),
            OccurrenceKind::OneTimeRequest.code(),
            winner_tag,
        ));
        credited.sort();
        for seller_wallet in [&mut wallets.seller_wallet, &mut wallets.labelled] {
            seller_wallet.receive(None).await?;
            let record = seller_wallet
                .app()
                .shared_record(&key)
                .await?
                .ok_or("missing shared credit bucket")?;
            let bucket = SettlementBucket::bind(
                record.content.value().ok_or("unreadable bucket")?,
                number,
                &seller_wallet.identity(),
                seller_wallet.app().naming_key(),
                &key,
            )?;
            let held: Vec<_> = bucket
                .marks()
                .iter()
                .map(|mark| (mark.settlement, mark.kind, mark.occurrence))
                .collect();
            assert_eq!(held, credited);
        }
        assert_eq!(
            wallets.rail.all_executions().values().sum::<u64>(),
            2 * credited.len() as u64
        );
    }
    Ok(())
}

#[tokio::test]
async fn test_full_bucket_warns_once_and_a_confirmed_stored_receipt_stays_unsent() -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(stored_receipt_over_full_bucket(&world)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

async fn stored_receipt_over_full_bucket(world: &World) -> TestResult {
    use pubky_dispatch_client::app::{
        Collection as DispatchCollection, OpBatch, RecordTarget, UserConfirmed,
    };
    let mut seller_wallets = Box::pin(enrolled_seller_wallets(world)).await?;
    let (buyer, request, record) = Box::pin(paid_request(
        &mut seller_wallets.seller_wallet,
        seller_wallets.buyer,
        "btc-lightning-bolt11",
        "ln-needs-confirmation",
    ))
    .await?;
    seller_wallets.buyer = buyer;
    let proof = seller_wallets
        .seller_wallet
        .app()
        .shared_record(&record)
        .await?
        .ok_or("missing paid request")?;
    let paid = paykit_lib::records::ActivityRecord::read(
        proof.content.value().ok_or("missing paid value")?,
        &seller_wallets.seller_wallet.identity(),
        paykit_lib::records::ActivitySide::Payee,
    )?;
    let signed = paid.proof.as_ref().ok_or("missing signed proof")?;
    let paykit_lib::Body::PaymentProof(body) = signed.body() else {
        return Err("wrong signed role".into());
    };
    let id = seller_wallets
        .rail
        .settlement_id(&body.payment_endpoint_identifier, &body.proof)
        .ok_or("missing settlement")?;
    let tag = settlement_tag(seller_wallets.seller_wallet.app().naming_key(), &id);
    let number = settlement_bucket(&tag);
    let mut bytes = Vec::new();
    let mut n = 0u64;
    while bytes.len()
        < paykit_lib::records::MAX_SETTLEMENT_MARKS * paykit_lib::records::SETTLEMENT_MARK_LEN
    {
        let mut settlement = [0; 12];
        settlement[4..].copy_from_slice(&n.to_be_bytes());
        n += 1;
        if settlement == mark_settlement_tag(&tag) {
            continue;
        }
        let mark = SettlementMark {
            settlement,
            kind: OccurrenceKind::OneTimeRequest.code(),
            occurrence: [0; 8],
            day: 0,
        };
        bytes.extend_from_slice(&mark.to_bytes());
    }
    let collection = Collection::Settlements;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.fixed_policy()),
        &natural_key::settlement_bucket(number),
    );
    let value = serde_json::to_vec(
        &serde_json::json!({"v":1, "marks":pubky_dispatch_core::enc::b64(&bytes)}),
    )?;
    let put = seller_wallets
        .seller_wallet
        .app_mut()
        .record_op(&target, Some(&value), Vec::new())
        .await?;
    seller_wallets
        .seller_wallet
        .app_mut()
        .submit_batch(OpBatch::for_protocol("paykit").entry(put))
        .await?;
    let before = seller_wallets.seller_wallet.backup().await?;
    for _ in 0..2 {
        let error = seller_wallets
            .seller_wallet
            .confirm_payment(&record)
            .await
            .unwrap_err();
        assert_eq!(
            error.refusal(),
            Some(&paykit_sdk::Refusal::SettlementBucketFull { bucket: number })
        );
    }
    let warnings = seller_wallets.seller_wallet.notices().await?;
    let [warning] = warnings.as_slice() else {
        return Err("expected one bucket warning".into());
    };
    assert_eq!(warning.kind, paykit_sdk::NoticeKind::SettlementBucketFull);
    assert_eq!(
        warning.settlement,
        Some(paykit_sdk::SettlementSubject::Bucket(number))
    );
    let notice_id = warning.id.clone();
    seller_wallets
        .seller_wallet
        .acknowledge_notice(&notice_id)
        .await?;
    let bucket_key = seller_wallets.seller_wallet.app().record_key(&target)?;
    let full = seller_wallets
        .seller_wallet
        .app()
        .shared_record(&bucket_key)
        .await?
        .ok_or("missing full bucket")?;
    assert!(full.authenticated);
    let stored = seller_wallets
        .seller_wallet
        .confirm_payment_with(
            &record,
            ReceiptDetails::new()
                .with_unmarked_credit_confirmed(UserConfirmed::new())
                .store_only(),
        )
        .await?
        .ok_or("missing stored receipt")?;
    let evidence = seller_wallets.seller_wallet.app().shared_evidence().await?;
    let mut receipt_writes = 0;
    for kept in &evidence.ops {
        use pubky_dispatch_core::ops::{Condition, OpKind, SignedOp};
        if kept.cert != *seller_wallets.seller_wallet.app().cert().signed() {
            continue;
        }
        let op = SignedOp::verify_with_cert(
            &kept.op,
            seller_wallets.seller_wallet.app().cert(),
            &seller_wallets.seller_wallet.identity(),
        )?;
        if matches!(&op.body().kind, OpKind::RecordPut(put) if put.key == record) {
            assert!(op.body().conditions.contains(&Condition::RecordVersion {
                key: bucket_key,
                version: full.version,
            }));
            receipt_writes += 1;
        }
    }
    assert_eq!(receipt_writes, 1);
    let current = seller_wallets
        .seller_wallet
        .app()
        .shared_record(&bucket_key)
        .await?
        .ok_or("missing checked bucket")?;
    assert_eq!(current.version, full.version);
    assert_eq!(current.content, full.content);
    assert!(seller_wallets
        .seller_wallet
        .app()
        .delivery(&stored)
        .await?
        .is_none());
    assert!(seller_wallets
        .seller_wallet
        .app()
        .protocol_scan("paykit", b"ri/")
        .await?
        .is_empty());
    assert!(seller_wallets.seller_wallet.notices().await?.is_empty());
    drop(seller_wallets.seller_wallet);
    let mut restored = Paykit::restore(
        world.app_env(seller_wallets.seller_wallet_store),
        Default::default(),
        &before,
        seller_wallets.rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    restored.receive(None).await?;
    assert!(restored
        .notices()
        .await?
        .iter()
        .all(|n| { n.id != notice_id && n.msg_id.as_deref() != Some(stored.as_str()) }));
    assert_eq!(
        restored.confirm_payment(&record).await?,
        Some(stored.clone())
    );
    assert!(restored.app().delivery(&stored).await?.is_none());
    seller_wallets.buyer.receive(None).await?;
    assert!(seller_wallets
        .buyer
        .receipts(ReceiptsOf::Request(request))
        .await?
        .is_empty());
    assert_eq!(
        seller_wallets.rail.all_executions().values().sum::<u64>(),
        1
    );
    Ok(())
}

/// Follow a real declaration and finish the wallet's reported receive/listing work.
async fn follow_recovered_shop(shop: &mut Paykit) -> TestResult {
    shop.app_mut().refresh_identity().await?;
    shop.app_mut().follow_provider().await?;
    for _ in 0..8 {
        let summary = shop.receive(None).await?;
        if summary.report.more {
            continue;
        }
        if let Some(reason) = summary.records_unlisted {
            assert!(reason.contains("Call receive again"), "{reason}");
            continue;
        }
        assert!(shop
            .app()
            .recovery_info()
            .await?
            .is_some_and(|info| info.steps_done));
        return Ok(());
    }
    Err("the recovered shop did not finish its ordinary listing".into())
}

async fn declare_shop_loss(world: &World, signer: Box<Signer>) -> TestResult {
    let shop = world.identity("shop")?;
    world.lose_dispatch("https://shop.payment.test");
    let origin = "https://recovered-shop.payment.test";
    world.add_dispatch(origin, &[&shop]).await?;
    tokio::spawn(Box::pin(async move {
        let mut signer = signer;
        signer
            .declare_provider_loss(
                origin,
                pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
            )
            .await?;
        signer.end_staged_admission().await
    }))
    .await??;
    Ok(())
}

#[tokio::test]
async fn test_recovered_bucket_repairs_retained_marks_without_another_payment() -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(repair_recovered_bucket(&world)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

async fn repair_recovered_bucket(world: &World) -> TestResult {
    use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};

    let mut seller_wallets = Box::pin(enrolled_seller_wallets(world)).await?;
    let [first, second] =
        transactions_in_one_bucket(seller_wallets.seller_wallet.app().naming_key())?;
    let number = settlement_bucket(&first.1);
    let collection = Collection::Settlements;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.fixed_policy()),
        &natural_key::settlement_bucket(number),
    );
    let key = seller_wallets.seller_wallet.app().record_key(&target)?;
    const ADDRESS: &str = "bcrt1qqyqszqgpqyqszqgpqyqszqgpqyqszqgpvxat9t";
    seller_wallets.rail.next(Behaviour::InSettlement(first.0));
    let (buyer, _, record) = Box::pin(paid_request(
        &mut seller_wallets.seller_wallet,
        seller_wallets.buyer,
        "btc-bitcoin-p2wpkh",
        ADDRESS,
    ))
    .await?;
    let receipt = seller_wallets
        .seller_wallet
        .confirm_payment(&record)
        .await?
        .ok_or("first receipt missing")?;
    seller_wallets.labelled.receive(None).await?;
    let prior = seller_wallets.seller_wallet.backup().await?;
    let older = seller_wallets
        .labelled
        .app()
        .shared_record(&key)
        .await?
        .ok_or("missing first mark")?;
    let snapshot = SettlementBucket::bind(
        older.content.value().ok_or("first bucket unreadable")?,
        number,
        &seller_wallets.labelled.identity(),
        seller_wallets.labelled.app().naming_key(),
        &key,
    )?;
    assert_eq!(snapshot.marks().len(), 1);

    seller_wallets.rail.next(Behaviour::InSettlement(second.0));
    let (_, _, record) = Box::pin(paid_request(
        &mut seller_wallets.seller_wallet,
        buyer,
        "btc-bitcoin-p2wpkh",
        ADDRESS,
    ))
    .await?;
    let next = seller_wallets
        .seller_wallet
        .confirm_payment(&record)
        .await?
        .ok_or("second receipt missing")?;
    assert_ne!(receipt, next);
    let complete = seller_wallets
        .seller_wallet
        .app_mut()
        .read_record(&target)
        .await?
        .ok_or("missing second mark")?;
    let expected = SettlementBucket::bind(
        complete
            .content
            .value()
            .ok_or("cannot open complete bucket")?,
        number,
        &seller_wallets.seller_wallet.identity(),
        seller_wallets.seller_wallet.app().naming_key(),
        &key,
    )?;
    assert_eq!(expected.marks().len(), 2);
    assert_eq!(
        seller_wallets.rail.all_executions().values().sum::<u64>(),
        2
    );

    // This seller wallet selected an older native layer, but its owner layer retains both
    // authenticated marks. The other wallet can upload only the genuine first write.
    drop(seller_wallets.seller_wallet);
    Box::pin(declare_shop_loss(world, seller_wallets.signer)).await?;
    Box::pin(follow_recovered_shop(&mut seller_wallets.labelled)).await?;
    let upload = seller_wallets
        .labelled
        .app_mut()
        .read_record(&target)
        .await?
        .ok_or("missing uploaded bucket")?;
    assert!(!upload.divergent);
    assert_eq!(upload.content.value(), older.content.value());
    let pubky_dispatch_core::ops::Condition::RecordCurrent {
        revision,
        deleted: false,
        ..
    } = seller_wallets.labelled.app().record_condition(&key).await?
    else {
        return Err("recovery upload lacks its physical application".into());
    };

    let mut app = Paykit::restore(
        world.app_env(seller_wallets.seller_wallet_store.clone()),
        Default::default(),
        &prior,
        seller_wallets.rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    assert_eq!(
        app.app().protocol_scan("paykit", b"sm/").await?.len(),
        2,
        "the older backup must retain both verified marks from this installation"
    );
    let history = app.app().protocol_scan("paykit", b"sb/").await?;
    assert_eq!(
        history.len(),
        1,
        "one bounded record tracks the imported bucket"
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&history[0].1)?["d"]["repair"],
        true,
        "the selected older layer must be rechecked on the next wallet read"
    );
    // A crash can follow a native read before Paykit resumes its outstanding repair.
    app.app_mut().refresh_identity().await?;
    app.app_mut().follow_provider().await?;
    let pubky_dispatch_client::app::RecordRead::Fresh(before) =
        app.app_mut().read_record_fresh(&target).await?
    else {
        return Err("the returning seller wallet must receive a current hosted bucket".into());
    };
    assert_eq!(before.writer, upload.writer);
    assert_eq!(before.content.value(), older.content.value());
    assert_eq!(before.version, older.version);
    assert!(
        !before.authenticated,
        "the upload lacks the old service's version proof"
    );
    assert!(!before.divergent && !before.flagged && !before.not_taken && !before.doubtful);
    assert_eq!(
        app.app().record_condition(&key).await?,
        pubky_dispatch_core::ops::Condition::RecordCurrent {
            key,
            revision,
            deleted: false
        }
    );
    let checked = app.app().protocol_scan("paykit", b"sb/").await?;
    assert_eq!(checked, history);
    let app_id = app.app_id();
    drop(app);
    let mut restored = Paykit::load(
        world.app_env(seller_wallets.seller_wallet_store),
        Default::default(),
        app_id,
        seller_wallets.rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    Box::pin(follow_recovered_shop(&mut restored)).await?;
    let repaired = seller_wallets
        .labelled
        .app_mut()
        .read_record(&target)
        .await?
        .ok_or("missing repaired bucket")?;
    let actual = SettlementBucket::bind(
        repaired
            .content
            .value()
            .ok_or("repaired bucket unreadable")?,
        number,
        &seller_wallets.labelled.identity(),
        seller_wallets.labelled.app().naming_key(),
        &key,
    )?;
    assert_eq!(actual.marks(), expected.marks());
    assert_ne!(repaired.version, upload.version);
    let changed = paykit_sdk::SettlementSubject::Changed {
        bucket: number,
        writer: upload.writer,
        application: revision,
    };
    let notice = restored
        .notices()
        .await?
        .into_iter()
        .find(|n| n.settlement == Some(changed))
        .ok_or("missing authenticated writer of the incomplete bucket")?;
    assert_eq!(notice.kind, paykit_sdk::NoticeKind::SettlementMarksChanged);
    assert_eq!(notice.counterparty, None);
    restored.acknowledge_notice(&notice.id).await?;

    restored.receive(None).await?;
    let again = seller_wallets
        .labelled
        .app_mut()
        .read_record(&target)
        .await?
        .ok_or("missing checked bucket")?;
    assert_eq!(again.version, repaired.version);
    assert!(restored
        .notices()
        .await?
        .iter()
        .all(|n| n.settlement != Some(changed)));
    assert_eq!(
        restored.app().protocol_scan("paykit", b"sm/").await?.len(),
        2
    );

    assert_eq!(
        seller_wallets.rail.all_executions().values().sum::<u64>(),
        2
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum SettlementTime {
    Before,
    At,
    After,
}

#[tokio::test]
async fn test_absent_bucket_after_loss_keeps_known_marks_and_uses_the_payment_time() -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        for when in [
            SettlementTime::Before,
            SettlementTime::At,
            SettlementTime::After,
        ] {
            let Some(world) = World::start(backend)? else {
                continue;
            };
            let result = Box::pin(credit_after_loss(&world, when)).await;
            world.close().await?;
            result?;
        }
    }
    Ok(())
}

async fn credit_after_loss(world: &World, when: SettlementTime) -> TestResult {
    use pubky_dispatch_client::app::{
        Collection as DispatchCollection, KeptReason, RecordRead, RecordTarget, UserConfirmed,
    };
    let mut seller_wallets = Box::pin(enrolled_seller_wallets(world)).await?;
    let [original, distinct] =
        transactions_in_one_bucket(seller_wallets.seller_wallet.app().naming_key())?;
    let number = settlement_bucket(&original.1);
    let collection = Collection::Settlements;
    let target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.fixed_policy()),
        &natural_key::settlement_bucket(number),
    );
    let key = seller_wallets.seller_wallet.app().record_key(&target)?;
    let before = seller_wallets.labelled.backup().await?;
    const ADDRESS: &str = "bcrt1qqyqszqgpqyqszqgpqyqszqgpqyqszqgpvxat9t";
    seller_wallets
        .rail
        .next(Behaviour::InSettlement(original.0));
    let (buyer, _, paid) = Box::pin(paid_request(
        &mut seller_wallets.seller_wallet,
        seller_wallets.buyer,
        "btc-bitcoin-p2wpkh",
        ADDRESS,
    ))
    .await?;
    assert!(seller_wallets
        .seller_wallet
        .confirm_payment(&paid)
        .await?
        .is_some());
    seller_wallets.labelled.receive(None).await?;
    assert!(seller_wallets
        .labelled
        .app()
        .shared_record(&paid)
        .await?
        .is_none());
    assert_eq!(
        seller_wallets
            .labelled
            .app()
            .protocol_scan("paykit", b"sm/")
            .await?
            .len(),
        1
    );
    drop((seller_wallets.seller_wallet, seller_wallets.labelled));
    Box::pin(declare_shop_loss(world, seller_wallets.signer)).await?;
    // This registered seller wallet retains its prior observation locally. Its selected native
    // backup has no bucket to upload, and cannot read the unlabelled sale or receipt.
    let resumed = Paykit::restore(
        world.app_env(seller_wallets.labelled_store.clone()),
        Default::default(),
        &before,
        seller_wallets.rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    let app_id = resumed.app_id();
    drop(resumed);
    let mut seller = Paykit::load(
        world.app_env(seller_wallets.labelled_store),
        Default::default(),
        app_id,
        seller_wallets.rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    Box::pin(follow_recovered_shop(&mut seller)).await?;
    assert!(matches!(
        seller.app_mut().read_record_fresh(&target).await?,
        RecordRead::Kept {
            reason: KeptReason::NotFound,
            ..
        }
    ));
    assert_eq!(seller.app().protocol_scan("paykit", b"sm/").await?.len(), 1);
    let details = || ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let mut buyer = buyer;
    buyer
        .app_mut()
        .identity_of(&seller.identity(), true)
        .await?;
    seller.app_mut().invite(&buyer.identity()).await?;
    // A second proof the fake rail names in the same settlement is that settlement again.
    seller_wallets
        .rail
        .next(Behaviour::InSettlement(original.0));
    let (buyer, _, same) = Box::pin(paid_request(
        &mut seller,
        buyer,
        "btc-bitcoin-p2wpkh",
        ADDRESS,
    ))
    .await?;
    assert!(seller
        .confirm_payment_with(&same, details())
        .await?
        .is_none());
    let boundary = seller
        .app()
        .recovery_info()
        .await?
        .ok_or("missing loss")?
        .loss
        .uncertain_until_ms;
    let paid_at = match when {
        SettlementTime::Before => boundary - 1,
        SettlementTime::At => boundary,
        SettlementTime::After => boundary + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS + 1,
    };
    world.advance_ms(
        paid_at
            .checked_sub(world.now_ms())
            .ok_or("unexpected recovery clock")?,
    );
    seller_wallets
        .rail
        .next(Behaviour::InSettlement(distinct.0));
    let (mut buyer, request, occurrence) = Box::pin(paid_request(
        &mut seller,
        buyer,
        "btc-bitcoin-p2wpkh",
        ADDRESS,
    ))
    .await?;
    let receipt = if matches!(when, SettlementTime::After) {
        seller.confirm_payment(&occurrence).await?
    } else {
        let refusal = seller.confirm_payment(&occurrence).await.unwrap_err();
        assert!(matches!(
            refusal.refusal(),
            Some(paykit_sdk::Refusal::MaybeCredited)
        ));
        seller.confirm_payment_with(&occurrence, details()).await?
    }
    .ok_or("eligible distinct payment missing a receipt")?;
    buyer.receive(None).await?;
    let receipts = buyer.receipts(ReceiptsOf::Request(request)).await?;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].msg_id, receipt);
    let current = seller
        .app()
        .shared_record(&key)
        .await?
        .ok_or("missing rebuilt bucket")?;
    let bucket = SettlementBucket::bind(
        current.content.value().ok_or("unreadable rebuilt bucket")?,
        number,
        &seller.identity(),
        seller.app().naming_key(),
        &key,
    )?;
    assert_eq!(bucket.marks().len(), 2);
    assert!(bucket
        .marks()
        .iter()
        .any(|mark| mark.settlement == mark_settlement_tag(&original.1)));
    assert!(bucket
        .marks()
        .iter()
        .any(|mark| mark.settlement == mark_settlement_tag(&distinct.1)));
    assert_eq!(seller.confirm_payment(&occurrence).await?, Some(receipt));
    assert_eq!(
        seller_wallets.rail.all_executions().values().sum::<u64>(),
        3
    );
    Ok(())
}

#[tokio::test]
async fn test_absent_settlement_bucket_without_a_loss_keeps_the_wallet_stopped() -> TestResult {
    use pubky_dispatch_client::app::{
        Alarm, AppError, Collection as DispatchCollection, KeptReason, RecordRead, RecordTarget,
    };

    let world = World::start(Backend::Scripted)?.ok_or("missing scripted Dispatch")?;
    let mut seller_wallets = Box::pin(enrolled_seller_wallets(&world)).await?;
    let [credited, pending] =
        transactions_in_one_bucket(seller_wallets.seller_wallet.app().naming_key())?;
    let number = settlement_bucket(&credited.1);
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::Settlements.name(),
            Collection::Settlements.fixed_policy(),
        ),
        &natural_key::settlement_bucket(number),
    );
    let key = seller_wallets.seller_wallet.app().record_key(&target)?;
    const ADDRESS: &str = "bcrt1qqyqszqgpqyqszqgpqyqszqgpqyqszqgpvxat9t";

    // This backup has the pending proof but predates the other wallet's first credit.
    seller_wallets.rail.next(Behaviour::InSettlement(pending.0));
    let (mut buyer, pending_request, pending_record) = Box::pin(paid_request(
        &mut seller_wallets.labelled,
        seller_wallets.buyer,
        "btc-bitcoin-p2wpkh",
        ADDRESS,
    ))
    .await?;
    let prior = seller_wallets.labelled.backup().await?;
    seller_wallets
        .rail
        .next(Behaviour::InSettlement(credited.0));
    let (_, _, first) = Box::pin(paid_request(
        &mut seller_wallets.seller_wallet,
        seller_wallets.other,
        "btc-bitcoin-p2wpkh",
        ADDRESS,
    ))
    .await?;
    assert!(seller_wallets
        .seller_wallet
        .confirm_payment(&first)
        .await?
        .is_some());
    seller_wallets.labelled.receive(None).await?;
    let known = seller_wallets
        .labelled
        .app()
        .protocol_scan("paykit", b"sm/")
        .await?;
    assert_eq!(known.len(), 1);
    drop((seller_wallets.seller_wallet, seller_wallets.labelled));

    // The faulty test service still hosts this same generation, but its answer omits the bucket.
    world
        .drop_record("https://shop.payment.test", &world.identity("shop")?, &key)
        .await?;
    let mut shop = Paykit::restore(
        world.app_env(seller_wallets.labelled_store.clone()),
        Default::default(),
        &prior,
        seller_wallets.rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    assert!(shop.app().recovery_info().await?.is_none());
    assert!(shop.app().shared_record(&key).await?.is_none());
    assert_eq!(shop.app().protocol_scan("paykit", b"sm/").await?, known);
    assert!(matches!(
        shop.app_mut().read_record_fresh(&target).await?,
        RecordRead::Kept {
            record: None,
            reason: KeptReason::NotFound
        }
    ));
    assert!(shop.app().alarm().is_none());

    let refusal = shop.confirm_payment(&pending_record).await.unwrap_err();
    assert!(
        matches!(refusal, paykit_sdk::PaykitError::Client(AppError::Alarm(Alarm::ProtocolRollback { ref protocol, ref reason }))
        if protocol == "paykit" && reason.contains("permanent settlement bucket")),
        "{refusal:?}"
    );
    let alarm = shop
        .app()
        .alarm()
        .cloned()
        .ok_or("missing rollback alarm")?;
    let id = shop.app_id();
    drop(shop);
    let mut shop = Paykit::load(
        world.app_env(seller_wallets.labelled_store),
        Default::default(),
        id,
        seller_wallets.rail.clone(),
        Arc::new(TestTimer),
    )
    .await?;
    assert_eq!(shop.app().alarm(), Some(&alarm));
    assert!(shop.ledger_alarm().is_none());
    assert!(shop.confirm_payment(&pending_record).await.is_err());
    let held = shop
        .app()
        .shared_record(&pending_record)
        .await?
        .ok_or("missing pending proof")?;
    let sale = paykit_lib::records::ActivityRecord::read(
        held.content.value().ok_or("unreadable pending sale")?,
        &shop.identity(),
        paykit_lib::records::ActivitySide::Payee,
    )?;
    assert!(sale.proof.is_some() && sale.receipt.is_none());
    buyer.receive(None).await?;
    assert!(buyer
        .receipts(ReceiptsOf::Request(pending_request))
        .await?
        .is_empty());
    assert_eq!(shop.app().protocol_scan("paykit", b"sm/").await?, known);
    assert_eq!(
        seller_wallets.rail.all_executions().values().sum::<u64>(),
        2
    );
    world.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_restored_receipt_delivery_after_a_recovered_request_was_cancelled() -> TestResult {
    receipt_after_recovery(ReceiptHistory::Original).await
}

#[tokio::test]
async fn test_restored_receipt_matches_the_current_write_of_its_unanswered_batch() -> TestResult {
    // The shop's write proves it issued the receipt. Another copy may have finished
    // delivery since the backup (Paykit spec 7.2, "What a restore loses").
    receipt_after_recovery(ReceiptHistory::CurrentWrite).await
}

#[tokio::test]
async fn test_restored_receipt_waits_when_its_original_application_was_unavailable() -> TestResult {
    receipt_after_recovery(ReceiptHistory::Unavailable).await
}

#[tokio::test]
async fn test_restored_receipt_at_the_last_millisecond_of_the_writers_standing() -> TestResult {
    receipt_after_recovery(ReceiptHistory::AtRemoval).await
}

#[tokio::test]
async fn test_restored_receipt_after_the_writers_removal_cutoff_is_held() -> TestResult {
    receipt_after_recovery(ReceiptHistory::AfterRemoval).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiptHistory {
    Original,
    CurrentWrite,
    Unavailable,
    AtRemoval,
    AfterRemoval,
}

async fn receipt_after_recovery(history: ReceiptHistory) -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(restored_receipt_delivery(&world, history)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

async fn restored_receipt_delivery(world: &World, history: ReceiptHistory) -> TestResult {
    use paykit_lib::records::{ActivityRecord, ActivitySide};
    use paykit_sdk::NoticeKind;

    let mut seller_wallets = Box::pin(enrolled_seller_wallets(world)).await?;
    let (mut peer, signer) = Box::pin(join(
        world,
        *seller_wallets.signer,
        "shop",
        "other-shop",
        AppScopes::new().request().manage_contacts().build()?,
        Arc::new(MemoryStore::new()),
        &seller_wallets.rail,
    ))
    .await?;
    let (mut buyer, request, key) = Box::pin(paid_request(
        &mut seller_wallets.seller_wallet,
        seller_wallets.buyer,
        "btc-lightning-bolt11",
        "ln-receipt-before-shop-recovery",
    ))
    .await?;
    let shop_id = seller_wallets.seller_wallet.app_id();
    world.lose_answer("POST", "/ops");
    if matches!(
        history,
        ReceiptHistory::CurrentWrite | ReceiptHistory::Unavailable
    ) {
        world.unreachable(
            "GET",
            &format!("/records/{}", pubky_dispatch_core::enc::b64(&key)),
        );
    }
    let kept = seller_wallets
        .seller_wallet
        .confirm_payment_with(&key, ReceiptDetails::new())
        .await
        .unwrap_err()
        .kept_batch()
        .ok_or("missing unanswered receipt batch")?;
    assert_eq!(world.faults_left(), 0);
    let original = seller_wallets
        .seller_wallet
        .app()
        .queued_messages("paykit")
        .await?
        .into_iter()
        .find(|message| message.kept_batch == Some(kept))
        .ok_or("missing original receipt intent")?;
    assert_eq!(original.to, buyer.identity());
    assert_eq!(original.kind, paykit_lib::Kind::PaymentReceipt.as_str());
    let backup = seller_wallets.seller_wallet.backup().await?;
    drop(seller_wallets.seller_wallet);
    peer.receive(None).await?;
    let first = peer
        .app()
        .shared_record(&key)
        .await?
        .ok_or("missing credit")?;
    assert!(first.authenticated);
    let receipt = |value: &[u8]| -> TestResult<_> {
        ActivityRecord::read(value, &peer.identity(), ActivitySide::Payee)?
            .receipt
            .ok_or_else(|| "missing receipt".into())
    };
    let issued = receipt(first.content.value().ok_or("unreadable credit")?)?;
    assert_eq!(issued.hash(), original.hash);
    assert_eq!(issued.message().msg_id, original.msg_id);
    assert_eq!(issued.cert().app_id(), shop_id);
    if matches!(
        history,
        ReceiptHistory::AtRemoval | ReceiptHistory::AfterRemoval
    ) {
        let written = first.written_at_ms.ok_or("undated issued receipt")?;
        let cutoff = if history == ReceiptHistory::AtRemoval {
            written
        } else {
            written - 1
        };
        let mut signer = signer;
        let historical = Box::pin(signer.revoke(
            shop_id,
            Some(cutoff),
            pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
        ))
        .await?;
        assert_eq!(
            historical.standing(&shop_id, &issued.cert().hash()),
            pubky_dispatch_core::records::Standing::Removed {
                distrust_from: cutoff,
                until: None,
            }
        );
        Box::pin(check_receipt_at_removal(
            world,
            &backup,
            &historical,
            issued.cert(),
            &original,
            &seller_wallets.rail,
            cutoff == written,
        ))
        .await?;
        assert_eq!(
            seller_wallets.rail.all_executions().values().sum::<u64>(),
            1
        );
        return Ok(());
    }
    if history == ReceiptHistory::CurrentWrite {
        assert_eq!(first.writer, shop_id);
    } else {
        Box::pin(declare_shop_loss(world, Box::new(signer))).await?;
        Box::pin(follow_recovered_shop(&mut peer)).await?;
        peer.cancel_sent_request(&key, None).await?;
        let successor = peer
            .app()
            .shared_record(&key)
            .await?
            .ok_or("missing cancellation")?;
        assert!(successor.authenticated && successor.version.generation > first.version.generation);
        assert_eq!(successor.writer, peer.app_id());
        let current = ActivityRecord::read(
            successor.content.value().ok_or("unreadable cancellation")?,
            &peer.identity(),
            ActivitySide::Payee,
        )?;
        assert!(current.cancellation.is_some());
        assert_eq!(
            current
                .receipt
                .ok_or("cancellation lost the receipt")?
                .hash(),
            original.hash
        );
    }
    let store = Arc::new(MemoryStore::new());
    let mut restored = Box::pin(Paykit::restore(
        world.app_env(store.clone()),
        Default::default(),
        &backup,
        seller_wallets.rail.clone(),
        Arc::new(TestTimer),
    ))
    .await?;
    if history == ReceiptHistory::CurrentWrite {
        let markers = restored.app().protocol_scan("paykit", b"ir/").await?;
        let [(_, id)] = markers.as_slice() else {
            return Err("expected the unanswered original marker".into());
        };
        assert_eq!(id.as_slice(), kept);
        restored.receive(None).await?;
    } else {
        Box::pin(follow_recovered_shop(&mut restored)).await?;
    }
    let unresolved: Vec<_> = restored
        .notices()
        .await?
        .into_iter()
        .filter(|n| n.kind == NoticeKind::PossiblyDelivered)
        .collect();
    let markers = restored.app().protocol_scan("paykit", b"ir/").await?;
    let notice_id = if history != ReceiptHistory::Unavailable {
        let [notice] = unresolved.as_slice() else {
            return Err("expected one uncertain receipt delivery".into());
        };
        assert_eq!(notice.counterparty, Some(buyer.identity()));
        assert_eq!(notice.msg_id.as_deref(), Some(original.msg_id.as_str()));
        assert_eq!(notice.message_hash, Some(original.hash));
        assert!(markers.is_empty());
        Some(notice.id.clone())
    } else {
        assert!(unresolved.is_empty());
        let [(_, id)] = markers.as_slice() else {
            return Err("expected the unanswered original marker".into());
        };
        assert_eq!(id.as_slice(), kept);
        None
    };
    drop(restored);
    let mut reopened = Box::pin(Paykit::load(
        world.app_env(store),
        Default::default(),
        shop_id,
        seller_wallets.rail.clone(),
        Arc::new(TestTimer),
    ))
    .await?;
    reopened.receive(None).await?;
    if let Some(notice_id) = notice_id {
        assert_eq!(
            reopened
                .notices()
                .await?
                .iter()
                .filter(|n| n.id == notice_id)
                .count(),
            1
        );
        reopened.acknowledge_notice(&notice_id).await?;
        reopened.receive(None).await?;
        assert!(reopened.notices().await?.iter().all(|n| n.id != notice_id));
    } else {
        assert!(reopened
            .notices()
            .await?
            .iter()
            .all(|n| n.kind != NoticeKind::PossiblyDelivered));
        assert_eq!(
            reopened.app().protocol_scan("paykit", b"ir/").await?,
            markers
        );
    }
    assert!(reopened.app().delivery(&original.msg_id).await?.is_none());
    buyer.receive(None).await?;
    assert!(buyer
        .receipts(ReceiptsOf::Request(request))
        .await?
        .is_empty());
    assert_eq!(
        seller_wallets.rail.all_executions().values().sum::<u64>(),
        1
    );
    Ok(())
}

async fn check_receipt_at_removal(
    world: &World,
    backup: &paykit_sdk::PaykitBackup,
    historical: &pubky_dispatch_core::records::IdentityDoc,
    cert: &pubky_dispatch_core::records::AppCert,
    original: &pubky_dispatch_client::app::QueuedMessage,
    rail: &Arc<FakeRail>,
    valid: bool,
) -> TestResult {
    assert!(paykit_lib::scopes::certificate_in_force_at_write(
        historical,
        cert,
        cert.issued_at()
    ));
    assert!(!paykit_lib::scopes::certificate_in_force_at_write(
        historical,
        cert,
        cert.issued_at() - 1
    ));
    let selected = receipt_backup_with_historical_identity(backup, historical)?;
    let store = Arc::new(MemoryStore::new());
    let restored = Box::pin(Paykit::restore(
        world.app_env(store.clone()),
        Default::default(),
        &selected,
        rail.clone(),
        Arc::new(TestTimer),
    ))
    .await;
    if valid {
        let restored = restored?;
        let markers = restored.app().protocol_scan("paykit", b"ir/").await?;
        let [(key, marker)] = markers.as_slice() else {
            return Err("missing verified imported receipt".into());
        };
        let application: serde_json::Value = serde_json::from_slice(marker)?;
        assert_eq!(
            application["d"]["batch"],
            serde_json::to_value(original.kept_batch.ok_or("missing original batch")?)?
        );
        let receipt = format!(
            "/{}/{}",
            pubky_dispatch_core::enc::b64(&original.hash),
            original.msg_id
        );
        assert!(key.ends_with(receipt.as_bytes()));
        assert_eq!(
            application["d"]["identity"],
            serde_json::to_value(historical.signed())?
        );
    } else {
        assert!(
            matches!(
                restored,
                Err(paykit_sdk::PaykitError::Client(
                    pubky_dispatch_client::app::AppError::InvalidData(_)
                ))
            ),
            "the later write has no valid historical authorization"
        );
        let namespace = pubky_dispatch_client::store::client_namespace(&cert.app_id());
        assert!(pubky_dispatch_client::store::StateStore::scan(
            store.as_ref(),
            &namespace,
            b"",
            None,
            1
        )?
        .is_empty());
    }
    Ok(())
}

/// Select a later, identity-signed document from the same historical service generation.
/// The original signed operation, certificate, service proof and receipt stay byte-identical.
fn receipt_backup_with_historical_identity(
    backup: &paykit_sdk::PaykitBackup,
    historical: &pubky_dispatch_core::records::IdentityDoc,
) -> TestResult<paykit_sdk::PaykitBackup> {
    use paykit_sdk::{read_backup_layer, write_backup_layer};
    use pubky_dispatch_core::enc::{b64, unb64};
    use pubky_dispatch_core::records::IdentityDoc;

    let mut selected: serde_json::Value = serde_json::from_slice(&backup.to_bytes()?)?;
    let layer = &mut selected["layers"][0];
    assert_eq!(layer["name"], "paykit");
    let raw = unb64(layer["data"].as_str().ok_or("missing owner layer")?)?;
    let mut entries = read_backup_layer(&raw).ok_or("unreadable owner layer")?;
    let (_, value) = entries
        .iter_mut()
        .find(|(k, _)| k.starts_with(b"ri/"))
        .ok_or("missing original receipt intent")?;
    let mut application: serde_json::Value = serde_json::from_slice(value)?;
    let previous = IdentityDoc::verify(
        &serde_json::from_value(application["d"]["identity"].clone())?,
        &historical.identity(),
    )?;
    previous.check_successor(historical)?;
    assert_eq!(previous.generation(), historical.generation());
    application["d"]["identity"] = serde_json::to_value(historical.signed())?;
    *value = serde_json::to_vec(&application)?;
    layer["data"] = b64(&write_backup_layer(&entries)).into();
    Ok(paykit_sdk::PaykitBackup::from_bytes(&serde_json::to_vec(
        &selected,
    )?)?)
}

#[tokio::test]
async fn test_payment_dated_before_its_request_is_flagged_on_both_services() -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(dated_before_the_request(&world)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

/// The method dates the buyer's payment a millisecond before the request, with no tolerance:
/// the shop's wallet flags the evidence and credits nothing (Paykit spec 7.1).
async fn dated_before_the_request(world: &World) -> TestResult {
    let SellerWallets {
        mut buyer,
        mut seller_wallet,
        rail,
        ..
    } = Box::pin(enrolled_seller_wallets(world)).await?;
    let created = world.now_ms();
    let request = seller_wallet
        .send_request(
            buyer.identity(),
            invoice("btc-lightning-bolt11", "lnbc1early")?,
        )
        .await?
        .request
        .ok_or("request was not sent")?;
    buyer.receive(None).await?;
    rail.next(paykit_sdk::rail::Behaviour::Hang);
    let pending = buyer
        .pay_request(&request, PayOptions::default())
        .await
        .outcome?;
    rail.settle_at(&pending.attempt_id(), created - 1);
    world.advance_ms(1_000);
    buyer.resume_payments().await?;
    seller_wallet.receive(None).await?;
    let sale = seller_wallet
        .payee_activity()
        .await?
        .into_iter()
        .find(|a| a.request_hash == Some(request.request_hash))
        .ok_or("request missing")?;
    let refused = seller_wallet
        .verify_payment(&sale.record)
        .await
        .expect_err("evidence dated before the request");
    assert_eq!(
        refused.refusal(),
        Some(&paykit_sdk::Refusal::PaymentTimeOutside {
            paid_at_ms: created - 1
        })
    );
    assert!(seller_wallet.confirm_payment(&sale.record).await.is_err());
    let after = seller_wallet
        .payee_activity()
        .await?
        .into_iter()
        .find(|a| a.record == sale.record)
        .ok_or("sale missing")?;
    assert_eq!(after.status, PayeeStatus::ProofReceived);
    Ok(())
}
