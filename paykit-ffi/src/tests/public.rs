//! Public Payment Endpoints (Paykit spec 4) and outbox delivery (Dispatch spec 11).

use super::{
    method::Account,
    payee::{invalid, refused},
    refusal::categorized,
    signer,
    wallet::{configured_host, enrolled_payer, host, run},
    TestResult,
};
use crate::{
    AccountEvent, MessageDelivery, NativeWallet, PublicEndpoint, PublicationState, RecordBaseCause,
    RuntimeTimer, WalletError, WalletEventData,
};
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{AppScopes, Paykit, RequestDestination, RequestDraft};
use pubky_dispatch_client::{
    app::{Publication, EVENT_ID_LEN},
    store::MemoryStore,
    testing::Seeds,
    transport::{BoxFuture, FirstSend, Request, Response, Transport, TransportError},
};
use pubky_dispatch_core::{
    enc::{b64, zbase32_encode},
    http::{header, sign_response, BodyField, ReceivedHeaders, ReceivedRequest, ResponseParts},
    keys::IdentityKey,
};
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    error::Error,
    path::Path,
    sync::{Arc, Mutex},
};

const IDENTIFIER: &str = "btc-lightning-bolt11";
const UNKNOWN_ID: &str = "00000000-0000-4000-8000-000000000000";

fn endpoint(identifier: &str, payload: &str) -> PublicEndpoint {
    PublicEndpoint {
        identifier: identifier.into(),
        payload: payload.into(),
    }
}

async fn public_endpoints(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_, wallet, _, _) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    assert!(wallet.own_public_endpoints().await?.is_empty());
    let offer = endpoint(IDENTIFIER, "lnbc1public");
    for result in [
        wallet
            .set_public_endpoint(offer.identifier.clone(), offer.payload.clone())
            .await,
        wallet.set_public_endpoints(vec![offer], None).await,
    ] {
        let (case, failure) = result
            .err()
            .and_then(categorized)
            .ok_or("expected a categorized publication refusal")?;
        assert_eq!(case, "needs_user");
        assert_eq!(failure.code(), "scope_missing");
    }
    assert_eq!(
        wallet.remove_public_endpoint(IDENTIFIER.into()).await?,
        PublicationState::NotPublishing
    );
    assert_eq!(
        wallet
            .set_public_endpoints(vec![], Some(world.now_ms()))
            .await?,
        PublicationState::NotPublishing
    );
    assert_eq!(
        wallet.update_own_record().await?,
        PublicationState::NotPublishing
    );
    assert!(wallet.own_public_endpoints().await?.is_empty());
    wallet.shutdown().await?;
    assert!(matches!(
        wallet.own_public_endpoints().await,
        Err(WalletError::Closed)
    ));
    assert!(matches!(
        wallet.update_own_record().await,
        Err(WalletError::Closed)
    ));
    Ok(())
}

#[test]
fn test_public_endpoints_without_a_selling_grant() {
    run(Backend::Scripted, public_endpoints);
    run(Backend::Service, public_endpoints);
}

