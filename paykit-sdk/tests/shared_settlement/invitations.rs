//! Invitation references follow delivered requests without authorizing a payment.

use super::*;
use paykit_sdk::{MessageDelivery, Refusal, RequestStatus, SentRequest};
use pubky_dispatch_client::app::AppEvent;
use pubky_dispatch_client::client::{Credentials, DispatchClient};
use pubky_dispatch_client::transport::{Request, Response};
use pubky_dispatch_core::enc::{pubky_id, unb64_array};
use std::sync::Mutex;

#[tokio::test]
async fn test_sibling_wallet_reads_invitations_without_granting_request_scope() -> TestResult {
    invited_requests(false).await
}

#[tokio::test]
async fn test_restored_wallet_reads_invitations_created_after_its_backup() -> TestResult {
    invited_requests(true).await
}

async fn invited_requests(restore_creator: bool) -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(delivered_requests(&world, restore_creator)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

async fn delivered_requests(world: &World, restore_creator: bool) -> TestResult {
    let rail = Arc::new(FakeRail::with_clock(world.clock().clone()));
    let mut buyer_signer =
        Box::pin(setup_identity(world, "buyer", "https://buyer.payment.test")).await?;
    let mut creator = Box::pin(join(
        world,
        &mut buyer_signer,
        "buyer",
        "invite-creator",
        AppScopes::new().pay().manage_contacts().build()?,
        Arc::new(MemoryStore::new()),
        &rail,
    ))
    .await?;
    let mut receiver = Box::pin(join(
        world,
        &mut buyer_signer,
        "buyer",
        "receiving-wallet",
        AppScopes::new().pay().build()?,
        Arc::new(MemoryStore::new()),
        &rail,
    ))
    .await?;
    // The creator's saved state contains neither invitation nor any host note about it.
    let backup = creator.backup().await?;
    let first_code = creator
        .app_mut()
        .register_invite_code(world.now_ms() + 3_600_000, 1)
        .await?;
    let second_code = creator
        .app_mut()
        .register_invite_code(world.now_ms() + 3_600_000, 1)
        .await?;
    drop(creator);

    let mut seller_signer =
        Box::pin(setup_identity(world, "shop", "https://shop.payment.test")).await?;
    let label = paykit_lib::Label::new("checkout")?;
    let mut seller = Box::pin(join(
        world,
        &mut seller_signer,
        "shop",
        "labelled-seller",
        AppScopes::new().request_label(&label).build()?,
        Arc::new(MemoryStore::new()),
        &rail,
    ))
    .await?;
    // Holding the payer's code does not let another app of the seller act as a payee.
    let mut payer_only = Box::pin(join(
        world,
        &mut seller_signer,
        "shop",
        "payer-only",
        AppScopes::new().pay().build()?,
        Arc::new(MemoryStore::new()),
        &rail,
    ))
    .await?;
    let before = world.requests_sent();
    let refused = Box::pin(payer_only.send_request(
        receiver.identity(),
        request("unpermitted")?.with_invite_code(first_code.code.clone()),
    ))
    .await
    .unwrap_err();
    assert!(matches!(
        refused.refusal(),
        Some(Refusal::ScopeMissing(scope)) if scope == "paykit_request or paykit_request:<label>"
    ));
    assert_eq!(world.requests_sent(), before);
    assert!(payer_only.app().queued_messages("paykit").await?.is_empty());
    drop(payer_only);

    // Observe the actual sealed request and answer without changing either. The sender
    // loses that answer, so its original signed request stays queued.
    let appends = Arc::new(Mutex::new(Vec::<(Request, Response)>::new()));
    let observed = Arc::clone(&appends);
    world.distort(move |request, response| {
        if request.method == "POST" && request.path_and_query.contains("/inbox?") {
            observed
                .lock()
                .unwrap()
                .push((request.clone(), response.clone()));
        }
    });
    world.lose_answer("POST", "/inbox");
    let first = Box::pin(seller.send_request(
        receiver.identity(),
        request("first")?.with_invite_code(first_code.code.clone()),
    ))
    .await?;
    assert!(matches!(first.delivery, MessageDelivery::Queued { .. }));
    assert_eq!(world.faults_left(), 0);
    let (sent, answer) = appends.lock().unwrap()[0].clone();
    assert_eq!(
        sent.header("Dispatch-Invite-Code"),
        Some(first_code.code.as_str())
    );
    assert!((200..300).contains(&answer.status));
    let apps_version = sent
        .path_and_query
        .split_once('?')
        .and_then(|(_, query)| query.strip_prefix("apps_version="))
        .ok_or("append has no directory version")?
        .parse()?;
    let inbox = receiver.app().own_identity().inbox();
    let retrying_sender = DispatchClient::new(
        &inbox.url,
        receiver.identity(),
        Credentials::App {
            identity: seller.identity(),
            keys: world.app_keys(&world.identity("shop")?, "labelled-seller")?,
            cert: seller.app().cert().clone(),
        },
        Some(inbox.service_key),
        world.transport(),
        world.clock().clone(),
    )?;
    // The public request API signs a different HTTP header around the exact same sealed
    // envelope. This is a retry, not a new payment request or a newly sealed message.
    let retried = retrying_sender
        .append(sent.body.clone(), apps_version, Some(&second_code.code))
        .await?;
    let first_answer: serde_json::Value = serde_json::from_slice(&answer.body)?;
    assert_eq!(
        retried.entry_id,
        unb64_array::<16>(
            first_answer["entry_id"]
                .as_str()
                .ok_or("entry ID missing")?
        )?
    );
    assert_eq!(
        retried.accepted_at,
        pubky_dispatch_core::time::parse_rfc3339(
            first_answer["accepted_at"]
                .as_str()
                .ok_or("acceptance time missing")?
        )?
    );
    {
        let observed = appends.lock().unwrap();
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[1].0.body, sent.body);
        assert_eq!(
            observed[1].0.header("Dispatch-Invite-Code"),
            Some(second_code.code.as_str())
        );
        assert_eq!(observed[1].1.body, answer.body);
    }
    let registered = receiver.app_mut().allow_list().await?.invite_codes;
    let unused = registered
        .iter()
        .find(|code| code.code_hash == second_code.code_hash)
        .ok_or("second invitation disappeared")?;
    assert_eq!(unused.max_uses, 1);
    assert_eq!(unused.uses, 0);
    // Flush still uses the original queued request. The second single-use code remains
    // available for the next distinct request, proving that the retry did not spend it.
    seller.flush().await?;
    assert!(matches!(
        seller.message_delivery(&first.msg_id).await?,
        Some(MessageDelivery::Accepted { .. })
    ));
    let second = Box::pin(seller.send_request(
        receiver.identity(),
        request("second")?.with_invite_code(second_code.code.clone()),
    ))
    .await?;
    assert!(matches!(second.delivery, MessageDelivery::Accepted { .. }));
    let ordinary = Box::pin(seller.send_request(receiver.identity(), request("ordinary")?)).await?;
    assert!(matches!(
        ordinary.delivery,
        MessageDelivery::Accepted { .. }
    ));
    assert_ne!(first.request, second.request);
    assert_ne!(first.msg_id, second.msg_id);
    assert_eq!(seller.payee_activity().await?.len(), 3);

    if restore_creator {
        receiver = Box::pin(Paykit::restore(
            world.app_env(Arc::new(MemoryStore::new())),
            Default::default(),
            &backup,
            rail.clone(),
            Arc::new(TestTimer),
        ))
        .await?;
    }
    let expected = [
        (&first, Some(first_code.code_hash), "first"),
        (&second, Some(second_code.code_hash), "second"),
        (&ordinary, None, "ordinary"),
    ];
    Box::pin(read_invitations(&mut receiver, &expected, label.as_str())).await?;
    assert!(receiver.payments().await?.is_empty());
    assert!(rail.all_pay_calls().is_empty());
    assert!(rail.all_executions().is_empty());
    Ok(())
}

