//! A second app of the payer presents the proof of one request's payment as the proof of
//! another request of the same payee, which another of the payee's apps sent. Either
//! occurrence may be credited; the app whose credit loses tells its user (Paykit spec 6,
//! Settlement marks, and 8.1 step 4; conformance `settlement_credited_once`).
use super::*;

use paykit_sdk::SettlementSubject;
use pubky_dispatch_client::app::OutgoingMessage;

/// Two selling apps of one shop, each holding a request of the buyer that presents one
/// payment's proof: `first` paid by the buyer's wallet, `second` given the same proof by
/// the buyer's second app.
struct ReusedProof {
    a: Paykit,
    b: Paykit,
    buyer: Paykit,
    second_app: Paykit,
    rail: Arc<FakeRail>,
    first: RequestRef,
    second: RequestRef,
    first_record: [u8; 32],
    second_record: [u8; 32],
    /// The signed proof's hash in the first record.
    first_proof: [u8; 32],
    /// `a`'s local store, to restore it in place.
    a_store: Arc<MemoryStore>,
    /// The shop's identity manager, to declare its provider lost.
    shop_signer: Box<Signer>,
}

async fn reused_proof(world: &World) -> TestResult<ReusedProof> {
    let buyer_signer = setup_identity(world, "buyer", "https://buyer.payment.test").await?;
    let shop_signer = setup_identity(world, "shop", "https://shop.payment.test").await?;
    let rail = Arc::new(FakeRail::with_clock(world.clock().clone()));
    let pay = || AppScopes::new().pay().manage_contacts().build();
    let (mut buyer, buyer_signer) = join(
        world,
        buyer_signer,
        "buyer",
        "buyer-wallet",
        pay()?,
        Arc::new(MemoryStore::new()),
        &rail,
    )
    .await?;
    let (mut second_app, _) = join(
        world,
        buyer_signer,
        "buyer",
        "buyer-second-app",
        pay()?,
        Arc::new(MemoryStore::new()),
        &rail,
    )
    .await?;
    let request = || AppScopes::new().request().manage_contacts().build();
    let a_store = Arc::new(MemoryStore::new());
    let (mut a, shop_signer) = join(
        world,
        shop_signer,
        "shop",
        "instance-a",
        request()?,
        Arc::clone(&a_store),
        &rail,
    )
    .await?;
    let (mut b, shop_signer) = join(
        world,
        shop_signer,
        "shop",
        "instance-b",
        request()?,
        Arc::new(MemoryStore::new()),
        &rail,
    )
    .await?;
    buyer.app_mut().invite(&a.identity()).await?;
    a.app_mut().invite(&buyer.identity()).await?;
    b.receive(None).await?;
    second_app.receive(None).await?;
    // Same endpoint, same payload, same amount.
    let first = a
        .send_request(
            buyer.identity(),
            invoice("btc-lightning-bolt11", "ln-shop")?,
        )
        .await?
        .request
        .ok_or("first request not sent")?;
    let second = b
        .send_request(
            buyer.identity(),
            invoice("btc-lightning-bolt11", "ln-shop")?,
        )
        .await?
        .request
        .ok_or("second request not sent")?;
    // The buyer's wallet pays the first request once.
    buyer.receive(None).await?;
    let paid = buyer
        .pay_request(&first, PayOptions::default())
        .await
        .outcome?;
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(rail.all_executions().values().sum::<u64>(), 1);
    a.receive(None).await?;
    b.receive(None).await?;
    let first_record = record_of(&a, &first).await?;
    let second_record = record_of(&b, &second).await?;
    assert_eq!(status_of(&a, &first).await?, PayeeStatus::ProofReceived);
    // The buyer's second app presents the first payment's proof for the second request.
    let signed = signed_proof(&a, &first_record).await?;
    let paykit_lib::Body::PaymentProof(mut reused) = signed.body().clone() else {
        return Err("the first record holds no payment proof".into());
    };
    reused.payment_app_id = b.app_id();
    let mut message =
        OutgoingMessage::new(a.identity(), "paykit.payment_proof", reused.to_body(1)?);
    message.refs = vec![second.request_hash];
    second_app.receive(None).await?;
    second_app.app_mut().send(message).await?;
    for _ in 0..2 {
        a.receive(None).await?;
        b.receive(None).await?;
    }
    for shop in [&a, &b] {
        for request in [&first, &second] {
            assert_eq!(status_of(shop, request).await?, PayeeStatus::ProofReceived);
        }
    }
    Ok(ReusedProof {
        a,
        b,
        buyer,
        second_app,
        rail,
        first,
        second,
        first_record,
        second_record,
        first_proof: signed.hash(),
        a_store,
        shop_signer: Box::new(shop_signer),
    })
}