async fn publish_endpoint(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = crate::WalletScopes {
        request: true,
        ..Default::default()
    };
    let config = crate::WalletConfig {
        publishes_record: Some(true),
        ..Default::default()
    };
    let (_, wallet, _, _) = Box::pin(super::wallet::enrolled_wallet(
        world,
        root.path(),
        account,
        scopes,
        Some(config),
    ))
    .await?;
    let offer = endpoint(IDENTIFIER, "lnbc1public");
    assert_eq!(
        wallet
            .set_public_endpoint(offer.identifier.clone(), offer.payload.clone())
            .await?,
        PublicationState::Published
    );
    assert_eq!(wallet.own_public_endpoints().await?, [offer]);
    assert_eq!(
        wallet.remove_public_endpoint(IDENTIFIER.into()).await?,
        PublicationState::Published
    );
    assert!(wallet.own_public_endpoints().await?.is_empty());
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_public_endpoint_publishes_lists_and_removes() {
    run(Backend::Scripted, publish_endpoint);
    run(Backend::Service, publish_endpoint);
}

/// The cause and the event ID of each unacknowledged report of a record base left unread,
/// oldest first.
async fn base_unread_reports(
    wallet: &NativeWallet,
) -> Result<Vec<(RecordBaseCause, Option<Vec<u8>>)>, Box<dyn Error>> {
    Ok(wallet
        .unacknowledged_events()
        .await?
        .into_iter()
        .filter_map(|event| match event.data {
            WalletEventData::Account {
                event: AccountEvent::RecordBaseUnread { cause },
            } => Some((cause, event.id)),
            _ => None,
        })
        .collect())
}

/// Whether the wallet holds an unacknowledged report of a record base left unread.
async fn base_unread_told(wallet: &NativeWallet) -> Result<bool, Box<dyn Error>> {
    Ok(!base_unread_reports(wallet).await?.is_empty())
}

/// Going on from the record held is the user's choice over an entry at the Dispatch that
/// doesn't verify (Dispatch spec 4.2). With no base left unread the call changes nothing,
/// and after a restore it waits for the first read, which here takes the base. Bytes that
/// are not an event ID are refused before the wallet looks at anything.
async fn build_on_held_record(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let fresh = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = crate::WalletScopes {
        request: true,
        ..Default::default()
    };
    let config = crate::WalletConfig {
        publishes_record: Some(true),
        ..Default::default()
    };
    let (_, wallet, app_id, _) = Box::pin(super::wallet::enrolled_wallet(
        world,
        root.path(),
        account.clone(),
        scopes,
        Some(config.clone()),
    ))
    .await?;
    // No base is unread anywhere in this journey, so the client never looks at the event
    // ID it is given: any well-formed one will do.
    let told = || vec![0; EVENT_ID_LEN];
    invalid(wallet.build_on_held_record(vec![0; 3]).await, "event id");
    // No restore: no base is unread, and nothing changes.
    wallet.build_on_held_record(told()).await?;
    let offer = endpoint(IDENTIFIER, "lnbc1public");
    assert_eq!(
        wallet
            .set_public_endpoint(offer.identifier.clone(), offer.payload.clone())
            .await?,
        PublicationState::Published
    );
    read_through(&wallet).await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;

    let restored = configured_host(world, fresh.path(), account, Some(config))
        .restore(app_id, backup)
        .await?;
    // Before the restore's first read, that read comes first.
    refused(
        restored.build_on_held_record(told()).await,
        "needs_user",
        "record_report_outdated",
    )?;
    // The read takes the record the Dispatch holds as the base: none is left unread, the
    // call changes nothing, and the record changes as before.
    read_through(&restored).await?;
    assert!(!base_unread_told(&restored).await?);
    restored.build_on_held_record(told()).await?;
    assert_eq!(restored.own_public_endpoints().await?, [offer]);
    assert_eq!(
        restored.remove_public_endpoint(IDENTIFIER.into()).await?,
        PublicationState::Published
    );
    assert!(restored.own_public_endpoints().await?.is_empty());
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_build_on_held_record_waits_for_a_restore_first_read() {
    run(Backend::Scripted, build_on_held_record);
    run(Backend::Service, build_on_held_record);
}

/// A receive key record that doesn't verify: the entry it is shown in doesn't either
/// (Dispatch spec 8.1).
fn unverifiable_key_a() -> Value {
    json!({ "body": "e30", "sig": "AA" })
}

/// Another receive key record that doesn't verify, so the entry it is shown in is another
/// one than [`unverifiable_key_a`]'s.
fn unverifiable_key_b() -> Value {
    json!({ "body": "e30", "sig": "AQ" })
}

/// A transport that shows the wallet's entry in its own identity's directory with
/// `receive_key` in place of the receive key record the Dispatch holds, and signs that
/// answer again with the service key, as an authentic answer of the Dispatch would be
/// (Dispatch wire 7.4.10). The client reads every entry of its own app through that one
/// call, so this one change is what each read sees.
struct UnverifiableEntry {
    inner: Arc<dyn Transport>,
    service_secret: [u8; 32],
    origin: String,
    directory_path: String,
    app_id: String,
    receive_key: Mutex<Value>,
}

impl UnverifiableEntry {
    /// Show `receive_key` from the next read on.
    fn show(&self, receive_key: Value) {
        *self.receive_key.lock().unwrap() = receive_key;
    }

    /// Show the wallet's entry in `response` to `request` with the receive key record set,
    /// and sign the answer again.
    fn rewrite(&self, request: &Request, response: &mut Response) {
        let mut answer: Value = serde_json::from_slice(&response.body).unwrap();
        let entry = answer["apps"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["app_id"] == self.app_id.as_str())
            .unwrap();
        entry["receive_key"] = self.receive_key.lock().unwrap().clone();
        response.body = serde_json::to_vec(&answer).unwrap();
        let headers = ReceivedHeaders::of(
            request
                .headers
                .iter()
                .map(|h| (h.name.as_str(), h.value.as_bytes())),
        );
        let server_time = response.header(header::SERVER_TIME).unwrap().to_owned();
        let head = response.header(header::HEAD).map(str::to_owned);
        let sig = sign_response(
            &IdentityKey::from_secret(self.service_secret),
            &ResponseParts {
                status: response.status,
                request: ReceivedRequest {
                    method: &request.method,
                    path_and_query: &request.path_and_query,
                    body: BodyField::read(&request.body),
                    origin: &request.origin,
                    headers: &headers,
                },
                server_time: &server_time,
                head: head.as_deref(),
                body: &response.body,
            },
        );
        let signature = response
            .headers
            .iter_mut()
            .find(|h| h.name.eq_ignore_ascii_case(header::SERVICE_SIGNATURE))
            .unwrap();
        signature.value = b64(&sig);
    }
}

impl Transport for UnverifiableEntry {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        let own_directory = (request.method == "GET"
            && request.origin == self.origin
            && request.path_and_query == self.directory_path)
            .then(|| request.clone());
        Box::pin(async move {
            let mut response = self.inner.send(request).await?;
            if let Some(request) = own_directory {
                if response.status == 200 {
                    self.rewrite(&request, &mut response);
                }
            }
            Ok(response)
        })
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        self.inner.send_before(request, first)
    }
}

/// A publishing wallet with an endpoint published, backed up and shut down, then restored on
/// the device at `fresh` through a transport that shows its entry with
/// [`unverifiable_key_a`], and read until the restore's first read is done. Returns the
/// restored wallet, that transport, and the ID of the one event that reported the entry.
async fn restored_over_unverifiable_entry(
    world: &World,
    root: &Path,
    fresh: &Path,
) -> Result<(Arc<NativeWallet>, Arc<UnverifiableEntry>, Vec<u8>), Box<dyn Error>> {
    let account = Arc::new(Account::open(root, world.clock().clone()));
    let scopes = crate::WalletScopes {
        request: true,
        ..Default::default()
    };
    let config = crate::WalletConfig {
        publishes_record: Some(true),
        ..Default::default()
    };
    let (_, wallet, app_id, _) = Box::pin(super::wallet::enrolled_wallet(
        world,
        root,
        account.clone(),
        scopes,
        Some(config.clone()),
    ))
    .await?;
    assert_eq!(
        wallet
            .set_public_endpoint(IDENTIFIER.into(), "lnbc1public".into())
            .await?,
        PublicationState::Published
    );
    read_through(&wallet).await?;
    let identity = wallet.identity().await?;
    let inbox = wallet
        .lend(async |app| app.app().own_identity().inbox().clone())
        .await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;
    // Both backends sign every answer of a Dispatch with the key seeded from its origin.
    let service_secret = Seeds::default().seed(&format!("service/{}", inbox.url));
    assert_eq!(
        IdentityKey::from_secret(service_secret).public(),
        inbox.service_key
    );

    let mut host = Arc::into_inner(configured_host(world, fresh, account, Some(config)))
        .ok_or("unique host handle")?;
    let entry = Arc::new(UnverifiableEntry {
        inner: host.transport.clone(),
        service_secret,
        directory_path: format!("/v1/{}/directory", zbase32_encode(&identity)),
        origin: inbox.url,
        app_id: zbase32_encode(&app_id),
        receive_key: Mutex::new(unverifiable_key_a()),
    });
    host.transport = entry.clone();
    let restored = Arc::new(host).restore(app_id, backup).await?;
    read_restored(world, &restored).await?;
    let mut told = entry_unverified_told(&restored).await?;
    assert_eq!(told.len(), 1, "{told:?}");
    Ok((restored, entry, told.remove(0)))
}

/// Receive until the restore's first read is done: the restore reads the feed and the
/// listings over several receives before its held-cursor verdict, and changes of the record
/// wait for it (Dispatch spec 12.4). While the entry doesn't verify, each receive here
/// reports more to read, so [`read_through`] would not end.
async fn read_restored(world: &World, wallet: &NativeWallet) -> TestResult {
    for _ in 0..4 {
        Box::pin(wallet.receive()).await?;
        world.advance_ms(1_000);
        if wallet
            .lend(async |app| app.app().restore_held_cursor().is_some())
            .await?
        {
            return Ok(());
        }
    }
    Err("the restore's first read isn't done".into())
}

/// The IDs the wallet reported for `RecordBaseUnread` with `EntryUnverified` among its
/// unacknowledged events, oldest first. Like a host, the test handles an event without an
/// ID before it passes the bytes on.
async fn entry_unverified_told(wallet: &NativeWallet) -> Result<Vec<Vec<u8>>, Box<dyn Error>> {
    base_unread_reports(wallet)
        .await?
        .into_iter()
        .filter(|(cause, _)| matches!(cause, RecordBaseCause::EntryUnverified))
        .map(|(_, id)| id.ok_or_else(|| "a report without an event ID".into()))
        .collect()
}

/// Change the wallet's public endpoint: a change of its record.
async fn change_endpoint(wallet: &NativeWallet) -> Result<PublicationState, WalletError> {
    wallet
        .set_public_endpoint(IDENTIFIER.into(), "lnbc1changed".into())
        .await
}

/// The restore's read can't take the entry the Dispatch shows as the base: the event that
/// reports it is the one the user answers, and the ID the bindings reported for it is the
/// one they take back to let the next change replace the entry (Dispatch spec 4.2, 12.4).
async fn reported_event_id(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let fresh = tempfile::tempdir()?;
    let (restored, _entry, told) = Box::pin(restored_over_unverifiable_entry(
        world,
        root.path(),
        fresh.path(),
    ))
    .await?;
    refused(
        change_endpoint(&restored).await,
        "needs_user",
        "own_record_held",
    )?;

    restored.build_on_held_record(told).await?;
    assert_eq!(
        change_endpoint(&restored).await?,
        PublicationState::Published
    );
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_build_on_held_record_takes_the_reported_event_id() {
    run(Backend::Scripted, reported_event_id);
    run(Backend::Service, reported_event_id);
}

/// The go-ahead was for the first entry. A read then shows another entry that doesn't
/// verify: the go-ahead ends, a new event reports that entry, and only its ID opens the way
/// again. The first event's ID is refused (Dispatch spec 4.2, 12.4).
async fn another_event_id(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let fresh = tempfile::tempdir()?;
    let (restored, entry, first) = Box::pin(restored_over_unverifiable_entry(
        world,
        root.path(),
        fresh.path(),
    ))
    .await?;
    restored.build_on_held_record(first.clone()).await?;

    entry.show(unverifiable_key_b());
    // Each receive reads the own entry again while the base is unread: one reports the new entry.
    Box::pin(restored.receive()).await?;
    // The first event stays unacknowledged; the newest one reports the entry shown now.
    let told = entry_unverified_told(&restored).await?;
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[0], first);
    let second = told[1].clone();
    assert_ne!(second, first);
    refused(
        change_endpoint(&restored).await,
        "needs_user",
        "own_record_held",
    )?;
    refused(
        restored.build_on_held_record(first).await,
        "needs_user",
        "record_report_outdated",
    )?;
    refused(
        change_endpoint(&restored).await,
        "needs_user",
        "own_record_held",
    )?;

    restored.build_on_held_record(second).await?;
    assert_eq!(
        change_endpoint(&restored).await?,
        PublicationState::Published
    );
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_build_on_held_record_refuses_an_id_of_another_event() {
    run(Backend::Scripted, another_event_id);
    run(Backend::Service, another_event_id);
}

/// Whether `notice` tells of a change of public endpoints that wasn't published.
fn endpoint_change(notice: &crate::WalletNotice) -> bool {
    matches!(
        notice.kind,
        crate::WalletNoticeKind::PublicEndpointChangeNotPublished
    )
}

/// `wallet` reads its feed to the end.
async fn read_through(wallet: &NativeWallet) -> TestResult {
    for _ in 0..8 {
        if !Box::pin(wallet.receive()).await?.more {
            return Ok(());
        }
    }
    Err("wallet did not finish its pages".into())
}

async fn held_endpoint_change(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = crate::WalletScopes {
        request: true,
        ..Default::default()
    };
    let config = crate::WalletConfig {
        publishes_record: Some(true),
        ..Default::default()
    };
    let (host, wallet, app, _) = Box::pin(super::wallet::enrolled_wallet(
        world,
        root.path(),
        account,
        scopes,
        Some(config),
    ))
    .await?;
    let signed = vec![
        endpoint("dropped", "lnbc1dropped"),
        endpoint("kept", "lnbc1kept"),
        endpoint("moved", "lnbc1old"),
    ];
    assert_eq!(
        wallet.set_public_endpoints(signed.clone(), None).await?,
        PublicationState::Published
    );
    // A change that was signed is never told, across a restart.
    wallet.shutdown().await?;
    let wallet = host.load(app.clone()).await?;
    Box::pin(read_through(&wallet)).await?;
    assert!(!wallet.notices().await?.iter().any(endpoint_change));
    // The next change is saved while the service time can't be read, and isn't signed
    // (Paykit spec 4, "Changes saved and not yet signed").
    world.advance_ms(11 * 60 * 1000);
    world.unreachable("GET", "/feed");
    let asked = vec![
        endpoint("added", "lnbc1added"),
        endpoint("kept", "lnbc1kept"),
        endpoint("moved", "lnbc1new"),
    ];
    assert!(wallet.set_public_endpoints(asked, None).await.is_err());
    wallet.shutdown().await?;
    let wallet = host.load(app).await?;
    Box::pin(read_through(&wallet)).await?;
    // The host is told each endpoint by class, and the signed record stays as it was.
    let notices = wallet.notices().await?;
    let mut told = notices.iter().filter(|notice| endpoint_change(notice));
    let notice = told.next().ok_or("the held change was not told")?;
    assert!(told.next().is_none());
    assert_eq!(notice.endpoints_withdrawn, ["dropped"]);
    assert_eq!(notice.endpoints_offered, ["added"]);
    assert_eq!(notice.endpoints_changed, ["moved"]);
    assert!(notices
        .iter()
        .filter(|notice| !endpoint_change(notice))
        .all(|notice| notice.endpoints_withdrawn.is_empty()
            && notice.endpoints_offered.is_empty()
            && notice.endpoints_changed.is_empty()));
    assert_eq!(wallet.own_public_endpoints().await?, signed);
    wallet.acknowledge_notice(notice.id.clone()).await?;
    assert!(!wallet.notices().await?.iter().any(endpoint_change));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_public_endpoint_change_held_unsigned_is_told_by_class() {
    run(Backend::Scripted, held_endpoint_change);
    run(Backend::Service, held_endpoint_change);
}

async fn invalid_endpoints(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_, wallet, _, _) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    for (result, expected) in [
        (
            wallet
                .set_public_endpoint("bad/id".into(), "valid".into())
                .await,
            "identifier",
        ),
        (
            wallet.remove_public_endpoint("bad/id".into()).await,
            "identifier",
        ),
        (
            wallet
                .set_public_endpoint(IDENTIFIER.into(), String::new())
                .await,
            "payload",
        ),
        (
            wallet
                .set_public_endpoints(vec![endpoint("bad/id", "valid")], None)
                .await,
            "identifier",
        ),
        (
            wallet
                .set_public_endpoints(vec![endpoint(IDENTIFIER, "")], None)
                .await,
            "payload",
        ),
        (
            wallet
                .set_public_endpoints(
                    vec![
                        endpoint(IDENTIFIER, "first"),
                        endpoint(IDENTIFIER, "second"),
                    ],
                    None,
                )
                .await,
            "identifier",
        ),
    ] {
        assert!(matches!(result, Err(WalletError::InvalidInput { field }) if field == expected));
    }
    assert!(wallet.own_public_endpoints().await?.is_empty());
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_public_endpoint_invalid_input_names_only_the_field() {
    run(Backend::Scripted, invalid_endpoints);
    run(Backend::Service, invalid_endpoints);
}

async fn cancel_received_request(
    world: &World,
    payer: &NativeWallet,
) -> Result<String, Box<dyn Error>> {
    let shop = world.identity("shop")?;
    let mut issuer = Box::pin(signer::serving(world, "shop")).await?;
    let scopes = AppScopes::new().request().manage_contacts().build()?;
    let names: Vec<_> = scopes.scopes.iter().map(String::as_str).collect();
    let asking = Asking::for_scopes(world.app_keys(&shop, "wallet")?, &names)?;
    let review = issuer.review(asking.request.signed(), &asking.auth)?;
    let approval = Box::pin(issuer.approve(review)).await?;
    let mut seller = Box::pin(Paykit::join(
        world.app_env(Arc::new(MemoryStore::new())),
        Default::default(),
        asking.join_request(shop.public(), &approval)?,
        payer.rail(),
        Arc::new(RuntimeTimer),
    ))
    .await?;
    issuer.claim_delivered(&approval.request).await?;
    let buyer = world.identity("buyer")?.public();
    // The payer invites the shop, as a host does for a seller it chose (Dispatch spec 7).
    let invitation = payer
        .lend(async |app| -> Result<_, Box<dyn Error>> {
            while Box::pin(app.receive(None)).await?.report.more {}
            Ok(app
                .app_mut()
                .register_invite_code(world.now_ms() + 3_600_000, 1)
                .await?)
        })
        .await??;
    while Box::pin(seller.receive(None)).await?.report.more {}
    seller.app_mut().allow_connect(&buyer).await?;
    let draft = RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("7")?,
        },
        PaymentReference::new("checkout")?,
        RequestDestination::Endpoints(BTreeMap::from([(
            PaymentEndpointIdentifier::new(IDENTIFIER)?,
            PaymentEndpointPayload::new("lnbc1checkout")?,
        )])),
    )
    .with_invite_code(invitation.code);
    let sent = Box::pin(seller.send_request(buyer, draft)).await?;
    let request = sent.request.ok_or("missing signed request")?;
    while Box::pin(payer.receive()).await?.more {}
    seller.app_mut().remove_reply(&buyer).await?;
    let msg_id = payer.cancel_request(request.into(), None).await?;
    assert!(matches!(
        payer.message_delivery(msg_id.clone()).await?,
        Some(MessageDelivery::WaitingForAdmission { since_ms, tries })
            if since_ms == world.now_ms() && tries > 0
    ));
    Box::pin(seller.allow_connect(&buyer)).await?;
    Ok(msg_id)
}

async fn outbox(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_, payer, app_id, _) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    assert_eq!(payer.message_delivery(UNKNOWN_ID.into()).await?, None);
    let msg_id = Box::pin(cancel_received_request(world, &payer)).await?;
    payer.flush().await?;
    let delivery = payer.message_delivery(msg_id.clone()).await?;
    assert!(matches!(delivery, Some(MessageDelivery::Accepted { .. })));
    payer.shutdown().await?;
    assert!(matches!(payer.flush().await, Err(WalletError::Closed)));
    assert!(matches!(
        payer.message_delivery(msg_id.clone()).await,
        Err(WalletError::Closed)
    ));
    let reopened = host(world, root.path(), account).load(app_id).await?;
    assert_eq!(reopened.message_delivery(msg_id).await?, delivery);
    reopened.shutdown().await?;
    Ok(())
}