#[tokio::test]
async fn test_request_with_used_up_invite_code_is_delivered_after_admission() -> TestResult {
    // From a seller the payer admits only later, and from one it admits already.
    refused_code_requests(false, false).await?;
    refused_code_requests(false, true).await
}

#[tokio::test]
async fn test_request_with_expired_invite_code_is_delivered_after_admission() -> TestResult {
    refused_code_requests(true, false).await
}

async fn refused_code_requests(expired: bool, admitted_first: bool) -> TestResult {
    for backend in [Backend::Scripted, Backend::Service] {
        let Some(world) = World::start(backend)? else {
            continue;
        };
        let result = Box::pin(delivered_after_admission(&world, expired, admitted_first)).await;
        world.close().await?;
        result?;
    }
    Ok(())
}

async fn delivered_after_admission(
    world: &World,
    expired: bool,
    admitted_first: bool,
) -> TestResult {
    let rail = Arc::new(FakeRail::with_clock(world.clock().clone()));
    let mut buyer_signer =
        Box::pin(setup_identity(world, "buyer", "https://buyer.payment.test")).await?;
    let mut buyer = Box::pin(join(
        world,
        &mut buyer_signer,
        "buyer",
        "wallet",
        AppScopes::new().pay().manage_contacts().build()?,
        Arc::new(MemoryStore::new()),
        &rail,
    ))
    .await?;
    let label = paykit_lib::Label::new("checkout")?;
    // Every request to the buyer's Dispatch (`PUT /peers`, `GET /directory`, `POST /inbox`
    // and the buyer's own calls), with its invite code header and the answer it got.
    let account = format!("/v1/{}/", pubky_id(&buyer.identity()));
    let calls = Arc::new(Mutex::new(Vec::<Call>::new()));
    let observed = Arc::clone(&calls);
    world.distort(move |request, response| {
        if request.path_and_query.contains(&account) {
            let error = serde_json::from_slice::<serde_json::Value>(&response.body)
                .ok()
                .and_then(|body| body.get("code")?.as_str().map(str::to_owned));
            observed.lock().unwrap().push(Call {
                method: request.method.clone(),
                path: request.path_and_query.clone(),
                invite_code: request.header("Dispatch-Invite-Code").map(str::to_owned),
                status: response.status,
                error,
            });
        }
    });

    let life = if expired { 60_000 } else { 3_600_000 };
    let code = buyer
        .app_mut()
        .register_invite_code(world.now_ms() + life, 1)
        .await?;
    let used = if expired {
        world.advance_ms(120_000);
        None
    } else {
        // shop-b uses the code's only use.
        let (_shop_b_signer, mut shop_b) =
            Box::pin(labelled_seller(world, "shop-b", &label, &rail)).await?;
        let used = Box::pin(shop_b.send_request(
            buyer.identity(),
            request("used")?.with_invite_code(code.code.clone()),
        ))
        .await?;
        assert!(matches!(used.delivery, MessageDelivery::Accepted { .. }));
        Some(used)
    };

    // A used-up or expired code admits no one (Dispatch spec 7).
    let (_shop_c_signer, mut shop_c) =
        Box::pin(labelled_seller(world, "shop-c", &label, &rail)).await?;
    if admitted_first {
        // The payer already admits shop-c, as a returning customer it allowed.
        buyer.allow_connect(&shop_c.identity()).await?;
    }
    let sent = calls.lock().unwrap().len();
    let waiting = Box::pin(shop_c.send_request(
        buyer.identity(),
        request("admitted")?.with_invite_code(code.code.clone()),
    ))
    .await?;
    assert!(matches!(
        waiting.delivery,
        MessageDelivery::WaitingForAdmission { .. }
    ));
    {
        let tried = &calls.lock().unwrap()[sent..];
        if admitted_first {
            // Admitted otherwise, shop-c's identity delivery and directory read are
            // served; only the append, which presents the code, needs a usable one and is
            // refused (Dispatch spec 7, Redeeming).
            let refused: Vec<&Call> = tried
                .iter()
                .filter(|call| !(200..300).contains(&call.status))
                .collect();
            assert!(
                matches!(
                    refused.as_slice(),
                    [call] if call.method == "POST"
                        && call.path.contains("/inbox?")
                        && call.invite_code.as_deref() == Some(code.code.as_str())
                        && call.status == 403
                        && call.error.as_deref() == Some("not_admitted")
                ),
                "the refused request was not the append that presented the code: {tried:?}"
            );
        } else {
            // shop-c presented the code and was refused for it, by whichever request of
            // the delivery went first; no request that presented it was taken.
            assert!(
                tried.iter().any(|call| {
                    call.invite_code.as_deref() == Some(code.code.as_str())
                        && call.status == 403
                        && call.error.as_deref() == Some("not_admitted")
                }),
                "no refused request presented the code: {tried:?}"
            );
            assert!(
                tried
                    .iter()
                    .filter(|call| call.invite_code.is_some())
                    .all(|call| call.status == 403),
                "a request that presented the code was taken: {tried:?}"
            );
        }
    }

    if !admitted_first {
        buyer.allow_connect(&shop_c.identity()).await?;
    }
    // From here on the payer does nothing more to let the request in.
    let admitted = calls.lock().unwrap().len();
    let mut delivery = None;
    for _ in 0..8 {
        world.advance_ms(60_000);
        shop_c.receive(None).await?;
        shop_c.flush().await?;
        delivery = shop_c.message_delivery(&waiting.msg_id).await?;
        if matches!(delivery, Some(MessageDelivery::Accepted { .. })) {
            break;
        }
    }
    assert!(
        matches!(delivery, Some(MessageDelivery::Accepted { .. })),
        "request after admission: {delivery:?}"
    );
    // The refused code is not presented again by any request, identity delivery,
    // directory read or append; the same message goes by ordinary admission (Dispatch
    // spec 11).
    let retries = calls.lock().unwrap()[admitted..].to_vec();
    assert!(
        retries.iter().all(|call| call.invite_code.is_none()),
        "a request after admission presented a code: {retries:?}"
    );
    assert!(retries
        .iter()
        .rfind(|call| call.method == "POST" && call.path.contains("/inbox?"))
        .is_some_and(|call| (200..300).contains(&call.status)));

    let mut expected = Vec::new();
    if let Some(used) = &used {
        expected.push((used, Some(code.code_hash), "used"));
    }
    expected.push((&waiting, None, "admitted"));
    Box::pin(read_invitations(&mut buyer, &expected, label.as_str())).await
}

