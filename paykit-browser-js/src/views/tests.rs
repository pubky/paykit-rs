//! The JSON of each shape. `tests/events.rs` has that of the events.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use paykit_lib::bodies::Conversion;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::records::SettlementMark;
use paykit_lib::Rate;
use paykit_sdk::rail::FakeRail;
use paykit_sdk::{
    Asset, AttemptId, Decimal, HeldMessages, KeptPeer, MessageDelivery, Notice, NoticeKind,
    PayOptions, Paykit, PaymentDoubt, PaymentEndpointPayload, PaymentReference, PeerAnswer,
    RateSource, ReceiveSummary, Refusal, RequestCount, RequestDestination, RequestDraft,
    SettlementSubject, StopSubject, KEPT_MESSAGE_MS,
};
use pubky_dispatch_client::app::{AppError, AppEvent, HeldCursor, RecordTarget};
use pubky_dispatch_client::client::answers::{AllowList, Flagged, InviteCodeStatus};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::testing::START_MS;
use pubky_dispatch_core::admission::{PeerEntry, ReplyGrant, ReplyOrigin};
use pubky_dispatch_core::ops::Position;
use pubky_dispatch_core::shared::ApplicationRef;
use serde_json::{json, Value};

use super::delivery::MessageDeliveryView;
use super::enrollment::{EnrollmentInfoView, EnrollmentRequestView};
use super::error::ErrorView;
use super::notice::NoticeView;
use super::peer::{kept_peer, pubky_ids, AllowListView, PeerAnswerView};
use super::receive::ReceiveReportView;
use super::refusal::RefusalView;
use super::*;
use crate::enrollment::{EnrollmentInfo, EnrollmentRequest};
use crate::error::{PaymentRefusal, SettlementWarningOutcome, StorageError, WalletError};
use crate::input::MAX_SAFE_INTEGER;
use crate::refusals::Refusals;
use crate::test_world::{send_request, World, BOLT11, PAYLOAD};
use crate::testing::NoWait;