async fn signed_proof(
    shop: &Paykit,
    record: &[u8; 32],
) -> TestResult<paykit_lib::records::StoredMessage> {
    let stored = shop
        .app()
        .shared_record(record)
        .await?
        .ok_or("missing record")?;
    let activity = paykit_lib::records::ActivityRecord::read(
        stored.content.value().ok_or("unreadable record")?,
        &shop.identity(),
        paykit_lib::records::ActivitySide::Payee,
    )?;
    Ok(activity.proof.ok_or("record holds no proof")?)
}

async fn payee_view(shop: &Paykit, request: &RequestRef) -> TestResult<paykit_sdk::PayeeActivity> {
    Ok(shop
        .payee_activity()
        .await?
        .into_iter()
        .find(|a| a.request_hash == Some(request.request_hash))
        .ok_or("request missing")?)
}

async fn status_of(shop: &Paykit, request: &RequestRef) -> TestResult<PayeeStatus> {
    Ok(payee_view(shop, request).await?.status)
}

async fn record_of(shop: &Paykit, request: &RequestRef) -> TestResult<[u8; 32]> {
    Ok(payee_view(shop, request).await?.record)
}

/// `wallet` holds exactly one notice that the settlement is credited elsewhere, naming
/// `record` and `proof`, from `payer`. Returns its ID.
async fn told_once(
    wallet: &Paykit,
    record: [u8; 32],
    proof: [u8; 32],
    payer: [u8; 32],
) -> TestResult<String> {
    let told = credited_elsewhere(wallet).await?;
    let [notice] = told.as_slice() else {
        return Err(format!("expected one credited-elsewhere notice, got {told:?}").into());
    };
    assert_eq!(
        notice.settlement,
        Some(SettlementSubject::CreditedElsewhere { record, proof })
    );
    assert_eq!(notice.counterparty, Some(payer));
    Ok(notice.id.clone())
}