/// A request to a Dispatch as the test saw it, and the answer it got.
#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    invite_code: Option<String>,
    status: u16,
    /// The error code of an error answer (Dispatch wire 7.6).
    error: Option<String>,
}

fn request(reference: &str) -> TestResult<RequestDraft> {
    Ok(RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("0.00025")?,
        },
        PaymentReference::new(reference)?,
        RequestDestination::Endpoints(BTreeMap::from([(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
            PaymentEndpointPayload::new("invoice")?,
        )])),
    ))
}

async fn labelled_seller(
    world: &World,
    name: &str,
    label: &paykit_lib::Label,
    rail: &Arc<FakeRail>,
) -> TestResult<(Signer, Paykit)> {
    let mut signer = Box::pin(setup_identity(
        world,
        name,
        &format!("https://{name}.payment.test"),
    ))
    .await?;
    let seller = Box::pin(join(
        world,
        &mut signer,
        name,
        "seller",
        AppScopes::new().request_label(label).build()?,
        Arc::new(MemoryStore::new()),
        rail,
    ))
    .await?;
    Ok((signer, seller))
}

async fn read_invitations(
    receiver: &mut Paykit,
    expected: &[(&SentRequest, Option<[u8; 32]>, &str)],
    label: &str,
) -> TestResult {
    let mut received = BTreeMap::new();
    for _ in 0..8 {
        let read = receiver.receive(None).await?;
        for event in &read.report.events {
            if let AppEvent::MessageReceived {
                msg_id, receipt, ..
            } = event
            {
                assert!(received
                    .insert(msg_id.clone(), receipt.invite_code_hash)
                    .is_none());
            }
        }
        if received.len() == expected.len() && read.records_unlisted.is_none() {
            break;
        }
    }
    assert_eq!(received.len(), expected.len());
    for (sent, invite, reference) in expected {
        assert_eq!(received.get(&sent.msg_id), Some(invite));
        let request = sent.request.ok_or("request was not recorded")?;
        let view = receiver.request(&request).await?;
        assert_eq!(view.request, request);
        assert_eq!(view.payment_reference, *reference);
        assert_eq!(view.label.as_deref(), Some(label));
        assert_eq!(view.status, RequestStatus::Open);
    }
    Ok(())
}
