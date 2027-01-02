//! The events of this crate against those of the Swift and Kotlin bindings (`paykit-ffi`): each
//! event has the same family, name and fields in every binding, and keeps the ID to acknowledge it
//! by. Native only, as `paykit-ffi` is.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use paykit::WalletEventData;
use paykit_browser_js::input::{event_id, event_id_text, pubky_id_text};
use paykit_browser_js::views::event::EventView;
use paykit_lib::scopes::{keyed_scopes, PAYKIT_SCOPE_NAMES};
use paykit_sdk::rail::FakeRail;
use paykit_sdk::{AppScopes, Paykit, PaykitConfig, Timer};
use pubky_dispatch_client::app::{
    Alarm, AppEvent, BackupRefusal, EntryReceipt, EventId, StoreFailure, StoredMessageIdentity,
};
use pubky_dispatch_client::clock::TestClock;
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{client_namespace, MemoryStore, StateStore, WriteBatch};
use pubky_dispatch_client::testing::{
    AppSpec, ProtocolSpec, Router, Seeds, TestHomeserver, TestIdentity, TestSigner, START_MS,
};
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::http::NoticeReason;
use serde_json::{json, Value};

/// The ID of a message that waited in the store.
const MSG_ID: &str = "0b7c2f4e-6a1d-4c3b-8e5f-9a0b1c2d3e4f";

/// A byte string of `N` times `byte`, and its base64url.
fn bytes<const N: usize>(byte: u8) -> ([u8; N], String) {
    let bytes = [byte; N];
    (bytes, pubky_dispatch_core::enc::b64(&bytes))
}

fn view(event: AppEvent) -> Value {
    serde_json::to_value(EventView::from(event)).unwrap()
}

/// The family `paykit-ffi` puts `event` in.
fn ffi_family(event: AppEvent) -> &'static str {
    match WalletEventData::from(event) {
        WalletEventData::Inbox { .. } => "Inbox",
        WalletEventData::Delivery { .. } => "Delivery",
        WalletEventData::Record { .. } => "Record",
        WalletEventData::Key { .. } => "Key",
        WalletEventData::Account { .. } => "Account",
        WalletEventData::Recovery { .. } => "Recovery",
        WalletEventData::Other => "Other",
    }
}

/// The events of each family as `paykit-ffi` declares them, each with the names of its fields.
fn ffi_events() -> BTreeMap<(String, String), BTreeSet<String>> {
    let source = include_str!("../../paykit-ffi/src/events.rs");
    let (_, declared) = source
        .split_once("\nproject_event_families! {\n")
        .expect("the families are declared");
    let (declared, _) = declared.split_once("\n}\n").expect("the block ends");
    let mut events = BTreeMap::new();
    let (mut family, mut event) = (String::new(), None);
    for line in declared.lines() {
        let word = line.trim();
        if word.starts_with("///") {
            continue;
        }
        let name: String = word
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        match line.len() - line.trim_start().len() {
            4 if !name.is_empty() => family = name,
            8 if !name.is_empty() => {
                events.insert((family.clone(), name.clone()), BTreeSet::new());
                event = Some((family.clone(), name));
            }
            12 => {
                let fields = event.as_ref().and_then(|event| events.get_mut(event));
                fields.expect("a field is in an event").insert(name);
            }
            _ => {}
        }
    }
    assert!(events.len() > 80, "{}", events.len());
    events
}

fn lower_camel_case(name: &str) -> String {
    let mut words = name.split('_');
    let first = words.next().unwrap_or_default().to_owned();
    words.fold(first, |name, word| {
        name + &word[..1].to_ascii_uppercase() + &word[1..]
    })
}

fn receipt() -> EntryReceipt {
    EntryReceipt {
        entry_id: [1; 16],
        invite_code_hash: Some([2; 32]),
        service_key: [3; 32],
        read_at_ms: 40,
    }
}

fn receipt_json() -> Value {
    json!({
        "entryId": bytes::<16>(1).1,
        "inviteCodeHash": bytes::<32>(2).1,
        "serviceKey": bytes::<32>(3).1,
        "readAtMs": 40,
    })
}