#[tokio::test]
async fn test_settlement_credited_elsewhere_notice_tells_the_losing_instance() -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(losing_instance_told(&world)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

async fn losing_instance_told(world: &World) -> TestResult {
    let ReusedProof {
        mut a,
        mut b,
        mut buyer,
        mut second_app,
        rail,
        first,
        second,
        first_record,
        second_record,
        first_proof,
        ..
    } = Box::pin(reused_proof(world)).await?;
    let payer = buyer.identity();
    assert!(a.verify_payment(&first_record).await?.is_some());
    assert!(b.verify_payment(&second_record).await?.is_some());
    assert!(
        Box::pin(b.confirm_payment_with(&second_record, ReceiptDetails::new()))
            .await?
            .is_some()
    );
    assert!(
        Box::pin(a.confirm_payment_with(&first_record, ReceiptDetails::new()))
            .await?
            .is_none()
    );
    told_once(&a, first_record, first_proof, payer).await?;
    buyer.receive(None).await?;
    second_app.receive(None).await?;
    for wallet in [&b, &buyer, &second_app] {
        assert!(credited_elsewhere(wallet).await?.is_empty());
    }
    // Repeats, once each app has read the other's credit, raise no second notice.
    a.receive(None).await?;
    b.receive(None).await?;
    assert!(a.verify_payment(&first_record).await?.is_none());
    assert!(
        Box::pin(a.confirm_payment_with(&first_record, ReceiptDetails::new()))
            .await?
            .is_none()
    );
    let id = told_once(&a, first_record, first_proof, payer).await?;
    assert!(credited_elsewhere(&b).await?.is_empty());
    // An acknowledged notice stays acknowledged.
    a.acknowledge_notice(&id).await?;
    assert!(a.verify_payment(&first_record).await?.is_none());
    assert!(credited_elsewhere(&a).await?.is_empty());
    assert_eq!(status_of(&a, &first).await?, PayeeStatus::ProofReceived);
    assert_eq!(status_of(&b, &second).await?, PayeeStatus::Receipted);
    assert_eq!(rail.all_executions().values().sum::<u64>(), 1);
    Ok(())
}

#[tokio::test]
async fn test_settlement_credited_elsewhere_notice_after_reading_the_other_credit() -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(told_after_reading_the_other_credit(&world)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

async fn told_after_reading_the_other_credit(world: &World) -> TestResult {
    let ReusedProof {
        mut a,
        mut b,
        buyer,
        rail,
        first_record,
        second_record,
        first_proof,
        ..
    } = Box::pin(reused_proof(world)).await?;
    assert!(b.verify_payment(&second_record).await?.is_some());
    assert!(
        Box::pin(b.confirm_payment_with(&second_record, ReceiptDetails::new()))
            .await?
            .is_some()
    );
    a.receive(None).await?;
    // A reads B's credit before its payment method is asked.
    let checks = rail.proof_checks().len();
    assert!(a.verify_payment(&first_record).await?.is_none());
    assert_eq!(rail.proof_checks().len(), checks);
    told_once(&a, first_record, first_proof, buyer.identity()).await?;
    assert!(credited_elsewhere(&b).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn test_settlement_credited_elsewhere_notice_from_another_record_alone() -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(told_from_another_record_alone(&world)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

/// A holds B's credited record but no retained receipt of it, so only that record shows
/// where the settlement is credited (Paykit spec 6 and 8.1 step 4).
async fn told_from_another_record_alone(world: &World) -> TestResult {
    let ReusedProof {
        mut a,
        mut b,
        buyer,
        rail,
        first_record,
        second_record,
        first_proof,
        ..
    } = Box::pin(reused_proof(world)).await?;
    assert!(b.verify_payment(&second_record).await?.is_some());
    assert!(
        Box::pin(b.confirm_payment_with(&second_record, ReceiptDetails::new()))
            .await?
            .is_some()
    );
    a.receive(None).await?;
    // Reading B's credit retained its receipt; forget it, keeping B's record.
    let retained = a.app().protocol_scan("paykit", b"rc/").await?;
    assert!(!retained.is_empty());
    let forget: Vec<_> = retained
        .into_iter()
        .map(|(key, _)| pubky_dispatch_client::app::LocalWrite::Delete { key })
        .collect();
    a.app_mut().protocol_commit("paykit", &forget).await?;
    let checks = rail.proof_checks().len();
    assert!(a.verify_payment(&first_record).await?.is_none());
    assert_eq!(rail.proof_checks().len(), checks);
    assert!(a.app().protocol_scan("paykit", b"rc/").await?.is_empty());
    told_once(&a, first_record, first_proof, buyer.identity()).await?;
    assert!(credited_elsewhere(&b).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn test_settlement_credited_elsewhere_notice_not_raised_for_own_retained_receipt(
) -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(own_retained_receipt_not_told(&world)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

/// A credits its record and retains the receipt; then its provider is lost, and the record
/// comes back without that receipt. The retained receipt credits this very occurrence, so
/// the record is not credited again, and nothing tells of a credit elsewhere (Paykit spec 6,
/// "Verified receipts", and 8.1 step 4).
async fn own_retained_receipt_not_told(world: &World) -> TestResult {
    use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};

    let ReusedProof {
        mut a,
        b,
        buyer,
        second_app,
        rail,
        first,
        first_record,
        a_store,
        shop_signer,
        ..
    } = Box::pin(reused_proof(world)).await?;
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayeeActivity.name(),
            Collection::PayeeActivity.fixed_policy(),
        ),
        &natural_key::request_record(&a.identity(), &first.request_hash),
    );
    assert_eq!(a.app().record_key(&target)?, first_record);
    let unreceipted = a
        .app()
        .shared_record(&first_record)
        .await?
        .ok_or("missing first record")?
        .content
        .value()
        .ok_or("unreadable first record")?
        .to_vec();
    let before_credit = a.backup().await?;
    assert!(
        Box::pin(a.confirm_payment_with(&first_record, ReceiptDetails::new()))
            .await?
            .is_some()
    );
    assert_eq!(a.retained_payee_receipts().await?.len(), 1);
    let app_id = a.app_id();
    drop((a, b, buyer, second_app));
    Box::pin(declare_shop_loss(world, shop_signer)).await?;
    // A restores a backup taken before the credit in place: its retained receipt stays.
    let restored = Box::pin(Paykit::restore(
        world.app_env(a_store.clone()),
        Default::default(),
        &before_credit,
        rail.clone(),
        Arc::new(TestTimer),
    ))
    .await?;
    drop(restored);
    let mut a = Box::pin(Paykit::load(
        world.app_env(a_store),
        Default::default(),
        app_id,
        rail.clone(),
        Arc::new(TestTimer),
    ))
    .await?;
    Box::pin(follow_recovered_shop(&mut a)).await?;
    // The record as it stood before the credit, as an upload of that older copy would bring
    // it back.
    a.app_mut()
        .put_record(&target, &unreceipted, Vec::new())
        .await?;
    assert_eq!(a.retained_payee_receipts().await?.len(), 1);
    let checks = rail.proof_checks().len();
    assert!(a.verify_payment(&first_record).await?.is_none());
    assert!(
        Box::pin(a.confirm_payment_with(&first_record, ReceiptDetails::new()))
            .await?
            .is_none()
    );
    // The retained receipt decided it before the method's check.
    assert_eq!(rail.proof_checks().len(), checks);
    assert!(credited_elsewhere(&a).await?.is_empty());
    assert_eq!(rail.all_executions().values().sum::<u64>(), 1);
    Ok(())
}

#[tokio::test]
async fn test_settlement_credited_elsewhere_notice_not_raised_for_unconfirmed_payment() -> TestResult
{
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(unconfirmed_payment_not_told(&world)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

/// One request and no competing credit: the shop's payment method holds no such payment.
async fn unconfirmed_payment_not_told(world: &World) -> TestResult {
    let buyer_signer = setup_identity(world, "buyer", "https://buyer.payment.test").await?;
    let shop_signer = setup_identity(world, "shop", "https://shop.payment.test").await?;
    let rail = Arc::new(FakeRail::with_clock(world.clock().clone()));
    let shop_rail = Arc::new(FakeRail::with_clock(world.clock().clone()));
    let (mut buyer, _) = join(
        world,
        buyer_signer,
        "buyer",
        "buyer-wallet",
        AppScopes::new().pay().manage_contacts().build()?,
        Arc::new(MemoryStore::new()),
        &rail,
    )
    .await?;
    let (mut shop, _) = join(
        world,
        shop_signer,
        "shop",
        "shop-wallet",
        AppScopes::new().request().manage_contacts().build()?,
        Arc::new(MemoryStore::new()),
        &shop_rail,
    )
    .await?;
    buyer.app_mut().invite(&shop.identity()).await?;
    shop.app_mut().invite(&buyer.identity()).await?;
    let (_, request, record) = Box::pin(paid_request(
        &mut shop,
        buyer,
        "btc-lightning-bolt11",
        "ln-unconfirmed",
    ))
    .await?;
    assert!(shop.verify_payment(&record).await?.is_none());
    assert!(
        Box::pin(shop.confirm_payment_with(&record, ReceiptDetails::new()))
            .await?
            .is_none()
    );
    // The method was asked each time, and said no: nothing tells of a credit elsewhere.
    assert_eq!(shop_rail.proof_checks().len(), 2);
    assert!(shop.notices().await?.is_empty());
    assert_eq!(
        status_of(&shop, &request).await?,
        PayeeStatus::ProofReceived
    );
    Ok(())
}