#[test]
fn test_outbox_retains_the_cancellation_delivery() {
    run(Backend::Scripted, outbox);
    run(Backend::Service, outbox);
}

#[test]
fn test_public_endpoint_debug_shows_only_payload_length() {
    let offer = endpoint(IDENTIFIER, "destin\u{e9}");
    assert_eq!(
        format!("{offer:?}"),
        r#"PublicEndpoint { identifier: "btc-lightning-bolt11", payload_bytes: 8 }"#
    );
}

#[test]
fn test_publication_state_preserves_the_result_without_transport_text() {
    use Publication as P;
    use PublicationState as S;
    for (publication, state) in [
        (P::NotPublishing, S::NotPublishing),
        (P::NothingAccepted, S::NothingAccepted),
        (P::Published, S::Published),
        (P::AwaitingRecord, S::AwaitingRecord),
        (P::Superseded, S::Superseded),
        (
            P::Owed {
                error: TransportError::Connect("private host".into()),
            },
            S::Owed {
                error: "connect".into(),
            },
        ),
        (
            P::Unchecked {
                error: TransportError::Timeout,
            },
            S::Unchecked {
                error: "timeout".into(),
            },
        ),
        (P::AwaitingRead, S::AwaitingRead),
    ] {
        assert_eq!(S::from(publication), state);
    }
}

