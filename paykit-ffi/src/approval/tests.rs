use super::*;
use pubky_dispatch_client::testing::Seeds;
use pubky_dispatch_core::{
    keys::AppKeys,
    records::{app_record_path, AppRequest, AppRequestBody, AuthRequest},
};
use reqwest::Url;

const RELAY: &str = "https://relay.example/inbox";
const ORIGIN: &str = "https://dispatch.example";

fn request(relay: &str) -> (String, Vec<u8>) {
    let seeds = Seeds::default();
    let keys = AppKeys::from_secrets(seeds.seed("wallet/signing"), seeds.seed("wallet/bundle"));
    let auth = AuthRequest {
        client_id: "wallet.example".into(),
        client_key: keys.signing_public(),
        caps: format!("{}:rw", app_record_path(&keys.app_id_bytes())),
        secret: seeds.seed("wallet/sign-in"),
    };
    let request = AppRequestBody::new(&keys, vec!["paykit_contacts".into()], &auth);
    let signed = AppRequest::sign(&keys, request).unwrap();
    let mut url = Url::parse("pubkyauth://signin_grant").unwrap();
    url.query_pairs_mut()
        .append_pair("cid", &auth.client_id)
        .append_pair("cpk", &enc::pubky_id(&auth.client_key))
        .append_pair("caps", &auth.caps)
        .append_pair("secret", &enc::b64(&auth.secret))
        .append_pair("relay", relay)
        .append_pair("x-success", "wallet://ready");
    (url.into(), serde_json::to_vec(signed.signed()).unwrap())
}

#[test]
fn test_approval_keeps_the_original_request_and_callback() {
    let (grant, signed) = request(RELAY);
    let link = dispatch_auth_url(grant, signed.clone(), Some(ORIGIN.into())).unwrap();
    let parsed = open(&link).unwrap();
    assert_eq!(parsed.origin(), Some(ORIGIN));
    assert!(serde_json::to_vec(parsed.request().signed()).unwrap() == signed);
    assert!(Url::parse(&link)
        .unwrap()
        .query_pairs()
        .any(|(key, value)| key == "x-success" && value == "wallet://ready"));
    assert!(matches!(
        dispatch_auth_url(link, signed, None),
        Err(Failure::InvalidLink)
    ));
}

#[test]
fn test_approval_rejects_changed_or_ambiguous_sign_in() {
    let (grant, signed) = request(RELAY);
    let changed = grant.replace("wallet.example", "other.example");
    assert!(matches!(
        dispatch_auth_url(changed, signed.clone(), None),
        Err(Failure::InvalidRequest)
    ));
    assert!(matches!(
        dispatch_auth_url(format!("{grant}&c%69d=other"), signed.clone(), None),
        Err(Failure::InvalidLink)
    ));
    assert!(matches!(
        dispatch_auth_url(grant, signed, Some(format!("{ORIGIN}:8080"))),
        Err(Failure::InvalidOrigin)
    ));
}

#[test]
fn test_approval_rejects_unapproved_relay_destinations() {
    for relay in [
        "http://relay.example/inbox",
        "https://relay.example:8443/inbox",
        "https://192.168.1.2/inbox",
        "https://[fd00::1]/inbox",
        "https://relay.example/sync",
    ] {
        let (grant, signed) = request(relay);
        assert!(matches!(
            dispatch_auth_url(grant, signed, None),
            Err(Failure::InvalidInbox)
        ));
    }
}

#[tokio::test]
async fn test_approval_zero_wait_returns_pending_without_a_client() {
    let (grant, signed) = request(RELAY);
    let link = dispatch_auth_url(grant, signed, None).unwrap();
    assert!(read(&link, 0).await.unwrap().is_none());
    assert!(matches!(
        read("invalid", 0).await,
        Err(Failure::InvalidLink)
    ));
}

// Synthetic local storage only. Dispatch owns the receipt fields and checks
// the actual inbox and cursor before deletion (Dispatch wire 3.10.1).
fn progress(link: &str, next: usize) -> Progress {
    let receipt = serde_json::from_value(serde_json::json!({
        "channel": vec![3_u8; 32],
        "index": {"size": 16384, "digest": vec![4_u8; 32]},
        "next": next,
    }))
    .unwrap();
    Progress {
        link: enc::hash(link.as_bytes()),
        receipt,
    }
}

