//! Public Payment Endpoints (Paykit spec 4) and outbox delivery (Dispatch spec 11).

use super::{
    method::Account,
    payee::refused,
    refusal::categorized,
    signer,
    wallet::{configured_host, enrolled_payer, host, run},
    TestResult,
};
use crate::{
    AccountEvent, BackupDevice, MessageDelivery, NativeWallet, PublicEndpoint, PublicationState,
    RuntimeTimer, WalletError, WalletEventData,
};
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{AppScopes, Paykit, RequestDestination, RequestDraft};
use pubky_dispatch_client::{app::Publication, store::MemoryStore, transport::TransportError};
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use std::{collections::BTreeMap, error::Error, sync::Arc};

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

/// Whether the wallet holds an unacknowledged report of a record base left unread.
async fn base_unread_told(wallet: &NativeWallet) -> Result<bool, Box<dyn Error>> {
    Ok(wallet.unacknowledged_events().await?.iter().any(|event| {
        matches!(
            event.data,
            WalletEventData::Account {
                event: AccountEvent::RecordBaseUnread { .. }
            }
        )
    }))
}

/// Going on from the record held is the user's choice over an entry at the Dispatch that
/// doesn't verify (Dispatch spec 4.2). With no base left unread the call changes nothing,
/// and after a restore it waits for the first read, which here takes the base.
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
    // No restore: no base is unread, and nothing changes.
    wallet.build_on_held_record().await?;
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
        .restore(app_id, backup, BackupDevice::InPossession)
        .await?;
    // Before the restore's first read, that read comes first.
    refused(
        restored.build_on_held_record().await,
        "needs_user",
        "client_not_now",
    )?;
    // The read takes the record the Dispatch holds as the base: none is left unread, the
    // call changes nothing, and the record changes as before.
    read_through(&restored).await?;
    assert!(!base_unread_told(&restored).await?);
    restored.build_on_held_record().await?;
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

/// After a restore, Paykit decides the held messages of its own kinds that the restore itself
/// holds (Paykit spec 7.2; the host guide, "Messages held at restore"). A message the host held
/// with `hold_message` in the backup, or at a restore in place in the store it replaces, gets no
/// restore hold: Paykit skips it, and it stays queued under the host's hold. On a message held
/// both ways, such as one the host held after the restore, Paykit's release lifts only the
/// restore's hold, and its withdrawal ends the delivery and every hold with it. One exception:
/// in its first pass that decides held messages, Paykit withdraws a carried Private Payment
/// List whether the restore, the host or nothing holds it, unless the host's choice since the
/// restore made that exact issue the current one, and records the fresh withdrawal owed to its
/// recipient first. Outside a restore, Paykit can still give up one of its messages past its
/// 30 days whatever holds it (Paykit spec 8.1). The bindings offer a host no hold of one
/// message: a binding that adds a hold or release of one message must keep this rule.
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
            assert!(!text.contains(call), "{path}: the bindings call `{call}`");
        }
    }
}