#[test]
fn test_message_delivery_preserves_fields_without_failure_text() {
    use paykit_sdk::MessageDelivery as D;
    use MessageDelivery as M;
    for (delivery, expected) in [
        (
            D::Kept { batch_id: [4; 16] },
            M::Kept {
                batch_id: vec![4; 16],
            },
        ),
        (
            D::Queued {
                tries: 0,
                last_error: None,
            },
            M::Queued {
                tries: 0,
                last_error: None,
            },
        ),
        (
            D::Queued {
                tries: 2,
                last_error: Some("429 rate_limited: private details".into()),
            },
            M::Queued {
                tries: 2,
                last_error: Some("rate_limited".into()),
            },
        ),
        (
            D::Queued {
                tries: 3,
                last_error: Some("private details: 429 rate_limited".into()),
            },
            M::Queued {
                tries: 3,
                last_error: Some("unknown".into()),
            },
        ),
        (
            D::WaitingForAdmission {
                since_ms: 12,
                tries: 3,
            },
            M::WaitingForAdmission {
                since_ms: 12,
                tries: 3,
            },
        ),
        (
            D::CertificateNotCurrent {
                since_ms: 16,
                tries: 2,
            },
            M::CertificateNotCurrent {
                since_ms: 16,
                tries: 2,
            },
        ),
        (
            D::Accepted { accepted_at_ms: 17 },
            M::Accepted { accepted_at_ms: 17 },
        ),
        (
            D::Failed {
                reason: "403 permission_missing: private details".into(),
                failed_at_ms: 19,
            },
            M::Failed {
                reason: "permission_missing".into(),
                failed_at_ms: 19,
            },
        ),
        (
            D::Other(pubky_dispatch_client::app::Delivery::Accepted { accepted_at_ms: 20 }),
            M::Other,
        ),
    ] {
        assert_eq!(M::from(delivery), expected);
    }
}