/// Every event with a shape of its own that no acknowledgement waits for, with its JSON.
fn named_events() -> Vec<(AppEvent, Value)> {
    let (key, key_text) = bytes::<32>(5);
    let (writer, writer_text) = bytes::<16>(6);
    let (sender, _) = bytes::<32>(7);
    let plain_receipt = EntryReceipt {
        invite_code_hash: None,
        ..receipt()
    };
    let mut plain_receipt_json = receipt_json();
    plain_receipt_json["inviteCodeHash"] = Value::Null;
    let received = |receipt| AppEvent::MessageReceived {
        receipt,
        seq: 9,
        kind: "paykit.private_payment_list".into(),
        msg_id: "msg-1".into(),
        sender,
    };
    let received_json = |receipt: Value| {
        json!({
            "family": "Inbox", "kind": "MessageReceived", "receipt": receipt, "seq": 9,
            "messageKind": "paykit.private_payment_list", "msgId": "msg-1",
            "sender": pubky_id_text(&sender),
        })
    };
    let alarm = |value, json: Value| {
        let json = json!({"family": "Account", "kind": "Alarm", "value": json});
        (AppEvent::Alarm(value), json)
    };
    let store_failing = |failure, of_entry: bool, code: &str, context: &str| {
        let event = AppEvent::StoreFailing {
            seq: 3,
            stored_id: None,
            reads: 2,
            since_ms: 50,
            failure,
        };
        let json = json!({
            "family": "Inbox", "kind": "StoreFailing", "seq": 3, "storedId": null, "reads": 2,
            "sinceMs": 50,
            "failure": {
                "ofEntry": of_entry,
                "error": {
                    "kind": "Storage", "code": code, "context": context, "field": null,
                    "serviceCode": null, "retryAfterMs": null, "quotaLimit": null,
                    "settlementBucket": null, "settlementWarning": null, "keptBatch": null,
                    "refusal": null,
                },
            },
        });
        (event, json)
    };
    vec![
        (received(receipt()), received_json(receipt_json())),
        (received(plain_receipt), received_json(plain_receipt_json)),
        (
            AppEvent::ProtocolDeferred {
                seq: 3,
                stored_id: Some(4),
                protocol: "paykit".into(),
                reason: "waits",
            },
            json!({
                "family": "Inbox", "kind": "ProtocolDeferred", "seq": 3, "storedId": 4,
                "protocol": "paykit", "reason": "waits",
            }),
        ),
        store_failing(
            StoreFailure::unavailable(StoreError::Full),
            false,
            "full",
            &storage_text(StoreError::Full),
        ),
        store_failing(
            StoreFailure::of_entry(StoreError::Corrupt),
            true,
            "corrupt",
            &storage_text(StoreError::Corrupt),
        ),
        (
            AppEvent::KeptBatchesWaiting {
                kept: 2,
                code: Some("rate_limited".into()),
            },
            json!({
                "family": "Delivery", "kind": "KeptBatchesWaiting", "kept": 2,
                "code": "rate_limited",
            }),
        ),
        (
            AppEvent::WriteFlagged {
                key,
                writer,
                reason: "rule".into(),
            },
            json!({
                "family": "Record", "kind": "WriteFlagged", "key": key_text,
                "writer": writer_text, "reason": "rule",
            }),
        ),
        (
            AppEvent::SeenMarksIncomplete {
                protocol: "paykit".into(),
            },
            json!({"family": "Record", "kind": "SeenMarksIncomplete", "protocol": "paykit"}),
        ),
        (
            AppEvent::ListingWaitsForKey,
            json!({"family": "Key", "kind": "ListingWaitsForKey"}),
        ),
        alarm(
            Alarm::Rollback {
                reason: "rule".into(),
            },
            json!({"kind": "Rollback", "reason": "rule"}),
        ),
        alarm(
            Alarm::ProtocolRollback {
                protocol: "paykit".into(),
                reason: "rule".into(),
            },
            json!({"kind": "ProtocolRollback", "protocol": "paykit", "reason": "rule"}),
        ),
        alarm(
            Alarm::Equivocation { version: 8 },
            json!({"kind": "Equivocation", "version": 8}),
        ),
        alarm(
            Alarm::IdentityRollback {
                reason: "rule".into(),
            },
            json!({"kind": "IdentityRollback", "reason": "rule"}),
        ),
        alarm(
            Alarm::ServiceTimeBackwards {
                highest: 9,
                signed: 8,
            },
            json!({"kind": "ServiceTimeBackwards", "highest": 9, "signed": 8}),
        ),
        (
            AppEvent::ListsDiffer {
                added: 1,
                unverified_kept_peers: 2,
                withdrawn_codes: 3,
            },
            json!({
                "family": "Account", "kind": "ListsDiffer", "added": 1,
                "unverifiedKeptPeers": 2, "withdrawnCodes": 3,
            }),
        ),
    ]
}