/// A flag of a `T`, and the member that shows it.
type Flag<T> = (fn(&mut T) -> &mut bool, &'static str);

fn json_of(view: impl Serialize) -> Value {
    serde_json::to_value(view).unwrap()
}

/// The base64url of `N` times `byte`.
fn text<const N: usize>(byte: u8) -> String {
    bytes_text(&[byte; N])
}

fn amount(value: &str, asset: &str) -> PaymentAmount {
    PaymentAmount {
        value: Decimal::new(value).unwrap(),
        asset: Asset::new(asset).unwrap(),
    }
}

async fn world() -> (World, Paykit, Arc<FakeRail>) {
    let rail = Arc::new(FakeRail::new());
    let (world, wallet) = World::new(Arc::clone(&rail) as Arc<_>, Arc::new(NoWait)).await;
    (world, wallet, rail)
}

/// The refusal of a payment of `request`.
async fn pay_refused(wallet: &mut Paykit, request: RequestRef) -> Refusal {
    let paid = Box::pin(wallet.pay_request(&request, PayOptions::default())).await;
    paid.outcome.unwrap_err().refusal().unwrap().clone()
}

/// The view of `refusal`, which must be one a user may confirm, without its reference.
fn confirmable(refusal: &Refusal) -> Value {
    let mut refusals = Refusals::default();
    let view = RefusalView::new(&refusal.clone().into(), &mut refusals);
    let reference = view.reference.clone().unwrap();
    assert_eq!(refusals.get(&reference, "confirmed").unwrap(), refusal);
    let mut view = json_of(view);
    assert_eq!(view["ref"], reference);
    view.as_object_mut().unwrap().remove("ref");
    view
}

/// The view of a refusal with `code`, whose case means `meaning`, and with `evidence`.
fn with_evidence(code: &str, meaning: &str, evidence: Value) -> Value {
    json!({
        "code": code, "reason": format!("{code}: {meaning}"), "attemptFailed": false,
        "evidence": evidence,
    })
}

const NEEDS_USER: &str = "the user must see this and decide";

#[tokio::test]
async fn test_views_refusal_of_a_held_request_names_its_record() {
    let (world, mut wallet, _) = world().await;
    let now = world.clock().now_ms();
    world.own_dispatch().push_missed(1, now - 1_000, now);
    Box::pin(wallet.receive(None)).await.unwrap();
    let refusal = pay_refused(&mut wallet, world.request).await;
    let Refusal::HeldAfterRestore { held } = &refusal else {
        panic!("{refusal:?}");
    };
    let evidence = json!({"kind": "HeldAfterRestore", "record": bytes_text(&held.record())});
    let expected = with_evidence("held_after_restore", NEEDS_USER, evidence);
    assert_eq!(confirmable(&refusal), expected);
}

#[tokio::test]
async fn test_views_refusal_of_a_blocked_payee_shows_the_payment() {
    let (world, mut wallet, _) = world().await;
    let request = world.request;
    wallet.block(&request.payee).await.unwrap();
    let mut refusal = pay_refused(&mut wallet, request).await;
    let payee = pubky_id_text(&request.payee);
    let mut evidence = json!({
        "kind": "Blocked", "payee": payee,
        "request": {"payee": payee, "requestHash": bytes_text(&request.request_hash)},
        "period": null, "amount": {"asset": "btc", "value": "0.001"},
    });
    let expected = |evidence: &Value| with_evidence("blocked", NEEDS_USER, evidence.clone());
    assert_eq!(confirmable(&refusal), expected(&evidence));

    let Refusal::Blocked { payment } = &mut refusal else {
        panic!("{refusal:?}");
    };
    payment.request = None;
    payment.period = Some(PeriodRef {
        starts_at: 1,
        ends_at: 2,
    });
    evidence["request"] = Value::Null;
    evidence["period"] = json!({"startsAt": 1, "endsAt": 2});
    assert_eq!(confirmable(&refusal), expected(&evidence));
}

#[tokio::test]
async fn test_views_refusal_of_a_transfer_shows_both_amounts() {
    for (would_transfer, shown) in [
        (
            Some(amount("0.002", "btc")),
            json!({"asset": "btc", "value": "0.002"}),
        ),
        (None, Value::Null),
    ] {
        let (world, mut wallet, rail) = world().await;
        rail.set_transfer_amount(would_transfer);
        let refusal = pay_refused(&mut wallet, world.request).await;
        let evidence = json!({
            "kind": "Transfer", "payee": pubky_id_text(&world.request.payee),
            "appId": bytes_text(&world.shop.app_id()), "endpoint": BOLT11,
            "payloadHash": payload_hash(&refusal),
            "requested": {"asset": "btc", "value": "0.001"}, "amount": shown,
        });
        let expected = with_evidence("transfer", NEEDS_USER, evidence);
        assert_eq!(confirmable(&refusal), expected);
    }
}

/// The hash of the payload `refusal` would pay to, which isn't the payload.
fn payload_hash(refusal: &Refusal) -> String {
    let hash = match refusal {
        Refusal::Transfer { quote, .. } => quote.payload_hash,
        Refusal::PricedByRate { payment } => payment.payload_hash,
        other => panic!("{other:?}"),
    };
    assert_ne!(hash, [0; 32]);
    bytes_text(&hash)
}

#[tokio::test]
async fn test_views_refusal_of_a_priced_payment_shows_the_rate_and_its_source() {
    let (mut world, mut wallet, _) = world().await;
    let endpoint = (
        PaymentEndpointIdentifier::new(BOLT11).unwrap(),
        PaymentEndpointPayload::new(PAYLOAD).unwrap(),
    );
    let rate = Rate::new(
        Asset::new("btc").unwrap(),
        Decimal::new("0.0000123456").unwrap(),
    );
    let draft = RequestDraft::new(
        amount("10", "usd"),
        PaymentReference::new("order-usd").unwrap(),
        RequestDestination::Endpoints(BTreeMap::from([endpoint])),
    )
    .with_proposal_expires_at_ms(START_MS + 86_400_000)
    .with_conversion(Conversion::Fixed(vec![rate.unwrap()]));
    let sent = Box::pin(world.shop.send_request(wallet.identity(), draft)).await;
    let request = sent.unwrap().request.unwrap();
    Box::pin(wallet.receive(None)).await.unwrap();

    let mut refusal = pay_refused(&mut wallet, request).await;
    let hash = payload_hash(&refusal);
    let Refusal::PricedByRate { payment } = &mut refusal else {
        panic!("{refusal:?}");
    };
    payment.rate_source_hash = [4; 32];
    let mut evidence = json!({
        "kind": "PricedByRate",
        "request": {
            "payee": pubky_id_text(&request.payee),
            "requestHash": bytes_text(&request.request_hash),
        },
        "period": null, "sourceHash": text::<32>(4), "appId": bytes_text(&world.shop.app_id()),
        "endpoint": BOLT11, "payloadHash": hash,
        "requested": {"asset": "usd", "value": "10"}, "detailMessageId": null,
        "rate": {"asset": "btc", "value": "0.0000123456"},
        "amount": {"asset": "btc", "value": "0.00012346"},
    });
    let expected = |evidence: &Value| with_evidence("priced_by_rate", NEEDS_USER, evidence.clone());
    assert_eq!(confirmable(&refusal), expected(&evidence));

    let Refusal::PricedByRate { payment } = &mut refusal else {
        panic!("{refusal:?}");
    };
    payment.billing_period = Some(PeriodRef {
        starts_at: 1,
        ends_at: 2,
    });
    payment.source = RateSource::PeriodDetails {
        msg_id: "details-1".into(),
    };
    evidence["period"] = json!({"startsAt": 1, "endsAt": 2});
    evidence["detailMessageId"] = json!("details-1");
    assert_eq!(confirmable(&refusal), expected(&evidence));
}

fn may_be_paid(doubt: PaymentDoubt) -> Refusal {
    Refusal::MayBePaid {
        reason: "outside text".into(),
        doubt: Some(Box::new(doubt)),
    }
}

#[test]
fn test_views_refusal_of_a_payment_in_doubt_shows_the_whole_doubt() {
    let attempts = |n: u8| (vec![AttemptId::from_bytes([n; 16])], attempt(n));
    let mut doubt = PaymentDoubt::default();
    let mut shown = json!({
        "obligation": text::<32>(0), "step": null, "restored": [], "unknown": [],
        "orphaned": [], "nextPossiblyDuplicate": false, "pendingAtMethod": [],
        "otherAppFailed": [], "divergent": false, "afterDistrust": false, "earlyPin": false,
        "beforeLoss": null, "unverifiedHistory": false, "mayBeMoved": false,
        "claimDeletedByAge": false,
    });
    let check = |doubt: &PaymentDoubt, shown: &Value| {
        let evidence = json!({"kind": "MayBePaid", "doubt": shown});
        let expected = with_evidence("may_be_paid", NEEDS_USER, evidence);
        assert_eq!(confirmable(&may_be_paid(doubt.clone())), expected);
    };
    check(&doubt, &shown);

    doubt.obligation = [1; 32];
    doubt.step = Some(2);
    shown["obligation"] = json!(text::<32>(1));
    shown["step"] = json!(2);
    for (n, field, member) in [
        (3, &mut doubt.restored, "restored"),
        (4, &mut doubt.unknown, "unknown"),
        (5, &mut doubt.orphaned, "orphaned"),
        (6, &mut doubt.pending_at_method, "pendingAtMethod"),
        (7, &mut doubt.other_app_failed, "otherAppFailed"),
    ] {
        let (ids, text) = attempts(n);
        *field = ids;
        shown[member] = json!([text]);
    }
    let loss = json!({"generation": 8, "declared_at_ms": 9, "uncertain_until_ms": 10});
    doubt.before_loss = Some(serde_json::from_value(loss).unwrap());
    shown["beforeLoss"] = json!({"generation": 8, "declaredAtMs": 9, "uncertainUntilMs": 10});
    check(&doubt, &shown);

    let flags: [Flag<PaymentDoubt>; 7] = [
        (|d| &mut d.next_possibly_duplicate, "nextPossiblyDuplicate"),
        (|d| &mut d.divergent, "divergent"),
        (|d| &mut d.after_distrust, "afterDistrust"),
        (|d| &mut d.early_pin, "earlyPin"),
        (|d| &mut d.unverified_history, "unverifiedHistory"),
        (|d| &mut d.may_be_moved, "mayBeMoved"),
        (|d| &mut d.claim_deleted_by_age, "claimDeletedByAge"),
    ];
    for (flag, member) in flags {
        *flag(&mut doubt) = true;
        shown[member] = json!(true);
        check(&doubt, &shown);
        *flag(&mut doubt) = false;
        shown[member] = json!(false);
    }
}

fn attempt(n: u8) -> String {
    AttemptId::from_bytes([n; 16]).to_text()
}

#[test]
fn test_views_refusal_of_a_failed_attempt_is_confirmed_by_its_cause() {
    let failed = |cause: Refusal| PaymentRefusal::from(Refusal::AttemptFailed(Box::new(cause)));
    let cause = may_be_paid(PaymentDoubt::default());
    let mut refusals = Refusals::default();
    let view = json_of(RefusalView::new(&failed(cause.clone()), &mut refusals));
    assert_eq!(view["code"], "may_be_paid");
    assert_eq!(view["reason"], PaymentRefusal::from(cause.clone()).reason());
    assert_eq!(view["attemptFailed"], true);
    assert_eq!(view["evidence"]["kind"], "MayBePaid");
    let reference = view["ref"].as_str().unwrap();
    assert_eq!(refusals.get(reference, "confirmed").unwrap(), &cause);

    let view = json_of(RefusalView::new(
        &failed(Refusal::AlreadyPaid),
        &mut refusals,
    ));
    assert_eq!(
        (&view["code"], &view["attemptFailed"]),
        (&json!("already_paid"), &json!(true))
    );
    assert_eq!(
        (&view["ref"], &view["evidence"]),
        (&Value::Null, &Value::Null)
    );
}

#[test]
fn test_views_refusal_that_cannot_be_confirmed_has_no_reference() {
    let in_doubt = Refusal::MayBePaid {
        reason: "outside text".into(),
        doubt: None,
    };
    for refusal in [
        in_doubt,
        Refusal::AlreadyPaid,
        Refusal::PeriodNotStarted,
        Refusal::Divergent { records: vec![] },
        Refusal::Usage("outside text".into()),
        Refusal::DispatchUnavailable("outside text".into()),
    ] {
        let refusal = PaymentRefusal::from(refusal);
        let view = json_of(RefusalView::new(&refusal, &mut Refusals::default()));
        let expected = json!({
            "ref": null, "code": refusal.code(), "reason": refusal.reason(),
            "attemptFailed": false, "evidence": null,
        });
        assert_eq!(view, expected);
        assert!(!view.to_string().contains("outside text"), "{view}");
    }
}

fn error_json(error: impl Into<WalletError>) -> Value {
    json_of(ErrorView::new(&error.into(), &mut Refusals::default()))
}

/// The view of an error that has only its case and its fixed words, but for the members of
/// `also`.
fn error_with(kind: &str, context: &str, also: Value) -> Value {
    let mut view = json!({
        "kind": kind, "code": null, "context": context, "field": null, "serviceCode": null,
        "retryAfterMs": null, "quotaLimit": null, "settlementBucket": null,
        "settlementWarning": null, "keptBatch": null, "refusal": null,
    });
    for (member, value) in also.as_object().unwrap() {
        view[member] = value.clone();
    }
    view
}

#[test]
fn test_views_error_without_a_failure_has_its_case_and_fixed_words() {
    let field = WalletError::InvalidInput { field: "payee" };
    let expected = error_with("InvalidInput", "invalid payee", json!({"field": "payee"}));
    assert_eq!(error_json(field), expected);
    let closed = error_with("Closed", "the wallet is closed", json!({}));
    assert_eq!(error_json(WalletError::Closed), closed);
    let mut codes = BTreeSet::new();
    for (failure, code) in [
        (StorageError::InUse, "in_use"),
        (StorageError::NotOwner, "not_owner"),
        (StorageError::Unavailable, "unavailable"),
        (StorageError::Unknown, "unknown"),
        (StorageError::Full, "full"),
        (StorageError::Corrupt, "corrupt"),
        (StorageError::TooLarge { size: 2, cap: 1 }, "too_large"),
        (StorageError::Other, "other"),
    ] {
        let context = format!("storage: {failure}");
        let expected = error_with("Storage", &context, json!({"code": code}));
        assert_eq!(error_json(WalletError::Storage { failure }), expected);
        assert!(codes.insert(code));
    }
}

#[test]
fn test_views_error_has_every_detail_of_its_failure() {
    let transport = AppError::Transport(TransportError::Connect("outside text".into()));
    let mut error = WalletError::from(transport);
    let context = "transport: a later call can succeed";
    let expected = error_with("RetryLater", context, json!({"code": "transport"}));
    assert_eq!(error_json(error.clone()), expected);

    let WalletError::RetryLater { failure } = &mut error else {
        panic!("{error:?}");
    };
    failure.service_code = Some("a_later_code".into());
    failure.retry_after_ms = Some(3_000);
    failure.quota_limit = Some("storage");
    failure.settlement_bucket = Some(23);
    failure.settlement_warning = Some(SettlementWarningOutcome::Failed);
    failure.kept_batch = Some([9; 16]);
    failure.refusal = Some(Refusal::AlreadyPaid.into());
    let refusal = RefusalView::new(&Refusal::AlreadyPaid.into(), &mut Refusals::default());
    let mut details = json!({
        "code": "transport", "serviceCode": "a_later_code", "retryAfterMs": 3_000,
        "quotaLimit": "storage", "settlementBucket": 23, "settlementWarning": "Failed",
        "keptBatch": text::<16>(9), "refusal": json_of(refusal),
    });
    let expected = error_with("RetryLater", context, details.clone());
    assert_eq!(error_json(error.clone()), expected);

    let WalletError::RetryLater { failure } = &mut error else {
        panic!("{error:?}");
    };
    failure.settlement_warning = Some(SettlementWarningOutcome::OutcomeUnknown);
    details["settlementWarning"] = json!("OutcomeUnknown");
    assert_eq!(
        error_json(error),
        error_with("RetryLater", context, details)
    );
}

#[test]
fn test_views_error_keeps_the_refusal_a_user_may_confirm() {
    let refusal = may_be_paid(PaymentDoubt::default());
    let error = WalletError::from(paykit_sdk::PaykitError::from(refusal.clone()));
    let mut refusals = Refusals::default();
    let view = ErrorView::new(&error, &mut refusals);
    let reference = view.refusal.unwrap().reference.unwrap();
    assert_eq!(refusals.get(&reference, "confirmed").unwrap(), &refusal);
}

#[test]
fn test_views_enrollment_is_written_as_text() {
    let info = EnrollmentInfo {
        app_id: [1; 16],
        capabilities: "/pub/a:rw,/pub/b:rw".into(),
    };
    assert_eq!(
        json_of(EnrollmentInfoView::from(info)),
        json!({"appId": text::<16>(1), "capabilities": "/pub/a:rw,/pub/b:rw"})
    );
    let request = EnrollmentRequest {
        app_id: [1; 16],
        request_hash: [2; 32],
        signed_request: b"{}".to_vec(),
    };
    assert_eq!(
        json_of(EnrollmentRequestView::from(request)),
        json!({"appId": text::<16>(1), "requestHash": text::<32>(2), "signedRequest": "e30"})
    );
}

#[test]
fn test_views_peers_have_a_name_for_each_state_and_an_answer_each() {
    for (kept, name) in [
        (KeptPeer::Kept, "Kept"),
        (KeptPeer::Blocked, "Blocked"),
        (KeptPeer::NotKept, "NotKept"),
        (KeptPeer::Unknown, "Unknown"),
    ] {
        assert_eq!(kept_peer(kept), name);
    }
    let ids = [[2; 32], [1; 32]];
    assert_eq!(pubky_ids(&ids), ids.map(|id| pubky_id_text(&id)));

    let peer = [1; 32];
    let timeout = || AppError::Transport(TransportError::Timeout);
    let kept = AppError::Kept {
        batch_id: [9; 16],
        error: Box::new(timeout()),
    };
    for (answer, kind) in [
        (Ok(()), None),
        // Nothing was written for a contact whose request wasn't kept.
        (Err(timeout().into()), Some("NotSent")),
        (Err(kept.into()), Some("OutcomeUnknown")),
    ] {
        let answer = PeerAnswer { peer, answer };
        let view = json_of(PeerAnswerView::new(answer, &mut Refusals::default()));
        assert_eq!(view["peer"], pubky_id_text(&peer));
        assert_eq!(view["error"].get("kind").and_then(Value::as_str), kind);
    }
}

#[test]
fn test_views_allow_list_has_every_entry() {
    let granted = |origin, last_used| PeerEntry {
        pubky: [1; 32],
        kept: false,
        reply: Some(ReplyGrant {
            origin,
            at: 5,
            last_used,
        }),
    };
    let list = AllowList {
        peers: vec![
            granted(ReplyOrigin::App([2; 16]), Some(6)),
            granted(ReplyOrigin::Invite([3; 32]), None),
            PeerEntry {
                pubky: [1; 32],
                kept: true,
                reply: None,
            },
        ],
        deny: vec![[4; 32]],
        flagged: vec![Flagged {
            pubky: [5; 32],
            hits: 7,
        }],
        invite_codes: vec![InviteCodeStatus {
            code_hash: [6; 32],
            expires_at: 8,
            max_uses: 9,
            uses: 1,
            written_by: [7; 16],
        }],
    };
    let peer = pubky_id_text(&[1; 32]);
    let expected = json!({
        "peers": [
            {"pubky": peer, "kept": false, "reply": {
                "origin": {"kind": "App", "appId": text::<16>(2)}, "atMs": 5, "lastUsedMs": 6,
            }},
            {"pubky": peer, "kept": false, "reply": {
                "origin": {"kind": "Invite", "codeHash": text::<32>(3)}, "atMs": 5,
                "lastUsedMs": null,
            }},
            {"pubky": peer, "kept": true, "reply": null},
        ],
        "deny": [pubky_id_text(&[4; 32])],
        "flagged": [{"pubky": pubky_id_text(&[5; 32]), "hits": 7}],
        "inviteCodes": [{
            "codeHash": text::<32>(6), "expiresAtMs": 8, "maxUses": 9, "uses": 1,
            "writtenBy": text::<16>(7),
        }],
    });
    assert_eq!(json_of(AllowListView::from(list)), expected);
}

#[test]
fn test_views_delivery_has_its_state_and_times() {
    for (delivery, expected) in [
        (
            MessageDelivery::Kept { batch_id: [1; 16] },
            json!({"kind": "Kept", "batchId": text::<16>(1)}),
        ),
        (
            MessageDelivery::Queued {
                tries: 2,
                last_error: Some("timed out".into()),
            },
            json!({"kind": "Queued", "tries": 2, "lastError": "timeout"}),
        ),
        (
            MessageDelivery::Queued {
                tries: 0,
                last_error: None,
            },
            json!({"kind": "Queued", "tries": 0, "lastError": null}),
        ),
        (
            MessageDelivery::WaitingForAdmission {
                since_ms: 3,
                tries: 4,
            },
            json!({"kind": "WaitingForAdmission", "sinceMs": 3, "tries": 4}),
        ),
        (
            MessageDelivery::CertificateNotCurrent {
                since_ms: 3,
                tries: 4,
            },
            json!({"kind": "CertificateNotCurrent", "sinceMs": 3, "tries": 4}),
        ),
        (
            MessageDelivery::Accepted { accepted_at_ms: 5 },
            json!({"kind": "Accepted", "acceptedAtMs": 5}),
        ),
        (
            MessageDelivery::Failed {
                reason: "not sealed".into(),
                failed_at_ms: 6,
            },
            json!({"kind": "Failed", "reason": "not_sealed", "failedAtMs": 6}),
        ),
    ] {
        assert_eq!(json_of(MessageDeliveryView::from(delivery)), expected);
    }
}

#[test]
fn test_views_delivery_failure_is_a_code_as_in_the_other_bindings() {
    const KNOWN: [(&str, &str); 9] = [
        ("the batch carrying it was dropped", "batch_dropped"),
        ("not sealed", "not_sealed"),
        ("timed out", "timeout"),
        ("429 rate_limited: outside text", "rate_limited"),
        ("rate_limited", "rate_limited"),
        ("rate_limited: outside text", "rate_limited"),
        (
            "the batch carrying it was refused: 429 rate_limited: outside text",
            "rate_limited",
        ),
        (
            "the batch carrying it was refused: rate_limited",
            "rate_limited",
        ),
        (
            "429 rate_limited before the body was read (status 429): outside text",
            "rate_limited",
        ),
    ];
    const UNKNOWN: [&str; 11] = [
        "",
        "outside text",
        "outside: rate_limited",
        "500 rate_limited",
        "x rate_limited",
        "429 a_later_code: outside text",
        "429 rate_limited outside text",
        "500 rate_limited before the body was read (status 429)",
        "429 rate_limited before the body was read (status 500)",
        "500 rate_limited before the body was read (status 500)",
        "rate_limited before the body was read (status 429)",
    ];
    for (text, code) in KNOWN
        .into_iter()
        .chain(UNKNOWN.map(|text| (text, "unknown")))
    {
        let queued = || MessageDelivery::Queued {
            tries: 1,
            last_error: Some(text.into()),
        };
        let view = json_of(MessageDeliveryView::from(queued()));
        assert_eq!(view["lastError"], code, "{text}");
        let other = paykit::MessageDelivery::from(queued());
        let expected = paykit::MessageDelivery::Queued {
            tries: 1,
            last_error: Some(code.into()),
        };
        assert_eq!(other, expected, "{text}");
    }
}

/// A report with a value in every member but `divergent`, and its JSON.
fn full_summary() -> (ReceiveSummary, Value) {
    let mut summary = ReceiveSummary::default();
    summary.report.cursor = Position {
        generation: 2,
        seq: 3,
    };
    summary.report.stopped = true;
    summary.report.held_cursor = Some(HeldCursor::Ahead {
        held: 9,
        position: 8,
    });
    summary.report.senders_awaited = 4;
    summary.report.events = vec![AppEvent::ListingWaitsForKey, AppEvent::Held { seq: 1 }];
    summary.applied = vec!["msg-1".into()];
    summary.held_messages = HeldMessages {
        released: 1,
        withdrawn: 2,
        still_held: Some(3),
    };
    summary.resends = 5;
    summary.resend_refused = Some(Refusal::AppRemoved);
    summary.key_epochs_awaited = vec![6, 7];
    summary.app_record_owed = Some("fixed words".into());
    let refusal = RefusalView::new(&Refusal::AppRemoved.into(), &mut Refusals::default());
    let expected = json!({
        "generation": 2, "sequence": 3, "stopped": true, "more": false,
        "heldCursor": {"kind": "Ahead", "held": 9, "position": 8}, "sendersAwaited": 4,
        "events": [
            {"id": null, "family": "Key", "kind": "ListingWaitsForKey"},
            {"id": null, "family": "Inbox", "kind": "Other", "name": "Held"},
        ],
        "applied": ["msg-1"],
        "heldMessages": {"released": 1, "withdrawn": 2, "stillHeld": 3}, "resends": 5,
        "resendRefused": json_of(refusal), "recordsUnlisted": false,
        "scopeKeysAwaited": false, "keyEpochsAwaited": [6, 7], "accountGone": false,
        "divergent": [], "appRecordOwed": "fixed words",
    });
    (summary, expected)
}

fn report(summary: ReceiveSummary) -> Value {
    json_of(ReceiveReportView::new(summary, &mut Refusals::default()))
}

#[test]
fn test_views_receive_report_has_every_member() {
    let (summary, expected) = full_summary();
    assert_eq!(report(summary), expected);
    let empty = json!({
        "generation": 0, "sequence": 0, "stopped": false, "more": false, "heldCursor": null,
        "sendersAwaited": 0, "events": [], "applied": [],
        "heldMessages": {"released": 0, "withdrawn": 0, "stillHeld": null}, "resends": 0,
        "resendRefused": null, "recordsUnlisted": false, "scopeKeysAwaited": false,
        "keyEpochsAwaited": [], "accountGone": false, "divergent": [], "appRecordOwed": null,
    });
    let mut plain = ReceiveSummary::default();
    plain.report.cursor = Position {
        generation: 0,
        seq: 0,
    };
    assert_eq!(report(plain), empty);

    let flags: [Flag<ReceiveSummary>; 4] = [
        (|s| &mut s.report.stopped, "stopped"),
        (|s| &mut s.report.more, "more"),
        (|s| &mut s.scope_keys_awaited, "scopeKeysAwaited"),
        (|s| &mut s.account_gone, "accountGone"),
    ];
    for (flag, member) in flags {
        let (mut summary, mut expected) = full_summary();
        let value = flag(&mut summary);
        *value = !*value;
        expected[member] = json!(*value);
        assert_eq!(report(summary), expected);
    }
    for (cursor, kind) in [
        (HeldCursor::Clean, "Clean"),
        (HeldCursor::Unknown, "Unknown"),
    ] {
        let (mut summary, _) = full_summary();
        summary.report.held_cursor = Some(cursor);
        assert_eq!(report(summary)["heldCursor"], json!({"kind": kind}));
    }
}

#[test]
fn test_views_receive_report_quotes_no_server() {
    let (mut summary, mut expected) = full_summary();
    summary.records_unlisted = Some("outside text".into());
    expected["recordsUnlisted"] = json!(true);
    assert_eq!(report(summary), expected);
}

#[test]
fn test_views_receive_report_keeps_the_refusal_a_user_may_confirm() {
    let refusal = may_be_paid(PaymentDoubt::default());
    let (mut summary, _) = full_summary();
    summary.resend_refused = Some(refusal.clone());
    let mut refusals = Refusals::default();
    let view = ReceiveReportView::new(summary, &mut refusals);
    let reference = view.resend_refused.unwrap().reference.unwrap();
    assert_eq!(refusals.get(&reference, "confirmed").unwrap(), &refusal);
}

#[tokio::test]
async fn test_views_receive_report_shows_a_divergent_record() {
    let (world, mut wallet, _) = world().await;
    let request = world.request;
    wallet.reject_request(&request, None).await.unwrap();
    let collection = Collection::PayerActivity;
    let target = RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(collection.name(), collection.policy(None)),
        &natural_key::request_record(&request.payee, &request.request_hash),
    );
    let key = wallet.app().record_key(&target).unwrap();
    let dispatch = world.own_dispatch();
    dispatch.make_divergent([0x5a; 16], key, [1; 32]).unwrap();
    let mut summary = Box::pin(wallet.receive(None)).await.unwrap();
    assert_eq!(summary.divergent.len(), 1);
    let version = summary.divergent[0].version.unwrap();
    let mut shown = json!({
        "record": bytes_text(&key), "collection": collection.name(), "paused": true,
        "divergent": true,
        "version": {"generation": version.generation, "version": version.version},
        "mayHoldCredit": false, "writesWaiting": false,
    });
    assert_eq!(report(summary.clone())["divergent"], json!([shown]));

    let record = &mut summary.divergent[0];
    (record.paused, record.divergent) = (false, false);
    (record.may_hold_credit, record.writes_waiting) = (true, true);
    record.version = None;
    for (member, value) in [("paused", false), ("divergent", false)] {
        shown[member] = json!(value);
    }
    for member in ["mayHoldCredit", "writesWaiting"] {
        shown[member] = json!(true);
    }
    shown["version"] = Value::Null;
    assert_eq!(report(summary)["divergent"], json!([shown]));
}