#[test]
fn test_delivery_and_transport_codes_name_each_known_answer() {
    use paykit_sdk::MessageDelivery as D;
    // Each failure text the outbox keeps maps to a code; nothing of the text crosses.
    for (text, code) in [
        ("the batch carrying it was dropped", "batch_dropped"),
        ("not sealed", "not_sealed"),
        ("timed out", "timeout"),
        (
            "the batch carrying it was refused: 413 too_large: private details",
            "too_large",
        ),
        ("403 not_admitted", "not_admitted"),
        (
            "429 rate_limited: 404 not_found before the body was read (status 404)",
            "rate_limited",
        ),
        ("500 not_admitted", "unknown"),
        (
            "429 rate_limited before the body was read (status 429)",
            "rate_limited",
        ),
        (
            "413 too_large before the body was read (status 413)",
            "too_large",
        ),
        (
            "404 not_found before the body was read (status 404)",
            "not_found",
        ),
        // The two statuses disagree, or the name is bare: not the client's text.
        (
            "404 not_found before the body was read (status 503)",
            "unknown",
        ),
        ("not_found before the body was read (status 404)", "unknown"),
    ] {
        let delivery = MessageDelivery::from(D::Queued {
            tries: 1,
            last_error: Some(text.into()),
        });
        assert_eq!(
            delivery,
            MessageDelivery::Queued {
                tries: 1,
                last_error: Some(code.into()),
            },
            "{text}"
        );
    }
    // The texts the client writes from its own errors, as the outbox keeps them: a rewording
    // of one fails here rather than turning its code into `unknown`. The two sentences of a
    // dropped or refused kept batch are the client's own words, as above.
    use pubky_dispatch_client::error::ClientError;
    use pubky_dispatch_core::http::ErrorCode;
    let answer = |code: ErrorCode| ClientError::Dispatch {
        status: code.status(),
        code,
        message: "private details".into(),
        current: serde_json::Value::Null,
        known_version: None,
        retry_after: None,
    };
    let unread = |status, code| ClientError::BodyUnread {
        status,
        code,
        retry_after: None,
    };
    for (text, code) in [
        (TransportError::Timeout.to_string(), "timeout"),
        (answer(ErrorCode::NotAdmitted).to_string(), "not_admitted"),
        (answer(ErrorCode::RateLimited).to_string(), "rate_limited"),
        (
            unread(429, ErrorCode::RateLimited).to_string(),
            "rate_limited",
        ),
        (unread(413, ErrorCode::TooLarge).to_string(), "too_large"),
        (
            format!("the batch carrying it was refused: {}", ErrorCode::TooLarge),
            "too_large",
        ),
    ] {
        let delivery = MessageDelivery::from(D::Queued {
            tries: 1,
            last_error: Some(text.clone()),
        });
        assert_eq!(
            delivery,
            MessageDelivery::Queued {
                tries: 1,
                last_error: Some(code.into()),
            },
            "{text}"
        );
    }
    // Each transport failure of an owed publication is named by its kind alone.
    for (error, code) in [
        (
            TransportError::FirstSendUnavailable,
            "first_send_unavailable",
        ),
        (TransportError::FirstSendExpired, "first_send_expired"),
        (TransportError::Refused("private".into()), "refused"),
        (TransportError::Connect("private host".into()), "connect"),
        (TransportError::Timeout, "timeout"),
        (TransportError::TooLarge(9), "too_large"),
        (
            TransportError::InvalidRequest("private".into()),
            "invalid_request",
        ),
        (
            TransportError::UnreadableSignedHeader { status: 502 },
            "unreadable_signed_header",
        ),
        (TransportError::Other("private".into()), "other"),
    ] {
        assert_eq!(
            PublicationState::from(Publication::Owed { error }),
            PublicationState::Owed { error: code.into() }
        );
    }
}