/// The fixed text of a store failure.
fn storage_text(error: StoreError) -> String {
    paykit_browser_js::error::WalletError::from(error).to_string()
}

/// Every event without a shape of its own that a test outside the client can build.
fn other_events() -> Vec<AppEvent> {
    let (key, app, text) = ([5; 32], [6; 16], || "text".to_owned());
    vec![
        AppEvent::MessageDropped {
            seq: 1,
            check: 2,
            reason: text(),
        },
        AppEvent::Duplicate {
            seq: 1,
            conflicting: true,
        },
        AppEvent::Held { seq: 1 },
        AppEvent::BackupRefused {
            reason: BackupRefusal::TooLarge,
        },
        AppEvent::Unparked {
            seq: 1,
            stored_id: 2,
        },
        AppEvent::Unopenable {
            seq: 1,
            resend_asked: true,
        },
        AppEvent::Unreadable {
            seq: 1,
            resend_asked: true,
        },
        AppEvent::OwedCallHeld { reads: 1 },
        AppEvent::DenyListChangeRefused {
            generation: 1,
            seq: 2,
            reason: text(),
        },
        AppEvent::HeldCursorAhead {
            held: 2,
            position: 1,
        },
        AppEvent::Missed { seq: 1, entries: 2 },
        AppEvent::Rotated { n: 1 },
        AppEvent::RotationLost { n: 1 },
        AppEvent::KeysDeleted { count: 1 },
        AppEvent::AwaitingDeviceSync { n: 1 },
        AppEvent::AwaitingKeys {
            epochs: vec![1],
            entries: 2,
        },
        AppEvent::ReopeningOwed { error: text() },
        AppEvent::KeysThrough { epoch: 1 },
        AppEvent::BundlePartSkipped {
            range: (1, 2),
            reason: text(),
            alert: true,
        },
        AppEvent::FullBundleRequested,
        AppEvent::IdentityUpdated { version: 1 },
        AppEvent::ProviderChanged { generation: 1 },
        AppEvent::RenewalSeen,
        AppEvent::CertificateTaken { issued_at: 1 },
        AppEvent::RecordPublishFailed { error: text() },
        AppEvent::Removed,
        AppEvent::ContinuityUnverified {
            verified_seq: 1,
            checkpoint_seq: 2,
        },
        AppEvent::Moved,
        AppEvent::ClockSkew { skew_ms: 1 },
        AppEvent::PeerEquivocation {
            identity: key,
            version: 1,
        },
        AppEvent::Left,
        AppEvent::KeysDestroyed,
        AppEvent::EvidenceUploaded {
            heads: 1,
            proofs: 2,
        },
        AppEvent::EvidenceRefused { code: text() },
        AppEvent::RecoveryDenyListFull {
            generation: 1,
            over: 2,
        },
        AppEvent::MoveCancelled,
        AppEvent::ProviderFollowed { generation: 1 },
        AppEvent::ReceiveKeyRolledBack {
            shown: 1,
            current: 2,
        },
        AppEvent::ProviderLost {
            lost_generation: 1,
            generation: 2,
        },
        AppEvent::ProviderRecovered { generation: 1 },
        AppEvent::ProviderChangeSuperseded {
            generation: 1,
            newer: 2,
        },
        AppEvent::KeptBatchApplied { batch_id: app },
        AppEvent::KeptBatchSignedAgain {
            batch_id: app,
            wire_batch_id: app,
        },
        AppEvent::AccountBack,
        AppEvent::PushRegistered { handles: 1 },
        AppEvent::PushRemoved,
        AppEvent::MessageAccepted {
            msg_id: text(),
            accepted_at_ms: 1,
        },
        AppEvent::UnreachableApp {
            identity: key,
            app_id: app,
        },
        AppEvent::ResendAfterLoss {
            identity: key,
            messages: 1,
        },
        AppEvent::RecordChanged { key },
        AppEvent::WriteNotTaken { key },
        AppEvent::ClaimChanged { claim_key: key },
        AppEvent::ClaimPinDiffers { claim_key: key },
        AppEvent::AttemptNotHeld {
            claim_key: key,
            attempt_id: app,
        },
    ]
}