/// A notice of the wallet: a request of a payee it blocks can no longer come back.
async fn notice() -> Notice {
    let (mut world, mut wallet, _) = world().await;
    let payer = wallet.identity();
    send_request(&mut world.shop, payer).await;
    let payee = world.request.payee;
    wallet.app_mut().deny(&payee).await.unwrap();
    Box::pin(wallet.receive(None)).await.unwrap();
    world.clock().advance_ms(2 * KEPT_MESSAGE_MS);
    Box::pin(wallet.receive(None)).await.unwrap();
    let notice = wallet.notices().await.unwrap().remove(0);
    assert_eq!(notice.kind, NoticeKind::BlockedMessagesLost);
    notice
}

#[tokio::test]
async fn test_views_notice_has_every_member() {
    let mut notice = notice().await;
    notice.id = "notice-1".into();
    notice.kind = NoticeKind::MessageGivenUp;
    notice.attempt_id = None;
    notice.msg_id = None;
    notice.counterparty = None;
    notice.request_hash = None;
    notice.message_hash = None;
    notice.raised_at_ms = 0;
    (notice.lost_from_ms, notice.lost_until_ms) = (None, None);
    let mut expected = json!({
        "id": "notice-1", "kind": "MessageGivenUp", "settlement": null, "attemptId": null,
        "messageId": null, "counterparty": null, "settlementMarks": [], "requestHash": null,
        "messageHash": null, "raisedAtMs": 0, "lostFromMs": null, "lostUntilMs": null,
        "endpointsWithdrawn": [], "endpointsOffered": [], "endpointsChanged": [], "stop": null,
        "requestCount": null, "mostCounted": [],
    });
    assert_eq!(json_of(NoticeView::from(notice.clone())), expected);

    let endpoint = |id| vec![PaymentEndpointIdentifier::parse(id).unwrap()];
    notice.settlement = Some(SettlementSubject::Bucket(23));
    notice.attempt_id = Some(AttemptId::from_bytes([1; 16]));
    notice.msg_id = Some("msg-1".into());
    notice.counterparty = Some([2; 32]);
    notice.settlement_marks = vec![SettlementMark {
        settlement: [3; 12],
        kind: 2,
        occurrence: [4; 8],
        day: 5,
    }];
    notice.request_hash = Some([6; 32]);
    notice.message_hash = Some([7; 32]);
    notice.raised_at_ms = 8;
    notice.lost_from_ms = Some(9);
    notice.lost_until_ms = Some(10);
    notice.endpoints_withdrawn = endpoint("btc-onchain");
    notice.endpoints_offered = endpoint("btc-lightning-bolt11");
    notice.endpoints_changed = endpoint("btc-lightning-bolt12");
    notice.stop = Some(StopSubject::Allowance { record: [11; 32] });
    notice.request_count = Some(RequestCount::Sender);
    notice.most_counted = vec![[13; 32], [12; 32]];
    for (member, value) in [
        ("settlement", json!({"kind": "Bucket", "number": 23})),
        ("attemptId", json!(attempt(1))),
        ("messageId", json!("msg-1")),
        ("counterparty", json!(pubky_id_text(&[2; 32]))),
        (
            "settlementMarks",
            json!([{
                "settlement": text::<12>(3), "occurrenceKind": 2, "occurrence": text::<8>(4),
            }]),
        ),
        ("requestHash", json!(text::<32>(6))),
        ("messageHash", json!(text::<32>(7))),
        ("raisedAtMs", json!(8)),
        ("lostFromMs", json!(9)),
        ("lostUntilMs", json!(10)),
        ("endpointsWithdrawn", json!(["btc-onchain"])),
        ("endpointsOffered", json!(["btc-lightning-bolt11"])),
        ("endpointsChanged", json!(["btc-lightning-bolt12"])),
        (
            "stop",
            json!({"kind": "Allowance", "record": text::<32>(11)}),
        ),
        ("requestCount", json!("Sender")),
        (
            "mostCounted",
            json!([pubky_id_text(&[13; 32]), pubky_id_text(&[12; 32])]),
        ),
    ] {
        expected[member] = value;
    }
    assert_eq!(json_of(NoticeView::from(notice)), expected);
}