/// The bindings offer a host no hold of one message. A binding that adds a hold or release of
/// one message must keep the rule in the host guide section "Messages held at restore"
/// (Paykit spec 7.2, 8.1). The calls they make are swap's own, on swap's messages only, and
/// offer the host nothing to call: a request is held except while a flush that wrote its
/// reply grant tries it, a commit is released with its grant already in its batch, and
/// `end_swap_reconciliation` decides what a restore held.
#[test]
fn test_bindings_expose_no_hold_of_one_message() {
    fn sources(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                // This test's own module names what it looks for.
                if !path.ends_with("tests") {
                    sources(&path, out);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                out.push((path.display().to_string(), text));
            }
        }
    }
    let mut files = Vec::new();
    sources(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(!files.is_empty());
    for (path, text) in files {
        for call in ["hold_message(", "release_message(", "release_restore_hold("] {
            let file = std::path::Path::new(&path).file_name().unwrap();
            let allowed = match (file.to_str().unwrap(), call) {
                ("swap.rs", "hold_message(" | "release_message(") => 1,
                ("swap_requests.rs", "hold_message(") => 3,
                ("swap_requests.rs", "release_message(") => 2,
                ("swap_requests.rs", "release_restore_hold(") => 1,
                _ => 0,
            };
            assert!(
                text.matches(call).count() <= allowed,
                "{path}: the bindings call `{call}`"
            );
        }
    }
}