/// Every event that waits for an acknowledgement, as the client keeps it, with the JSON of its
/// view but for the ID.
fn duties() -> Vec<(Value, Value)> {
    let (key, key_text) = bytes::<32>(5);
    let (batch, batch_text) = bytes::<16>(6);
    let message = StoredMessageIdentity {
        app_id: [8; 16],
        msg_id: MSG_ID.into(),
        kind: "paykit.receipt".into(),
        hash: [9; 32],
        certificate_hash: [10; 32],
    };
    let message_json = json!({
        "appId": bytes::<16>(8).1, "msgId": MSG_ID, "kind": "paykit.receipt",
        "hash": bytes::<32>(9).1, "certificateHash": bytes::<32>(10).1,
    });
    let dropped = |n, reason: Value, waiting: Value, reason_json: Value, waiting_json: Value| {
        let notice_id = bytes::<24>(n).1;
        let verified = waiting != json!("Sender");
        let duty = json!({"StoredEntryDropped": {
            "stored_id": 3, "seq": 4, "generation": 2, "sender": key_text,
            "accepted_at_ms": 30, "reason": reason, "waiting": waiting, "message": &message,
            "sender_verified": verified, "receipt": receipt(), "notice_id": notice_id,
        }});
        let view = json!({
            "family": "Inbox", "kind": "StoredEntryDropped", "storedId": 3, "seq": 4,
            "generation": 2, "sender": pubky_id_text(&key), "acceptedAtMs": 30,
            "reason": reason_json, "waiting": waiting_json, "message": message_json,
            "senderVerified": verified, "receipt": receipt_json(), "noticeId": notice_id,
        });
        (duty, view)
    };
    let lists = |left_out: &str| {
        let duty = json!({"ListsUnverified": {
            "kept": 1, "replies": 2, "contributed": true, "left_out": left_out,
        }});
        let view = json!({
            "family": "Account", "kind": "ListsUnverified", "kept": 1, "replies": 2,
            "contributed": true, "leftOut": left_out,
        });
        (duty, view)
    };
    let base_unread = |cause: &str| {
        let view = json!({"family": "Account", "kind": "RecordBaseUnread", "cause": cause});
        (json!({"RecordBaseUnread": {"cause": cause}}), view)
    };
    let refused_certificate = |refusal: Value, refusal_json: Value| {
        let duty = json!({"CertificateRefused": {"issued_at": 11, "refusal": refusal}});
        let view = json!({
            "family": "Account", "kind": "CertificateRefused", "issuedAt": 11,
            "refusal": refusal_json,
        });
        (duty, view)
    };
    let recovery = |reason: Value, wire_reason: Value| {
        let duty = json!({"RecoveryRequired": {"notice": {
            "generation": 2, "reason": wire_reason, "permanent": true, "first_seen_ms": 60,
            "service_time_ms": 61,
        }}});
        let view = json!({
            "family": "Recovery", "kind": "RecoveryRequired",
            "notice": {
                "generation": 2, "reason": reason, "permanent": true, "firstSeenMs": 60,
                "serviceTimeMs": 61,
            },
        });
        (duty, view)
    };
    let recovery_for = |reason, name: &str| {
        let wire = serde_json::to_value::<NoticeReason>(reason);
        recovery(json!(name), wire.unwrap())
    };
    let other = |family: &str, name: &str, fields: Value| {
        let view = json!({"family": family, "kind": "Other", "name": name});
        (json!({ name: fields }), view)
    };
    let delete = json!({
        "version": [1, 2], "item_hash": key_text,
    });
    let of_message = json!({
        "seq": 1, "stored_id": 2, "sender": key_text, "msg_id": "msg-3", "kind": "kind",
        "code": null, "conflicting": true,
    });
    vec![
        dropped(
            1,
            json!("Age"),
            json!("Sender"),
            json!({"kind": "Age"}),
            json!({"kind": "Sender"}),
        ),
        dropped(
            2,
            json!("PerSender"),
            json!({"Key": {"data_epoch": 12}}),
            json!({"kind": "PerSender"}),
            json!({"kind": "Key", "dataEpoch": 12}),
        ),
        dropped(
            3,
            json!("Total"),
            json!("Admission"),
            json!({"kind": "Total"}),
            json!({"kind": "Admission"}),
        ),
        dropped(
            4,
            json!({"Rules": {"check": 7}}),
            json!("Admission"),
            json!({"kind": "Rules", "check": 7}),
            json!({"kind": "Admission"}),
        ),
        (
            json!({"MessageUndelivered": {"msg_id": "msg-1", "resend": true}}),
            json!({
                "family": "Delivery", "kind": "MessageUndelivered", "msgId": "msg-1",
                "resend": true,
            }),
        ),
        (
            json!({"DeliveryUnknown": {"msg_id": "msg-1"}}),
            json!({"family": "Delivery", "kind": "DeliveryUnknown", "msgId": "msg-1"}),
        ),
        (
            json!({"KeptBatchDropped": {"batch_id": batch_text}}),
            json!({"family": "Delivery", "kind": "KeptBatchDropped", "batchId": batch_text}),
        ),
        (
            json!({"BatchRefused": {"batch_id": batch_text, "code": "forbidden"}}),
            json!({
                "family": "Delivery", "kind": "BatchRefused", "batchId": batch_text,
                "code": "forbidden",
            }),
        ),
        (
            json!({"AlarmEnded": {"alarm": Alarm::Equivocation { version: 8 }, "generation": 3}}),
            json!({
                "family": "Account", "kind": "AlarmEnded",
                "alarm": {"kind": "Equivocation", "version": 8}, "generation": 3,
            }),
        ),
        (
            json!({"RegisteredElsewhere": {"n": 2, "at_ms": 70}}),
            json!({"family": "Account", "kind": "RegisteredElsewhere", "n": 2, "atMs": 70}),
        ),
        (
            json!({"RegisteredElsewhere": {"n": 3}}),
            json!({"family": "Account", "kind": "RegisteredElsewhere", "n": 3, "atMs": null}),
        ),
        refused_certificate(
            json!({"UnownedRoot": "root"}),
            json!({"kind": "UnownedRoot", "value": "root"}),
        ),
        refused_certificate(
            json!({"Protocol": {"protocol": "paykit", "reason": "rule"}}),
            json!({"kind": "Protocol", "protocol": "paykit", "reason": "rule"}),
        ),
        (
            json!({"RecordEditsHeld": {"protocols": ["paykit"], "accepts_changed": true}}),
            json!({
                "family": "Account", "kind": "RecordEditsHeld", "protocols": ["paykit"],
                "acceptsChanged": true,
            }),
        ),
        base_unread("EntryUnverified"),
        base_unread("CertificateRefused"),
        base_unread("OtherCertificate"),
        lists("Nothing"),
        lists("KeptAndReplies"),
        lists("Everything"),
        recovery(Value::Null, Value::Null),
        recovery_for(NoticeReason::Behind, "Behind"),
        recovery_for(NoticeReason::Fork, "Fork"),
        recovery_for(NoticeReason::MarkLost, "MarkLost"),
        (
            json!({"RecoveryNoticeCleared": {"generation": 2}}),
            json!({"family": "Recovery", "kind": "RecoveryNoticeCleared", "generation": 2}),
        ),
        (
            json!({"RestoreLeftBehind": {
                "duty_events": 1, "owed_calls": 2, "record_edits": 3,
            }}),
            json!({
                "family": "Recovery", "kind": "RestoreLeftBehind", "dutyEvents": 1,
                "owedCalls": 2, "recordEdits": 3,
            }),
        ),
        (
            json!({"MessagesHeldAtRestore": {
                "protocol": "paykit", "msg_ids": ["msg-1", "msg-2"],
            }}),
            json!({"family": "Recovery", "kind": "MessagesHeldAtRestore", "held": 2}),
        ),
        other(
            "Inbox",
            "Parked",
            json!({"seq": 1, "stored_id": 2, "reason": "Quota"}),
        ),
        other("Inbox", "EffectRefused", of_message.clone()),
        other("Inbox", "EffectUncertain", of_message.clone()),
        other("Inbox", "ReleasedDuplicate", of_message),
        other(
            "Record",
            "AttemptDropped",
            json!({"claim_key": key_text, "attempt_id": pubky_dispatch_core::enc::b64(&batch)}),
        ),
        other(
            "Record",
            "PutBackWaits",
            json!({"key": key_text, "delete": delete}),
        ),
        other(
            "Record",
            "PutBackRefused",
            json!({"key": key_text, "delete": delete, "reason": "rule"}),
        ),
        other(
            "Delivery",
            "LocalWritesRefused",
            json!({"call": {"DenyGap": {"generation": 1, "seq": 2}}}),
        ),
        other(
            "Record",
            "RecordUncheckable",
            json!({
                "key": key_text, "writer": batch_text, "generation": 1, "version": 2,
                "mark_bytes": 3,
            }),
        ),
        other("Record", "RecordDivergent", json!({"key": key_text})),
        other("Account", "MemberChanged", json!({"protocol": "paykit"})),
        (
            json!("AccountGone"),
            json!({"family": "Account", "kind": "Other", "name": "AccountGone"}),
        ),
    ]
}