#[tokio::test]
async fn test_views_notice_names_each_subject() {
    let base = notice().await;
    let (record, proof) = ([1; 32], [2; 32]);
    let (record_text, proof_text) = (text::<32>(1), text::<32>(2));
    let application = ApplicationRef {
        generation: 3,
        seq: 4,
        item_hash: [5; 32],
    };
    for (subject, expected) in [
        (
            SettlementSubject::Changed {
                bucket: 23,
                writer: [6; 16],
                application,
            },
            json!({
                "kind": "Changed", "bucket": 23, "writer": text::<16>(6), "generation": 3,
                "sequence": 4, "itemHash": text::<32>(5),
            }),
        ),
        (
            SettlementSubject::Conflicting {
                bucket: 23,
                settlement: [7; 12],
            },
            json!({"kind": "Conflicting", "bucket": 23, "settlement": text::<12>(7)}),
        ),
        (
            SettlementSubject::Tag(record),
            json!({"kind": "Tag", "tag": record_text}),
        ),
        (
            SettlementSubject::RequestedProof { record, proof },
            json!({"kind": "RequestedProof", "record": record_text, "proof": proof_text}),
        ),
        (
            SettlementSubject::CreditedElsewhere { record, proof },
            json!({"kind": "CreditedElsewhere", "record": record_text, "proof": proof_text}),
        ),
        (
            SettlementSubject::DuplicateProof { record },
            json!({"kind": "DuplicateProof", "record": record_text}),
        ),
    ] {
        let mut notice = base.clone();
        notice.settlement = Some(subject);
        assert_eq!(json_of(NoticeView::from(notice))["settlement"], expected);
    }
    let request = RequestRef {
        payee: record,
        request_hash: proof,
    };
    for (stop, expected) in [
        (
            StopSubject::Request(request),
            json!({
                "kind": "Request",
                "id": {"payee": pubky_id_text(&record), "requestHash": proof_text},
            }),
        ),
        (
            StopSubject::SentRequest { record },
            json!({"kind": "SentRequest", "record": record_text}),
        ),
    ] {
        let mut notice = base.clone();
        notice.stop = Some(stop);
        assert_eq!(json_of(NoticeView::from(notice))["stop"], expected);
    }
    let mut notice = base;
    notice.request_count = Some(RequestCount::AllSenders);
    let view = json_of(NoticeView::from(notice));
    assert_eq!(view["requestCount"], "AllSenders");
}