#[test]
fn test_approval_receipt_requires_the_exact_link() {
    let saved = progress("original", 0).save(None).unwrap();
    assert!(Progress::restore("original", &saved.progress).is_ok());
    for (link, bytes) in [
        ("different", saved.progress.as_slice()),
        ("original", b"{}".as_slice()),
        ("original", b"not a receipt".as_slice()),
    ] {
        assert!(matches!(
            Progress::restore(link, bytes),
            Err(Failure::InvalidReceipt)
        ));
    }
    assert!(matches!(
        progress("original", 0).finish(Err(Error::InvalidMessage), None),
        Err(Failure::InvalidReceipt)
    ));
}

fn busy(status: u16, retry_after: Option<Duration>) -> Error {
    Error::Server {
        status,
        retry_after,
    }
}

#[test]
fn test_approval_preserves_public_status_and_redacts_private_values() {
    for (status, delay, expected) in [
        (429, None, Some(1000)),
        (503, Some(Duration::from_millis(10)), Some(1000)),
        (503, Some(Duration::from_micros(1_000_001)), Some(1001)),
        (404, None, None),
        (413, None, None),
    ] {
        assert_eq!(
            Failure::from(busy(status, delay)),
            Failure::Server {
                status,
                retry_after_ms: expected,
            }
        );
    }
    assert_eq!(Failure::from(Error::InvalidClaim), Failure::InvalidMessage);
    assert_eq!(
        Failure::from(Error::Oversized { limit: 17 }),
        Failure::Oversized { limit: 17 }
    );
    let delivery = DispatchApproval {
        claim: Zeroizing::new(vec![91; 64]),
        receipt: progress("private", 0).save(None).unwrap(),
    };
    assert!(delivery.claim() == vec![91; 64]);
    assert!(Progress::restore("private", &delivery.receipt().progress).is_ok());
    assert_eq!(format!("{delivery:?}"), "DispatchApproval { .. }");
    assert_eq!(
        format!("{:?}", delivery.receipt),
        "DispatchApprovalReceipt { retry_at_ms: None, .. }"
    );
    let failure = dispatch_auth_url("private".into(), vec![], None).unwrap_err();
    assert_eq!(format!("{failure:?}"), "InvalidLink");
    assert_eq!(failure.to_string(), "invalid sign-in link");
}

#[test]
fn test_approval_keeps_progress_and_retries_only_after_the_deadline() {
    let updated = progress("same", 6);
    let result = updated
        .finish(
            Err(busy(503, Some(Duration::from_secs(3)))),
            Some(Duration::from_micros(10_000_001)),
        )
        .unwrap();
    let DispatchAcknowledgment::Incomplete { receipt, error } = result else {
        panic!("incomplete cleanup");
    };
    assert_eq!(
        error,
        Failure::Server {
            status: 503,
            retry_after_ms: Some(3000)
        }
    );
    assert_eq!(receipt.retry_at_ms, Some(13_001));
    assert!(waiting(receipt.retry_at_ms, Some(Duration::from_secs(13))));
    assert!(waiting(receipt.retry_at_ms, None));
    assert!(!waiting(
        receipt.retry_at_ms,
        Some(Duration::from_millis(13_001))
    ));
    let resumed = Progress::restore("same", &receipt.progress).unwrap();
    let DispatchAcknowledgment::Incomplete {
        receipt: again,
        error,
    } = resumed
        .finish(Err(Error::Timeout), Some(Duration::from_secs(14)))
        .unwrap()
    else {
        panic!("incomplete cleanup");
    };
    assert_eq!(error, Failure::Timeout);
    assert_eq!(again.retry_at_ms, None);
    assert!(again.progress == updated.save(None).unwrap().progress);
    assert!(again.progress != progress("same", 0).save(None).unwrap().progress);
    assert!(matches!(
        resumed.finish(Ok(()), None),
        Ok(DispatchAcknowledgment::Complete)
    ));
}

#[test]
fn test_approval_never_shortens_an_unrepresentable_delay() {
    let updated = progress("same", 6);
    for now in [None, Some(Duration::from_secs(1)), Some(Duration::ZERO)] {
        let result = updated
            .finish(Err(busy(429, Some(Duration::MAX))), now)
            .unwrap();
        let DispatchAcknowledgment::Incomplete { receipt, error } = result else {
            panic!("incomplete cleanup");
        };
        assert_eq!(
            error,
            Failure::Server {
                status: 429,
                retry_after_ms: Some(u64::MAX)
            }
        );
        assert_eq!(receipt.retry_at_ms, Some(u64::MAX));
        assert!(waiting(receipt.retry_at_ms, Some(Duration::MAX)));
        assert!(receipt.progress == updated.save(None).unwrap().progress);
    }
}