/// A timer whose waits are over at once.
struct NoWait;

impl Timer for NoWait {
    fn sleep(&self, _: u64) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// The unacknowledged events of a wallet whose store keeps `duties`, oldest first.
async fn kept_events(duties: impl IntoIterator<Item = Value>) -> Vec<AppEvent> {
    let signer = TestSigner::at(
        TestIdentity::new(&Seeds::default(), "payer"),
        "https://payer-dispatch.example",
        Arc::new(TestClock::new(START_MS)),
        Arc::new(TestHomeserver::new()),
        ProtocolSpec {
            keyed_scopes: keyed_scopes(&PAYKIT_SCOPE_NAMES.map(str::to_owned)),
            ..ProtocolSpec::default()
        },
    );
    let router = Arc::new(Router::new());
    router.add_dispatch(signer.origin(), signer.dispatch());
    let store = Arc::new(MemoryStore::new());
    let env = || signer.env_with(Arc::clone(&store) as _, Arc::clone(&router) as _);
    let scopes = AppScopes::new().pay().build().unwrap();
    let names: Vec<&str> = scopes.scopes.iter().map(String::as_str).collect();
    let spec = AppSpec::new(&names).with_permissions(&scopes.permissions);
    let keys = signer.identity().app_keys("app");
    let request = signer.approve(&keys, &spec).unwrap();
    let rail = || Arc::new(FakeRail::new());
    let config = PaykitConfig::default;
    let joined = Paykit::join(env(), config(), request, rail(), Arc::new(NoWait));
    let app_id = Box::pin(joined).await.unwrap().app_id();

    let ns = client_namespace(&app_id);
    let version: Value = {
        let meta = store.get(&ns, b"meta").unwrap().unwrap();
        serde_json::from_slice::<Value>(&meta).unwrap()["v"].clone()
    };
    let mut batch = WriteBatch::new();
    let mut next = 1;
    for duty in duties {
        let kept = json!({"v": version, "d": {"to": ["paykit"], "duty": duty}});
        batch
            .put(&ns, format!("duty/{next:020}"), kept.to_string())
            .unwrap();
        next += 1;
    }
    let counter = json!({"v": version, "d": next}).to_string();
    batch.put(&ns, "dutyn", counter).unwrap();
    store.commit(batch).unwrap();

    let loaded = Paykit::load(env(), config(), app_id, rail(), Arc::new(NoWait));
    let mut wallet = Box::pin(loaded).await.unwrap();
    wallet.unacknowledged_events().await.unwrap()
}

/// Every event that waits for an acknowledgement, with the JSON of its view but for the ID.
async fn duty_events() -> Vec<(AppEvent, Value)> {
    let (kept, views): (Vec<_>, Vec<_>) = duties().into_iter().unzip();
    let events = kept_events(kept).await;
    assert_eq!(events.len(), views.len());
    events.into_iter().zip(views).collect()
}

/// The name of an event's case in the client.
fn case(event: &AppEvent) -> String {
    let text = format!("{event:?}");
    text.chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect()
}

#[tokio::test]
async fn test_events_have_their_shape_and_keep_their_id() {
    for (event, mut expected) in named_events() {
        expected["id"] = Value::Null;
        assert_eq!(view(event), expected);
    }
    let mut ids = BTreeSet::new();
    for (event, mut expected) in duty_events().await {
        let id: EventId = event.id().unwrap();
        expected["id"] = json!(event_id_text(id));
        let view = view(event);
        assert_eq!(view, expected);
        let text = view["id"].as_str().unwrap();
        assert_eq!(event_id(text, "through").unwrap(), id);
        assert!(ids.insert(text.to_owned()));
    }
}

#[test]
fn test_events_without_a_shape_come_as_other_with_their_name() {
    for event in other_events() {
        let expected = json!({
            "id": null, "family": ffi_family(event.clone()), "kind": "Other",
            "name": case(&event),
        });
        assert_eq!(view(event), expected);
    }
}

#[tokio::test]
async fn test_events_have_the_families_names_and_fields_of_the_other_bindings() {
    let declared = ffi_events();
    let named = named_events().into_iter().map(|(event, _)| event);
    let duties = duty_events().await.into_iter().map(|(event, _)| event);
    let mut seen = BTreeSet::new();
    for event in named.chain(duties).chain(other_events()) {
        let (family, name) = (ffi_family(event.clone()), case(&event));
        let mut view = view(event);
        let members = view.as_object_mut().unwrap();
        assert!(members.remove("id").is_some(), "{name}");
        assert_eq!(members.remove("family").unwrap(), family, "{name}");
        let fields = declared.get(&(family.to_owned(), name.clone())).unwrap();
        seen.insert((family.to_owned(), name.clone()));
        if members["kind"] == "Other" {
            assert_eq!(members["name"], name);
            continue;
        }
        assert_eq!(members.remove("kind").unwrap(), name);
        let members: BTreeSet<String> = members.keys().cloned().collect();
        let expected: BTreeSet<String> = fields
            .iter()
            .map(|field| match field.as_str() {
                // The page tells an event by its `kind`.
                "kind" => "messageKind".to_owned(),
                field => lower_camel_case(field),
            })
            .collect();
        assert_eq!(members, expected, "{name}");
    }
    // The client lets nobody else build these, and its store doesn't keep them.
    let unbuilt: Vec<_> = declared
        .keys()
        .filter(|event| !seen.contains(event))
        .collect();
    let names: Vec<&str> = unbuilt.iter().map(|(_, name)| name.as_str()).collect();
    assert_eq!(
        names,
        ["MemberDropped", "OwnRecordConflict", "RecordShownOlder"]
    );
    // So their names are checked in the source.
    let source = include_str!("../src/views/event.rs");
    let (_, families) = source.split_once("    families! {\n").unwrap();
    for (family, name) in unbuilt {
        let (_, events) = families.split_once(&format!("{family} {{")).unwrap();
        let (events, _) = events.split_once('}').unwrap();
        let mut events = events.split(',').map(str::trim);
        assert!(events.any(|event| event == name), "{family} {name}");
    }
}