/// A backup that doesn't read is refused as one, and one the installed wallet is ahead of as
/// that. The installed wallet finished a list recovery the backup doesn't know (Dispatch spec
/// 12.6): no wait makes that backup newer, so the user opens the installed wallet, or uses a
/// later backup.
async fn restore_from_a_refused_backup(world: &World) -> TestResult {
    use pubky_dispatch_client::store::client_namespace;
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (host, wallet, app_id, _) = Box::pin(super::wallet::enrolled_wallet(
        world,
        root.path(),
        account,
        crate::WalletScopes {
            request: true,
            ..Default::default()
        },
        None,
    ))
    .await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;
    // A backup whose Paykit layer doesn't read can't be used, and says so: no store failure.
    let mut unusable: serde_json::Value = serde_json::from_slice(&backup)?;
    unusable["layers"][0]["data"] = pubky_dispatch_core::enc::b64(b"no state").into();
    refused(
        host.restore(app_id.clone(), serde_json::to_vec(&unusable)?)
            .await,
        "needs_user",
        "backup_unusable",
    )?;
    let kept = host.load(app_id.clone()).await?;
    kept.shutdown().await?;
    // The generation of the list recovery finished last, as the client keeps it, in the form
    // of its other values: past every generation the backup names.
    let id = crate::fixed(app_id.clone(), "app_id")?;
    let session =
        crate::WalletStoreSession::open(host.store.clone(), client_namespace(&id)).await?;
    let meta = session.get(b"meta").await?.ok_or("no installed wallet")?;
    let mut value: serde_json::Value = serde_json::from_slice(&meta)?;
    value["d"] = 1_000_000.into();
    session
        .put(b"loss-lists-finished", serde_json::to_vec(&value)?)
        .await?;
    let owner = session.ownership.clone();
    drop(session);
    owner.finish().await?;

    refused(
        host.restore(app_id.clone(), backup).await,
        "needs_user",
        "backup_outdated",
    )?;
    // Nothing changed: the installed wallet opens as it was.
    host.load(app_id).await?.shutdown().await?;
    Ok(())
}

#[test]
fn test_restore_refuses_a_backup_unusable_or_older_than_the_installed_wallet() {
    run(Backend::Scripted, restore_from_a_refused_backup);
    run(Backend::Service, restore_from_a_refused_backup);
}