#[tokio::test]
async fn test_views_notice_has_a_name_for_each_kind_of_the_other_bindings() {
    let base = notice().await;
    let mut names = BTreeSet::new();
    for kind in [
        NoticeKind::PaidAfterFailed,
        NoticeKind::HeldWithoutPay,
        NoticeKind::MessageGivenUp,
        NoticeKind::AllowancePlacementExpired,
        NoticeKind::AllowanceAcceptanceBeforeLoss,
        NoticeKind::AllowanceWithdrawalConfirmed,
        NoticeKind::PossiblyDelivered,
        NoticeKind::ListDeliveryUnknown,
        NoticeKind::BlockedMessagesLost,
        NoticeKind::SettlementBucketFull,
        NoticeKind::CreditNeedsUser,
        NoticeKind::SettlementMarksChanged,
        NoticeKind::SettlementCreditedTwice,
        NoticeKind::SettlementCreditedElsewhere,
        NoticeKind::DuplicatePaymentProof,
        NoticeKind::DroppedMessagesLost,
        NoticeKind::FloorRaiseWaiting,
        NoticeKind::StopNotRecorded,
        NoticeKind::PublicEndpointChangeNotPublished,
        NoticeKind::RequestsNotRecorded,
    ] {
        let mut notice = base.clone();
        notice.kind = kind;
        let view = NoticeView::from(notice);
        assert_eq!(view.kind, format!("{kind:?}"));
        names.insert(view.kind);
    }
    // The kinds `paykit-ffi` declares, between the enum's braces.
    let source = include_str!("../../../paykit-ffi/src/notices.rs");
    let (_, kinds) = source.split_once("pub enum WalletNoticeKind {").unwrap();
    let (kinds, _) = kinds.split_once("\n}").unwrap();
    let declared: BTreeSet<&str> = kinds
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("///") && !line.is_empty())
        .map(|line| line.trim_end_matches(','))
        .filter(|kind| *kind != "Other")
        .collect();
    assert_eq!(names, declared);
}

#[test]
fn test_views_number_above_the_limit_comes_as_text() {
    for (number, written) in [
        (MAX_SAFE_INTEGER, json!(9_007_199_254_740_991_u64)),
        (MAX_SAFE_INTEGER + 1, json!("9007199254740992")),
    ] {
        let accepted = MessageDelivery::Accepted {
            accepted_at_ms: number,
        };
        let view = json_of(MessageDeliveryView::from(accepted));
        assert_eq!(view["acceptedAtMs"], written);
    }
}
