//! Protected-record deletion rules, first creation at `{0, 0}` on a continuous history,
//! and wire privacy of opaque collection IDs (Paykit spec 6, Paykit wire 5.1, Dispatch spec 13.3).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use paykit_lib::allowances::AllowanceTerms;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::scopes::PRUNE;
use paykit_lib::{Asset, Decimal, Label, PaymentEndpointPayload};
use paykit_sdk::{
    AppScopes, HeldForUserReason, PayOptions, PayOutcome, Paykit, PaykitConfig, Rail,
    ReceiptDetails, Refusal, RequestedScopes,
};
use pubky_dispatch_client::app::{
    Alarm, AppError, Collection as DispatchCollection, KeptReason, RecordContent, RecordRead,
    RecordTarget, Refusal as ClientRefusal, UserConfirmed,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::testing::{AppSpec, ScriptedDispatch, TestSigner};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::ops::{IdInputs, OpKind, RecordPut};
use pubky_dispatch_core::records::{Inbox, CLOCK_TOLERANCE_MS};
use pubky_dispatch_core::sealed::SealedValue;

use crate::common::{
    draft, inject_raw_value, receive_two_payer_requests, request_from, store, World,
};

/// All ten Paykit collection names (Paykit spec 6, Paykit wire 5.1) that must never appear
/// on the Dispatch wire (Dispatch spec 13.3).
const ALL_COLLECTION_NAMES: [&str; 10] = [
    "paykit.payer_activity",
    "paykit.payee_activity",
    "paykit.payment_lists",
    "paykit.private_list_publications",
    "paykit.recovery_uploads",
    "paykit.block_floor",
    "paykit.settlements",
    "paykit.allowance_proposals",
    "paykit.allowances",
    "paykit.allowance_ledgers",
];

/// Unprefixed suffixes of the ten Paykit collections; checking these too ensures neither the
/// full `paykit.<name>` nor its suffix leaks onto the Dispatch wire.
const BARE_COLLECTION_SUFFIXES: [&str; 10] = [
    "payer_activity",
    "payee_activity",
    "payment_lists",
    "private_list_publications",
    "recovery_uploads",
    "block_floor",
    "settlements",
    "allowance_proposals",
    "allowances",
    "allowance_ledgers",
];

/// Recorded HTTP requests: `(method, path_and_query, body)`.
type RecordedRequests = Arc<Mutex<Vec<(String, String, Vec<u8>)>>>;

/// Transport wrapper that records every HTTP request sent to a Dispatch.
struct RecordingTransport {
    inner: Arc<dyn Transport>,
    recorded: RecordedRequests,
}

impl RecordingTransport {
    fn new(inner: Arc<dyn Transport>) -> (Self, RecordedRequests) {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                inner,
                recorded: Arc::clone(&recorded),
            },
            recorded,
        )
    }
}

impl Transport for RecordingTransport {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        self.recorded.lock().unwrap().push((
            request.method.clone(),
            request.path_and_query.clone(),
            request.body.clone(),
        ));
        Box::pin(async move { self.inner.send(request).await })
    }
}

/// Transport wrapper that strips `"proof"` from record-read answers once armed and re-signs
/// the HTTP response with the Dispatch service key, to exercise an authentic service answer
/// carrying an unproved delete (Dispatch spec 8.2, Paykit spec 6).
struct StripProofTransport {
    inner: Arc<dyn Transport>,
    service_secret: [u8; 32],
    armed: Arc<std::sync::atomic::AtomicBool>,
}

impl Transport for StripProofTransport {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        let strip = self.armed.load(std::sync::atomic::Ordering::SeqCst)
            && request.method == "GET"
            && request.path_and_query.contains("/records/");
        let service_secret = self.service_secret;
        let req_meta = strip.then(|| {
            (
                request.method.clone(),
                request.path_and_query.clone(),
                request.origin.clone(),
                request.body.clone(),
                request.headers.clone(),
            )
        });
        Box::pin(async move {
            let mut response = self.inner.send(request).await?;
            if let Some((method, path_and_query, origin, req_body, req_headers)) = req_meta {
                if response.status == 200 {
                    if let Ok(mut value) =
                        serde_json::from_slice::<serde_json::Value>(&response.body)
                    {
                        if let Some(obj) = value.as_object_mut() {
                            obj.remove("proof");
                            response.body = serde_json::to_vec(&value).unwrap();
                            let headers = pubky_dispatch_core::http::ReceivedHeaders::of(
                                req_headers
                                    .iter()
                                    .map(|h| (h.name.as_str(), h.value.as_bytes())),
                            );
                            let server_time = response
                                .header(pubky_dispatch_core::http::header::SERVER_TIME)
                                .unwrap()
                                .to_owned();
                            let head = response
                                .header(pubky_dispatch_core::http::header::HEAD)
                                .map(str::to_owned);
                            let key =
                                pubky_dispatch_core::keys::IdentityKey::from_secret(service_secret);
                            let sig = pubky_dispatch_core::http::sign_response(
                                &key,
                                &pubky_dispatch_core::http::ResponseParts {
                                    status: response.status,
                                    request: pubky_dispatch_core::http::ReceivedRequest {
                                        method: &method,
                                        path_and_query: &path_and_query,
                                        body: pubky_dispatch_core::http::BodyField::read(&req_body),
                                        origin: &origin,
                                        headers: &headers,
                                    },
                                    server_time: &server_time,
                                    head: head.as_deref(),
                                    body: &response.body,
                                },
                            );
                            let sig_b64 = pubky_dispatch_core::enc::b64(&sig);
                            if let Some(header) = response.headers.iter_mut().find(|h| {
                                h.name.eq_ignore_ascii_case(
                                    pubky_dispatch_core::http::header::SERVICE_SIGNATURE,
                                )
                            }) {
                                header.value = sig_b64;
                            }
                        }
                    }
                }
            }
            Ok(response)
        })
    }
}

/// Out-of-band signer-approved app holding `paykit_prune` (which no Paykit app ever requests,
/// Paykit spec 3.1) submitting a proved delete (`record.put` with sealed empty plaintext) for
/// `target` at its current version.
async fn inject_proved_delete(
    signer: &TestSigner,
    reader: &Paykit,
    target: &RecordTarget,
    natural_key: &[u8],
    pruner_name: &str,
) {
    let key = reader.app().record_key(target).unwrap();
    let held = reader.app().shared_record(&key).await.unwrap().unwrap();
    let pruner_keys = signer.identity().app_keys(pruner_name);
    let read_scope = target.collection.policy.read_scope.as_str();
    signer
        .register_app(&pruner_keys, &AppSpec::new(&[read_scope, PRUNE]))
        .unwrap();
    let collection = reader.app().collection_id(&target.collection.name);
    let identity = reader.identity();
    let epoch = reader.app().data_epoch();
    let scope_key = reader.app().scope_key(epoch, read_scope).unwrap();
    let value_sealed =
        SealedValue::seal(&scope_key, &identity, epoch, read_scope, &key, &[]).unwrap();
    let blinded_key = reader
        .app()
        .naming_key()
        .record_blind(&collection, natural_key);
    let op = OpKind::RecordPut(RecordPut {
        key,
        collection,
        policy: target.collection.policy.clone(),
        expected_version: held.version,
        value_sealed,
        id_inputs: IdInputs { blinded_key },
    });
    signer.dispatch().app_op(&pruner_keys, op).unwrap();
}

/// The opened value `app` holds at `target`.
async fn record_bytes(app: &Paykit, target: &RecordTarget) -> Vec<u8> {
    let key = app.app().record_key(target).unwrap();
    let held = app.app().shared_record(&key).await.unwrap().unwrap();
    held.content.value().unwrap().to_vec()
}

/// Assert that a readable value at the wrong key was refused without becoming the seen mark.
pub(crate) async fn assert_wrong_key_refused(reader: &Paykit, target: &RecordTarget) {
    let key = reader.app().record_key(target).unwrap();
    let flagged = reader.app().flagged_writes().await.unwrap();
    let seen = reader.app().record_seen(&key).await.unwrap();
    assert_eq!((flagged.len(), seen), (1, None), "{flagged:?}");
    let held = reader.app().shared_record(&key).await.unwrap().unwrap();
    assert!(
        held.authenticated && held.flagged,
        "wrong-key writer was not flagged: {held:?}"
    );
    assert!(
        matches!(
            &held.content,
            RecordContent::Unreadable(pubky_dispatch_client::app::Unopened::Refused)
        ),
        "wrong-key value was not retained as refused: {held:?}"
    );
}

/// Assert that the natural-key control or legitimate successor is live and seen.
pub(crate) async fn assert_value_accepted(reader: &Paykit, target: &RecordTarget, value: &[u8]) {
    let key = reader.app().record_key(target).unwrap();
    let held = reader.app().shared_record(&key).await.unwrap().unwrap();
    assert!(
        held.authenticated && !held.flagged && !held.not_taken,
        "bound value was not accepted: {held:?}"
    );
    assert_eq!(held.content.value(), Some(value));
    assert_eq!(
        reader.app().record_seen(&key).await.unwrap().as_deref(),
        Some(value)
    );
}

/// Assert that `app`'s own write of `value` at `target` is refused before anything is signed.
pub(crate) async fn assert_local_write_refused(
    w: &World,
    signer: &TestSigner,
    app: &mut Paykit,
    target: &RecordTarget,
    value: &[u8],
) {
    let key = app.app().record_key(target).unwrap();
    let writes = w.record_writes(signer, &key);
    let error = app
        .app_mut()
        .put_record(target, value, Vec::new())
        .await
        .unwrap_err();
    assert!(
        matches!(error, AppError::Refused(ClientRefusal::Usage(_))),
        "{error:?}"
    );
    assert_eq!(w.record_writes(signer, &key), writes);
}

/// Assert that local delete is refused with `Usage` and an authorized out-of-band delete
/// (writer holding `paykit_prune`) is refused by the v0.2 reader without raising
/// `Alarm::Rollback`: the verified copy stays intact, the writer is flagged, and a follow-up
/// write over the refused version succeeds (Paykit spec 6, Dispatch spec 10.3).
async fn assert_protected_record_guards(
    signer: &TestSigner,
    wallet: &mut Paykit,
    target: &RecordTarget,
    natural_key: &[u8],
    pruner_name: &str,
) {
    let key = wallet.app().record_key(target).unwrap();
    let before = wallet.app().shared_record(&key).await.unwrap().unwrap();
    let before_bytes = before
        .content
        .value()
        .expect("verified value before delete")
        .to_vec();

    // Local delete APIs are refused up front by `PaykitProtocol::delete_forbidden`.
    assert!(matches!(
        wallet
            .app_mut()
            .delete_record(target, Vec::new())
            .await
            .unwrap_err(),
        AppError::Refused(ClientRefusal::Usage(_))
    ));
    assert!(matches!(
        wallet
            .app_mut()
            .record_op(target, None, Vec::new())
            .await
            .unwrap_err(),
        AppError::Refused(ClientRefusal::Usage(_))
    ));

    // Inject a proved delete from an out-of-band writer holding `paykit_prune`.
    inject_proved_delete(signer, wallet, target, natural_key, pruner_name).await;

    // The service accepted the delete under `paykit_prune` (Dispatch spec 10.3), so the v0.2
    // reader refuses it without raising `Alarm::Rollback`, keeps its verified copy, flags the
    // writer, and follows the refused delete's version so a successor write succeeds cleanly.
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.app().alarm(),
        None,
        "authorized delete under paykit_prune must not raise Alarm::Rollback for {}",
        target.collection.name
    );
    assert!(
        !wallet.app().flagged_writes().await.unwrap().is_empty(),
        "expected writer flagged for refused delete in {}",
        target.collection.name
    );
    let after = wallet.app().shared_record(&key).await.unwrap().unwrap();
    assert_eq!(after.content, RecordContent::Value(before_bytes.clone()));
    // Follow-up write over the refused delete's version succeeds without looping on 409.
    wallet
        .app_mut()
        .put_record(target, &before_bytes, Vec::new())
        .await
        .unwrap();
    let restored = wallet.app().shared_record(&key).await.unwrap().unwrap();
    assert_eq!(restored.content, RecordContent::Value(before_bytes));
    assert_ne!(restored.version, before.version);
}

#[tokio::test]
async fn test_protected_records_refuse_local_and_authorized_delete_without_alarm() {
    // Protected collections (`paykit.payer_activity`, `paykit.payee_activity` plain and
    // labelled, and `paykit.payment_lists`) refuse local delete and refuse an out-of-band
    // `paykit_prune` delete without raising `Alarm::Rollback`, keeping the verified copy and
    // flagging the writer (Paykit spec 6, Paykit wire 5.1, Dispatch spec 10.3).

    // 1. `payer_activity`
    {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let natural = natural_key::request_record(&w.bob_id(), &request.request_hash);
        let target = RecordTarget::new(
            DispatchCollection::new(
                Collection::PayerActivity.name(),
                Collection::PayerActivity.fixed_policy(),
            ),
            &natural,
        );
        assert_protected_record_guards(&w.alice, &mut wallet, &target, &natural, "pruner-payer")
            .await;
    }

    // 2. `payee_activity` (plain)
    {
        let w = World::new();
        let mut shop = w.shop().await;
        let _wallet = w.wallet("wallet").await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let natural = natural_key::request_record(&w.bob_id(), &request.request_hash);
        let target = RecordTarget::new(
            DispatchCollection::new(
                Collection::PayeeActivity.name(),
                Collection::PayeeActivity.fixed_policy(),
            ),
            &natural,
        );
        assert_protected_record_guards(&w.bob, &mut shop, &target, &natural, "pruner-payee").await;
    }

    // 3. `payee_activity` (labelled `paykit_request:shop1`)
    {
        let w = World::new();
        let label = Label::parse("shop1").unwrap();
        let mut shop = w
            .join(
                &w.bob,
                "labelled-shop",
                AppScopes::new().request_label(&label).build().unwrap(),
            )
            .await;
        let mut wallet = w.wallet("wallet").await;
        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let natural = natural_key::request_record(&w.bob_id(), &request.request_hash);
        let target = RecordTarget::new(
            DispatchCollection::new(
                Collection::PayeeActivity.name(),
                Collection::PayeeActivity.policy(Some(&label)),
            ),
            &natural,
        );
        assert_protected_record_guards(&w.bob, &mut shop, &target, &natural, "pruner-labelled")
            .await;
    }

    // 4. `payment_lists`
    {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        w.list_to_alice(
            &mut shop,
            &[wallet.app_id()],
            paykit_lib::ListVersion::new(1, 1).unwrap(),
        )
        .await;
        wallet.receive(None).await.unwrap();
        let natural = natural_key::payment_list(&w.bob_id(), &shop.app_id());
        let target = RecordTarget::new(
            DispatchCollection::new(
                Collection::PaymentLists.name(),
                Collection::PaymentLists.fixed_policy(),
            ),
            &natural,
        );
        assert_protected_record_guards(&w.alice, &mut wallet, &target, &natural, "pruner-list")
            .await;
    }
}

async fn payment_list_fixture() -> (
    World,
    Paykit,
    Paykit,
    Paykit,
    RecordTarget,
    RecordTarget,
    Vec<u8>,
    Vec<u8>,
) {
    let w = World::new();
    let mut source = w.wallet("source").await;
    let writer = w.wallet("writer").await;
    let mut shop = w.shop().await;
    let second = w
        .join(
            &w.bob,
            "second",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    source.app_mut().invite(&w.bob_id()).await.unwrap();
    w.list_to_alice(
        &mut shop,
        &[source.app_id()],
        paykit_lib::ListVersion::new(1, 1).unwrap(),
    )
    .await;
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        crate::common::endpoint("btc-lightning-bolt12"),
        paykit_lib::bodies::ListEndpoint {
            payload: PaymentEndpointPayload::new("lno1second").unwrap(),
            single_use: false,
        },
    );
    let body = paykit_lib::bodies::PrivatePaymentList {
        version: paykit_lib::ListVersion::new(1, 1).unwrap(),
        payment_endpoints: endpoints,
        expires_at: w.clock.now_ms() + 30 * 24 * crate::common::HOUR_MS,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.bob,
        "second",
        &w.alice,
        &[source.app_id()],
        "paykit.private_payment_list",
        Vec::new(),
        body,
    );
    source.receive(None).await.unwrap();

    let target_of = |app_id: &[u8; 16]| {
        RecordTarget::new(
            DispatchCollection::new(
                Collection::PaymentLists.name(),
                Collection::PaymentLists.fixed_policy(),
            ),
            &natural_key::payment_list(&w.bob_id(), app_id),
        )
    };
    let natural = target_of(&shop.app_id());
    let wrong = target_of(&second.app_id());
    let foreign = record_bytes(&source, &natural).await;
    let legitimate = record_bytes(&source, &wrong).await;
    assert_ne!(foreign, legitimate);
    (
        w, source, writer, second, natural, wrong, foreign, legitimate,
    )
}

#[tokio::test]
async fn test_protected_payment_list_at_another_natural_key_refused_without_seen_mark() {
    let (w, mut source, mut writer, _, natural, wrong, foreign, legitimate) =
        payment_list_fixture().await;

    inject_raw_value(&w.alice, "writer", &mut writer, &wrong, &foreign).await;
    let mut reader = w.wallet("reader").await;
    reader.receive(None).await.unwrap();
    assert_wrong_key_refused(&reader, &wrong).await;
    assert_value_accepted(&reader, &natural, &foreign).await;

    inject_raw_value(&w.alice, "writer", &mut writer, &wrong, &legitimate).await;
    reader.receive(None).await.unwrap();
    assert_value_accepted(&reader, &wrong, &legitimate).await;
    assert_local_write_refused(&w, &w.alice, &mut source, &wrong, &foreign).await;
}

#[tokio::test]
async fn test_protected_payer_activity_at_another_natural_key_refused_without_seen_mark() {
    let w = World::new();
    let _shop = w.shop().await;
    let mut source = w.wallet("source").await;
    let mut writer = w.wallet("writer").await;
    let (first_ref, second_ref) = receive_two_payer_requests(&w, &mut source).await;
    let natural = crate::outcome_record::payer_record(&first_ref);
    let wrong = crate::outcome_record::payer_record(&second_ref);
    let foreign = record_bytes(&source, &natural).await;
    let legitimate = record_bytes(&source, &wrong).await;

    inject_raw_value(&w.alice, "writer", &mut writer, &wrong, &foreign).await;
    let mut reader = w.wallet("reader").await;
    reader.receive(None).await.unwrap();
    assert_wrong_key_refused(&reader, &wrong).await;
    assert_value_accepted(&reader, &natural, &foreign).await;

    inject_raw_value(&w.alice, "writer", &mut writer, &wrong, &legitimate).await;
    reader.receive(None).await.unwrap();
    assert_value_accepted(&reader, &wrong, &legitimate).await;
    assert_local_write_refused(&w, &w.alice, &mut source, &wrong, &foreign).await;
}

async fn payee_activity_at_another_natural_key(label: Option<Label>) {
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let scopes = || match &label {
        Some(label) => AppScopes::new().request_label(label).build().unwrap(),
        None => AppScopes::new().request().build().unwrap(),
    };
    let mut source = w.join(&w.bob, "source", scopes()).await;
    let mut writer = w.join(&w.bob, "writer", scopes()).await;
    let request = |reference: &str| {
        let mut body = serde_json::json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": reference,
            "proposal_expires_at": null,
            "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
        });
        if let Some(label) = &label {
            body["label"] = serde_json::Value::String(label.as_str().to_owned());
        }
        source
            .app()
            .sign_message(pubky_dispatch_client::app::OutgoingMessage::new(
                w.alice_id(),
                "paykit.payment_request",
                body.as_object().cloned().unwrap(),
            ))
            .unwrap()
    };
    let first = request("order-first");
    let second = request("order-second");
    let target_of = |hash: &[u8; 32]| {
        RecordTarget::new(
            DispatchCollection::new(
                Collection::PayeeActivity.name(),
                Collection::PayeeActivity.policy(label.as_ref()),
            ),
            &natural_key::request_record(&w.bob_id(), hash),
        )
    };
    let natural = target_of(&first.hash());
    let wrong = target_of(&second.hash());
    for (signed, target) in [(&first, &natural), (&second, &wrong)] {
        let copy = paykit_lib::records::StoredMessage::new(
            w.bob_id(),
            source.app().cert().signed(),
            signed.plaintext().clone(),
            None,
            &w.alice_id(),
        )
        .unwrap();
        let mut record = paykit_lib::records::ActivityRecord::new(
            paykit_lib::records::ActivitySide::Payee,
            w.alice_id(),
        );
        record.msg_ids = vec![copy.message().msg_id.clone()];
        record.request = Some(copy);
        let value = record.to_json().unwrap();
        let entry = source
            .app_mut()
            .record_op(target, Some(&value), Vec::new())
            .await
            .unwrap();
        source
            .app_mut()
            .submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(entry))
            .await
            .unwrap();
    }
    let foreign = record_bytes(&source, &natural).await;
    let legitimate = record_bytes(&source, &wrong).await;

    inject_raw_value(&w.bob, "writer", &mut writer, &wrong, &foreign).await;
    let mut reader = w.join(&w.bob, "reader", scopes()).await;
    reader.receive(None).await.unwrap();
    assert_wrong_key_refused(&reader, &wrong).await;
    assert_value_accepted(&reader, &natural, &foreign).await;

    inject_raw_value(&w.bob, "writer", &mut writer, &wrong, &legitimate).await;
    reader.receive(None).await.unwrap();
    assert_value_accepted(&reader, &wrong, &legitimate).await;
    assert_local_write_refused(&w, &w.bob, &mut source, &wrong, &foreign).await;
}

#[tokio::test]
async fn test_protected_payee_activity_at_another_natural_key_refused_without_seen_mark() {
    payee_activity_at_another_natural_key(None).await;
}

#[tokio::test]
async fn test_protected_labelled_payee_activity_at_another_natural_key_refused_without_seen_mark() {
    payee_activity_at_another_natural_key(Some(Label::parse("shop1").unwrap())).await;
}

#[tokio::test]
async fn test_protected_labelled_payee_activity_payer_message_of_another_label_refused() {
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let payer = w.wallet("payer").await;
    let mut source = w.shop().await;
    let scopes = || AppScopes::new().request().build().unwrap();
    let mut writer = w.join(&w.bob, "writer", scopes()).await;
    let label = Label::parse("shop1").unwrap();
    let body = serde_json::json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": "order-labelled",
        "proposal_expires_at": null,
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" },
        "label": label.as_str(),
    });
    let request = source
        .app()
        .sign_message(pubky_dispatch_client::app::OutgoingMessage::new(
            w.alice_id(),
            "paykit.payment_request",
            body.as_object().cloned().unwrap(),
        ))
        .unwrap();
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayeeActivity.name(),
            Collection::PayeeActivity.policy(Some(&label)),
        ),
        &natural_key::request_record(&w.bob_id(), &request.hash()),
    );
    let stored_request = paykit_lib::records::StoredMessage::new(
        w.bob_id(),
        source.app().cert().signed(),
        request.plaintext().clone(),
        None,
        &w.alice_id(),
    )
    .unwrap();
    // The request alone, then with the payer's acceptance under `label`.
    let record = |label: Option<&str>| {
        let mut record = paykit_lib::records::ActivityRecord::new(
            paykit_lib::records::ActivitySide::Payee,
            w.alice_id(),
        );
        record.msg_ids = vec![stored_request.message().msg_id.clone()];
        record.request = Some(stored_request.clone());
        if let Some(label) = label {
            let mut outgoing = pubky_dispatch_client::app::OutgoingMessage::new(
                w.bob_id(),
                "paykit.payment_request_acceptance",
                serde_json::json!({ "label": label })
                    .as_object()
                    .cloned()
                    .unwrap(),
            );
            outgoing.refs.push(request.hash());
            let signed = payer.app().sign_message(outgoing).unwrap();
            let response = paykit_lib::records::StoredMessage::new(
                w.alice_id(),
                payer.app().cert().signed(),
                signed.plaintext().clone(),
                None,
                &w.bob_id(),
            )
            .unwrap();
            record.msg_ids.push(response.message().msg_id.clone());
            record.response = Some(response);
        }
        record.to_json().unwrap()
    };
    let requested = record(None);
    let mislabelled = record(Some("shop2"));
    let accepted = record(Some(label.as_str()));
    source
        .app_mut()
        .put_record(&target, &requested, Vec::new())
        .await
        .unwrap();
    let mut reader = w.join(&w.bob, "reader", scopes()).await;
    reader.receive(None).await.unwrap();
    assert_value_accepted(&reader, &target, &requested).await;

    // Over the record the reader has seen, the other label's acceptance is refused and its
    // writer shown, and the record keeps what the reader trusts.
    inject_raw_value(&w.bob, "writer", &mut writer, &target, &mislabelled).await;
    reader.receive(None).await.unwrap();
    let key = reader.app().record_key(&target).unwrap();
    let held = reader.app().shared_record(&key).await.unwrap().unwrap();
    assert!(
        held.flagged,
        "another label's acceptance was taken: {held:?}"
    );
    assert_eq!(held.content.value(), Some(requested.as_slice()));
    assert_eq!(
        reader.app().record_seen(&key).await.unwrap().as_deref(),
        Some(requested.as_slice())
    );

    inject_raw_value(&w.bob, "writer", &mut writer, &target, &accepted).await;
    reader.receive(None).await.unwrap();
    assert_value_accepted(&reader, &target, &accepted).await;
    assert_local_write_refused(&w, &w.bob, &mut source, &target, &mislabelled).await;
}

/// A payment without a request from alice's wallet to bob's shop, taken by both: the world,
/// the wallet, the shop, the payer's and the payee's record targets, and their values.
async fn unrequested_records() -> (
    World,
    Paykit,
    Paykit,
    RecordTarget,
    RecordTarget,
    Vec<u8>,
    Vec<u8>,
) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id()],
        crate::common::list_version(1, 1),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet
        .pay_without_request(
            paykit_sdk::UnrequestedPayment::new(w.bob_id(), crate::common::btc("0.0015"))
                .with_options(
                    PayOptions::default()
                        .with_endpoint(crate::common::endpoint("btc-lightning-bolt12")),
                ),
        )
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    shop.receive(None).await.unwrap();
    let payer_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayerActivity.name(),
            Collection::PayerActivity.fixed_policy(),
        ),
        &natural_key::payer_payment_record(&w.alice_id(), &attempt_id),
    );
    let payer_value = record_bytes(&wallet, &payer_target).await;
    let sale = shop.payee_activity().await.unwrap()[0].record;
    let held = shop.app().shared_record(&sale).await.unwrap().unwrap();
    let payee_value = held.content.value().unwrap().to_vec();
    let record = paykit_lib::records::ActivityRecord::read(
        &payee_value,
        &w.bob_id(),
        paykit_lib::records::ActivitySide::Payee,
    )
    .unwrap();
    let paykit_lib::Body::PaymentProof(proof) = record.proof.as_ref().unwrap().body() else {
        panic!("the payee's record holds no proof");
    };
    let settlement = w
        .rail
        .settlement_id(&proof.payment_endpoint_identifier, &proof.proof)
        .unwrap();
    let payee_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayeeActivity.name(),
            Collection::PayeeActivity.fixed_policy(),
        ),
        &natural_key::payee_payment_record(&proof.payment_endpoint_identifier, &settlement),
    );
    assert_eq!(shop.app().record_key(&payee_target).unwrap(), sale);
    (
        w,
        wallet,
        shop,
        payer_target,
        payee_target,
        payer_value,
        payee_value,
    )
}

#[tokio::test]
async fn test_protected_unrequested_record_without_its_key_member_refused() {
    let (w, mut wallet, mut shop, payer_target, payee_target, payer_value, payee_value) =
        unrequested_records().await;
    // A payer's record of a payment without a request that names no `attempt_id`, and a
    // payee's that holds no proof: neither names its key (Paykit wire 5.3).
    let payer_bare = paykit_lib::records::ActivityRecord::new(
        paykit_lib::records::ActivitySide::Payer,
        w.bob_id(),
    )
    .to_json()
    .unwrap();
    let payee_bare = paykit_lib::records::ActivityRecord::new(
        paykit_lib::records::ActivitySide::Payee,
        w.alice_id(),
    )
    .to_json()
    .unwrap();
    let mut payer_writer = w.wallet("writer").await;
    let mut payee_writer = w
        .join(
            &w.bob,
            "writer",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    inject_raw_value(
        &w.alice,
        "writer",
        &mut payer_writer,
        &payer_target,
        &payer_bare,
    )
    .await;
    inject_raw_value(
        &w.bob,
        "writer",
        &mut payee_writer,
        &payee_target,
        &payee_bare,
    )
    .await;
    let mut payer_reader = w.wallet("reader").await;
    let mut payee_reader = w
        .join(
            &w.bob,
            "reader",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    payer_reader.receive(None).await.unwrap();
    payee_reader.receive(None).await.unwrap();
    assert_wrong_key_refused(&payer_reader, &payer_target).await;
    assert_wrong_key_refused(&payee_reader, &payee_target).await;

    // The records' own values are then taken.
    inject_raw_value(
        &w.alice,
        "writer",
        &mut payer_writer,
        &payer_target,
        &payer_value,
    )
    .await;
    inject_raw_value(
        &w.bob,
        "writer",
        &mut payee_writer,
        &payee_target,
        &payee_value,
    )
    .await;
    payer_reader.receive(None).await.unwrap();
    payee_reader.receive(None).await.unwrap();
    assert_value_accepted(&payer_reader, &payer_target, &payer_value).await;
    assert_value_accepted(&payee_reader, &payee_target, &payee_value).await;
    assert_local_write_refused(&w, &w.alice, &mut wallet, &payer_target, &payer_bare).await;
    assert_local_write_refused(&w, &w.bob, &mut shop, &payee_target, &payee_bare).await;
}

#[tokio::test]
async fn test_protected_unrequested_payee_record_of_an_unknown_method_marks_nothing() {
    let (w, wallet, _shop, _, payee_target, _, payee_value) = unrequested_records().await;
    // The same payment's record with a proof whose settlement the payee's rail doesn't read:
    // its key can't be checked (Paykit wire 1.5).
    let mut record = paykit_lib::records::ActivityRecord::read(
        &payee_value,
        &w.bob_id(),
        paykit_lib::records::ActivitySide::Payee,
    )
    .unwrap();
    let mut body = record.proof.as_ref().unwrap().message().body.clone();
    body.insert(
        "proof".into(),
        serde_json::json!({ "type": "x-ledger", "entry": "e1" }),
    );
    let signed = wallet
        .app()
        .sign_message(pubky_dispatch_client::app::OutgoingMessage::new(
            w.bob_id(),
            "paykit.payment_proof",
            body,
        ))
        .unwrap();
    let proof = paykit_lib::records::StoredMessage::new(
        w.alice_id(),
        wallet.app().cert().signed(),
        signed.plaintext().clone(),
        None,
        &w.bob_id(),
    )
    .unwrap();
    record.msg_ids = vec![proof.message().msg_id.clone()];
    record.proof = Some(proof);
    let unknown = record.to_json().unwrap();

    let mut writer = w
        .join(
            &w.bob,
            "writer",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    inject_raw_value(&w.bob, "writer", &mut writer, &payee_target, &unknown).await;
    let mut reader = w
        .join(
            &w.bob,
            "reader",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    reader.receive(None).await.unwrap();
    // It is shown, and marks nothing.
    let key = reader.app().record_key(&payee_target).unwrap();
    let held = reader.app().shared_record(&key).await.unwrap().unwrap();
    assert!(held.authenticated && !held.flagged, "{held:?}");
    assert_eq!(held.content.value(), Some(unknown.as_slice()));
    assert_eq!(reader.app().record_seen(&key).await.unwrap(), None);

    // So the record's own value is taken over it.
    inject_raw_value(&w.bob, "writer", &mut writer, &payee_target, &payee_value).await;
    reader.receive(None).await.unwrap();
    assert_value_accepted(&reader, &payee_target, &payee_value).await;
}

#[tokio::test]
async fn test_protected_records_alarm_on_proved_delete_without_prune_scope() {
    use pubky_dispatch_core::chain::{
        item_hash, ChainEnvelope, ItemType, ProofBody, ProofState, Stub, TransitionProof,
    };
    use pubky_dispatch_core::ops::{BatchRef, OpBody, RecordVersion, SignedOp};
    use pubky_dispatch_core::shared::ApplicationRef;

    /// Transport wrapper that rewrites a deleted `GET /records/{key}` answer to carry a
    /// service-signed proved delete signed by `rogue_op` (whose writer's certificate lacks
    /// `paykit_prune`, violating Dispatch spec 10.3) and re-signs the HTTP response.
    struct UnauthorizedDeleteTransport {
        inner: Arc<dyn Transport>,
        service_secret: [u8; 32],
        identity: [u8; 32],
        record_key: [u8; 32],
        rogue_app_id: [u8; 16],
        rogue_op: SignedOp,
        rogue_cert: pubky_dispatch_core::sig::SignedDoc,
        now_ms: u64,
        armed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Transport for UnauthorizedDeleteTransport {
        fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
            let rewrite = self.armed.load(std::sync::atomic::Ordering::SeqCst)
                && request.method == "GET"
                && request.path_and_query.contains("/records/");
            let service_secret = self.service_secret;
            let identity = self.identity;
            let record_key = self.record_key;
            let rogue_app_id = self.rogue_app_id;
            let rogue_op = self.rogue_op.clone();
            let rogue_cert = self.rogue_cert.clone();
            let now_ms = self.now_ms;
            let req_meta = rewrite.then(|| {
                (
                    request.method.clone(),
                    request.path_and_query.clone(),
                    request.origin.clone(),
                    request.body.clone(),
                    request.headers.clone(),
                )
            });
            Box::pin(async move {
                let mut response = self.inner.send(request).await?;
                if let Some((method, path_and_query, origin, req_body, req_headers)) = req_meta {
                    if response.status == 200 {
                        if let Ok(mut value) =
                            serde_json::from_slice::<serde_json::Value>(&response.body)
                        {
                            let gen = value["generation"].as_u64().unwrap();
                            let ver = value["version"].as_u64().unwrap();
                            let seq = value["seq"].as_u64().unwrap();
                            let op_hash = item_hash(ItemType::Op, &rogue_op.doc_bytes().unwrap());
                            let envelope = ChainEnvelope {
                                chain_version: 1,
                                generation: gen,
                                seq,
                                prev_chain_hash: [0u8; 32],
                                server_time: now_ms,
                                item_type: ItemType::Op,
                                item_hash: op_hash,
                                batch: Some(rogue_op.body().batch),
                            };
                            let stub = Stub::of(&envelope);
                            let object =
                                format!("record:{}", pubky_dispatch_core::enc::b64(&record_key));
                            let revision = ApplicationRef {
                                generation: gen,
                                seq,
                                item_hash: op_hash,
                            };
                            let state = ProofState::Record {
                                version: RecordVersion {
                                    generation: gen,
                                    version: ver,
                                },
                                deleted: true,
                                revision,
                            };
                            let service_key =
                                pubky_dispatch_core::keys::IdentityKey::from_secret(service_secret);
                            let proof = TransitionProof::sign(
                                &service_key,
                                &identity,
                                ProofBody::new(stub, object, &state),
                            )
                            .unwrap();
                            value["writer"] = serde_json::json!(
                                pubky_dispatch_core::enc::zbase32_encode(&rogue_app_id)
                            );
                            value["op"] = serde_json::to_value(rogue_op.signed()).unwrap();
                            value["cert"] = serde_json::to_value(&rogue_cert).unwrap();
                            value["revision"] = serde_json::json!({
                                "generation": gen,
                                "seq": seq,
                                "item_hash": pubky_dispatch_core::enc::b64(&op_hash),
                            });
                            value["proof"] = serde_json::to_value(proof.signed()).unwrap();
                            response.body = serde_json::to_vec(&value).unwrap();
                            let headers = pubky_dispatch_core::http::ReceivedHeaders::of(
                                req_headers
                                    .iter()
                                    .map(|h| (h.name.as_str(), h.value.as_bytes())),
                            );
                            let server_time = response
                                .header(pubky_dispatch_core::http::header::SERVER_TIME)
                                .unwrap()
                                .to_owned();
                            let head = response
                                .header(pubky_dispatch_core::http::header::HEAD)
                                .map(str::to_owned);
                            let sig = pubky_dispatch_core::http::sign_response(
                                &service_key,
                                &pubky_dispatch_core::http::ResponseParts {
                                    status: response.status,
                                    request: pubky_dispatch_core::http::ReceivedRequest {
                                        method: &method,
                                        path_and_query: &path_and_query,
                                        body: pubky_dispatch_core::http::BodyField::read(&req_body),
                                        origin: &origin,
                                        headers: &headers,
                                    },
                                    server_time: &server_time,
                                    head: head.as_deref(),
                                    body: &response.body,
                                },
                            );
                            let sig_b64 = pubky_dispatch_core::enc::b64(&sig);
                            if let Some(header) = response.headers.iter_mut().find(|h| {
                                h.name.eq_ignore_ascii_case(
                                    pubky_dispatch_core::http::header::SERVICE_SIGNATURE,
                                )
                            }) {
                                header.value = sig_b64;
                            }
                        }
                    }
                }
                Ok(response)
            })
        }
    }

    // A proved delete by a writer whose certificate does not grant `paykit_prune` violates
    // Dispatch spec 10.3: the reader raises `Alarm::Rollback` and keeps its verified copy
    // (Paykit spec 6, "A delete is never taken").
    let w = World::new();
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let wallet_id = wallet.app_id();
    let mut shop = w.shop().await;
    let rogue = w.wallet("rogue").await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let natural = natural_key::request_record(&w.bob_id(), &request.request_hash);
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayerActivity.name(),
            Collection::PayerActivity.fixed_policy(),
        ),
        &natural,
    );
    let key = wallet.app().record_key(&target).unwrap();
    let before = wallet.app().shared_record(&key).await.unwrap().unwrap();
    let before_bytes = before
        .content
        .value()
        .expect("verified value before unauthorized delete")
        .to_vec();

    // Sign a delete op with `rogue` (which holds `paykit_pay`, not `paykit_prune`).
    let rogue_keys = w.alice.identity().app_keys("rogue");
    let read_scope = target.collection.policy.read_scope.as_str();
    let collection = wallet.app().collection_id(&target.collection.name);
    let epoch = wallet.app().data_epoch();
    let scope_key = wallet.app().scope_key(epoch, read_scope).unwrap();
    let value_sealed =
        SealedValue::seal(&scope_key, &wallet.identity(), epoch, read_scope, &key, &[]).unwrap();
    let blinded_key = wallet
        .app()
        .naming_key()
        .record_blind(&collection, &natural);
    let rogue_op = SignedOp::sign(
        &rogue_keys,
        OpBody {
            identity: wallet.identity(),
            app_id: Some(rogue.app_id()),
            generation: before.version.generation,
            batch: BatchRef {
                id: [77u8; 16],
                count: 1,
            },
            conditions: Vec::new(),
            kind: OpKind::RecordPut(RecordPut {
                key,
                collection,
                policy: target.collection.policy.clone(),
                expected_version: before.version,
                value_sealed,
                id_inputs: IdInputs { blinded_key },
            }),
        },
    )
    .unwrap();
    // Put a real deleted version on the service so `GET /records/{key}` returns a valid
    // deleted record skeleton, then rewrite its op/writer/proof to attribute it to `rogue`.
    inject_proved_delete(&w.alice, &wallet, &target, &natural, "pruner-tmp").await;
    drop(wallet);

    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut wallet = w
        .load_with_transport(
            &w.alice,
            Arc::clone(&base),
            wallet_id,
            Arc::new(UnauthorizedDeleteTransport {
                inner: Arc::clone(&w.router) as Arc<dyn Transport>,
                service_secret: w.alice.identity().service_secret(),
                identity: w.alice_id(),
                record_key: key,
                rogue_app_id: rogue.app_id(),
                rogue_op,
                rogue_cert: rogue.app().cert().signed().clone(),
                now_ms: w.clock.now_ms(),
                armed,
            }),
        )
        .await;

    let err = wallet
        .app_mut()
        .read_record_fresh(&target)
        .await
        .unwrap_err();
    assert!(
        matches!(err, AppError::Alarm(Alarm::Rollback { .. })),
        "expected rollback alarm for unauthorized delete without paykit_prune, got {err:?}"
    );
    assert!(matches!(wallet.app().alarm(), Some(Alarm::Rollback { .. })));
    let after = wallet.app().shared_record(&key).await.unwrap().unwrap();
    assert_eq!(after.content, RecordContent::Value(before_bytes));
    assert_eq!(after.version, before.version);
}

#[tokio::test]
async fn test_protected_unproved_delete_refused_without_alarm() {
    // An unproved delete returned without a transition proof is refused without raising
    // `Alarm::Rollback`: the verified copy stays intact and the signing writer is flagged
    // (Paykit spec 6, Dispatch spec 8.2, 10.3).
    let w = World::new();
    let base = store();
    let wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    drop(wallet);

    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut wallet = w
        .load_with_transport(
            &w.alice,
            Arc::clone(&base),
            app_id,
            Arc::new(StripProofTransport {
                inner: Arc::clone(&w.router) as Arc<dyn Transport>,
                service_secret: w.alice.identity().service_secret(),
                armed: Arc::clone(&armed),
            }),
        )
        .await;
    wallet.receive(None).await.unwrap();
    let natural = natural_key::request_record(&w.bob_id(), &request.request_hash);
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayerActivity.name(),
            Collection::PayerActivity.fixed_policy(),
        ),
        &natural,
    );
    let key = wallet.app().record_key(&target).unwrap();
    let before = wallet.app().shared_record(&key).await.unwrap().unwrap();

    inject_proved_delete(&w.alice, &wallet, &target, &natural, "pruner-unproved").await;
    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let read = wallet.app_mut().read_record_fresh(&target).await.unwrap();
    assert!(
        matches!(
            read,
            RecordRead::Kept {
                reason: KeptReason::Refused,
                ..
            }
        ),
        "unproved delete should be refused while keeping the verified copy: {read:?}"
    );
    assert_eq!(wallet.app().alarm(), None);
    assert_eq!(wallet.app().flagged_writes().await.unwrap().len(), 1);
    let after = wallet.app().shared_record(&key).await.unwrap().unwrap();
    assert_eq!(after.content, before.content);
}

#[tokio::test]
async fn test_protected_continuity_unverified_holds_list_on_intake_without_loss() {
    use pubky_dispatch_client::app::AppEvent;
    use pubky_dispatch_client::testing::Retention;

    // Broken chain continuity (`AppEvent::ContinuityUnverified`) with NO recorded provider
    // loss breaks history continuity: an incoming list at an absent `payment_lists` key is
    // held on intake rather than created at `{0, 0}`, stays held across reload (backed by
    // the client's durable `chain.gap`, even if the host received through `app_mut`), and is
    // released once reconciliation ends and history is continuous again (Paykit spec 6,
    // "Continuous history" and "Missing history"; Dispatch spec 8.3). While the gap is
    // active, `recovery_members()` returns `Ok(None)` and `confirm_not_paid_before_loss`
    // returns a non-retryable `HeldForUser` refusal rather than a retryable `NotNow`.
    let w = World::new();
    let disk = store();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new()
                .pay()
                .contacts()
                .manage_contacts()
                .recovery()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            Arc::clone(&disk),
        )
        .await;
    let wallet_id = wallet.app_id();
    let mut phone = w
        .join(
            &w.alice,
            "phone",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
        )
        .await;
    let mut shop = w.shop().await;
    // Configure chain retention to checkpoint behind 3 items after the cursor hold window
    // (`at_head: false`, Dispatch spec 8.3).
    w.alice.dispatch().set_retention(Some(Retention {
        checkpoint_behind: 3,
        ..Retention::default()
    }));
    // Give both apps a verified feed position > 0 before the gap.
    let _ = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();

    // Advance the chain on `phone`, move past the 30-day cursor-hold window, and write once
    // more so the service signs a checkpoint and drops stubs past `wallet`'s cursor.
    for n in 1..=5u8 {
        phone.app_mut().deny(&[n; 32]).await.unwrap();
    }
    phone.receive(None).await.unwrap();
    w.clock
        .advance_ms(31 * pubky_dispatch_core::records::DAY_MS);
    phone.app_mut().deny(&[6u8; 32]).await.unwrap();

    // Receive directly through `app_mut()` so no Paykit-side marker write runs: the Dispatch
    // client itself durably commits `chain.gap` alongside the checkpoint.
    let mut saw_gap = false;
    for _ in 0..4 {
        let report = wallet.app_mut().receive(None).await.unwrap();
        if report
            .events
            .iter()
            .any(|e| matches!(e, AppEvent::ContinuityUnverified { .. }))
        {
            saw_gap = true;
        }
    }
    assert!(saw_gap, "expected AppEvent::ContinuityUnverified");
    assert_eq!(wallet.app().own_identity().body().recovery_from, None);
    assert!(wallet.app().chain_gap());
    assert!(wallet.app().reconcile_mode());

    // Under a chain gap with no real provider loss, `recovery_members()` returns `Ok(None)`
    // (not `HeldForUser`) and `confirm_not_paid_before_loss` returns a non-retryable
    // `HeldForUser` refusal (not `NotNow(ReadAgain)`).
    assert!(wallet.recovery_members().await.unwrap().is_none());
    let dummy_loss: paykit_sdk::LossBoundary = serde_json::from_value(serde_json::json!({
        "generation": 1,
        "declared_at_ms": 1,
        "uncertain_until_ms": 1,
    }))
    .unwrap();
    let statement_err = wallet
        .confirm_not_paid_before_loss(&[9u8; 32], &dummy_loss, UserConfirmed::new())
        .await
        .unwrap_err();
    assert!(
        matches!(
            statement_err.refusal(),
            Some(Refusal::HeldForUser(HeldForUserReason::Unresolved(_)))
        ),
        "expected non-retryable HeldForUser under chain gap, got {statement_err:?}"
    );

    // While the chain gap is active, deliver a fresh Private Payment List from Bob at an
    // absent `payment_lists` key: `list_effect` holds it on intake rather than creating `{0, 0}`.
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id()],
        paykit_lib::ListVersion::new(1, 1).unwrap(),
    )
    .await;
    wallet.receive(None).await.unwrap();
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.fixed_policy(),
        ),
        &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    let key = wallet.app().record_key(&target).unwrap();
    assert!(wallet.app().shared_record(&key).await.unwrap().is_none());
    assert_eq!(wallet.held_lists().await.unwrap().len(), 1);

    // Reloading preserves the Dispatch client's durable `chain.gap` and keeps the list held.
    drop(wallet);
    let mut reloaded = w
        .load_on_clock(&w.alice, Arc::clone(&disk), wallet_id, Arc::clone(&w.clock))
        .await;
    assert!(reloaded.app().chain_gap());
    reloaded.receive(None).await.unwrap();
    assert!(reloaded.app().shared_record(&key).await.unwrap().is_none());
    assert_eq!(reloaded.held_lists().await.unwrap().len(), 1);

    // Finishing reconciliation clears `chain.gap`, but the list held *during* the unproved gap
    // stays held until the user explicitly confirms it (`confirm_held_list`) or a newer list
    // arrives on a continuous history (Paykit spec 6, "Missing history").
    reloaded.reconcile().await.unwrap();
    reloaded.end_reconcile(UserConfirmed::new()).await.unwrap();
    assert!(!reloaded.app().chain_gap());
    assert!(!reloaded.app().reconcile_mode());
    reloaded.receive(None).await.unwrap();
    reloaded.receive(None).await.unwrap();
    assert!(
        reloaded.app().shared_record(&key).await.unwrap().is_none(),
        "list held during an unproved chain gap must not auto-create at {{0, 0}} on end_reconcile"
    );
    let held = reloaded.held_lists().await.unwrap();
    assert_eq!(held.len(), 1);

    // Explicit user confirmation via `confirm_held_list` places the held list at `{0, 0}` and
    // clears the hold.
    reloaded
        .confirm_held_list(&held[0], UserConfirmed::new())
        .await
        .unwrap();
    let placed = reloaded.app().shared_record(&key).await.unwrap();
    assert!(
        placed.as_ref().is_some_and(|r| r.content.value().is_some()),
        "expected confirmed held list to be placed, got {placed:?}"
    );
    assert!(reloaded.held_lists().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_protected_first_creation_at_zero_for_new_app_and_old_backup_on_continuous_history() {
    // On a continuous history, both a newly joined app and a restore from an earlier backup
    // accept `{0, 0}` creations of `payer_activity`, `payee_activity`, and `payment_lists`
    // (Paykit spec 6, "First creation").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let wallet_backup = wallet.backup().await.unwrap();
    let mut shop = w.shop().await;
    let shop_backup = shop.backup().await.unwrap();

    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id()],
        paykit_lib::ListVersion::new(1, 1).unwrap(),
    )
    .await;
    wallet.receive(None).await.unwrap();

    let payer_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayerActivity.name(),
            Collection::PayerActivity.fixed_policy(),
        ),
        &natural_key::request_record(&w.bob_id(), &request.request_hash),
    );
    let list_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.fixed_policy(),
        ),
        &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    let payee_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayeeActivity.name(),
            Collection::PayeeActivity.fixed_policy(),
        ),
        &natural_key::request_record(&w.bob_id(), &request.request_hash),
    );
    let payer_key = wallet.app().record_key(&payer_target).unwrap();
    let list_key = wallet.app().record_key(&list_target).unwrap();
    let payee_key = shop.app().record_key(&payee_target).unwrap();
    assert_eq!(w.record_writes(&w.alice, &payer_key), 1);
    assert_eq!(w.record_writes(&w.alice, &list_key), 1);
    assert_eq!(w.record_writes(&w.bob, &payee_key), 1);

    // Newly joined apps on both sides take the `{0, 0}` creations.
    let mut new_wallet = w.wallet("tablet").await;
    crate::common::finish_listing(&mut new_wallet).await;
    assert_eq!(new_wallet.requests().await.unwrap().len(), 1);
    assert!(new_wallet
        .app()
        .shared_record(&list_key)
        .await
        .unwrap()
        .is_some_and(|r| r.content.value().is_some()));

    let mut new_shop = w
        .join(
            &w.bob,
            "second-shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    crate::common::finish_listing(&mut new_shop).await;
    assert_eq!(new_shop.payee_activity().await.unwrap().len(), 1);

    // Restores from backups taken before the `{0, 0}` creations take them cleanly too.
    drop(wallet);
    let mut restored_wallet = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &wallet_backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored_wallet).await;
    assert_eq!(restored_wallet.requests().await.unwrap().len(), 1);
    assert!(restored_wallet
        .app()
        .shared_record(&list_key)
        .await
        .unwrap()
        .is_some_and(|r| r.content.value().is_some()));

    drop(shop);
    let mut restored_shop = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &shop_backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut restored_shop).await;
    assert_eq!(restored_shop.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_protected_held_list_not_created_at_zero_when_history_is_not_continuous() {
    // After a declared provider loss, history is not continuous for lists signed at or before
    // `uncertain_until_ms + CLOCK_TOLERANCE_MS`: a held list whose key is absent stays held
    // rather than creating at `{0, 0}` (Paykit spec 6, "Continuous history" and "Missing
    // history"). A list signed strictly after that window creates cleanly at `{0, 0}`.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;

    // Hold the first list by refusing its initial write.
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id()],
        paykit_lib::ListVersion::new(1, 1).unwrap(),
    )
    .await;
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.held_lists().await.unwrap().len(), 1);

    // Declare provider loss on Alice's Dispatch, opening generation 2 with no records.
    let next_origin = "https://next-alice.dispatch.test";
    let next = ScriptedDispatch::recovering(
        w.alice.identity().key(),
        [44; 32],
        Arc::clone(&w.clock),
        2,
        1,
    )
    .unwrap();
    let doc = w
        .alice
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = Inbox::new(next_origin, next.service_key());
            body.recovery_from = Some(1);
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    w.router.remove("https://alice.dispatch.test");
    w.router.add_dispatch(next_origin, &next);
    let uncertain_until_ms = crate::provider_loss::follow_loss(&mut wallet).await;

    // The held list was signed before `uncertain_until_ms + CLOCK_TOLERANCE_MS`, so it stays
    // held and creates nothing at `{0, 0}`.
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.fixed_policy(),
        ),
        &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    let key = wallet.app().record_key(&target).unwrap();
    assert!(wallet.app().shared_record(&key).await.unwrap().is_none());
    assert_eq!(wallet.held_lists().await.unwrap().len(), 1);

    // Advance strictly past `uncertain_until_ms + CLOCK_TOLERANCE_MS` and deliver a newer
    // list signed there: history is continuous for it, so it creates cleanly at `{0, 0}` and
    // clears the hold.
    let target_now = uncertain_until_ms + CLOCK_TOLERANCE_MS + 60_000;
    let now = w.clock.now_ms();
    if target_now > now {
        w.clock.advance_ms(target_now - now);
    }
    let body = paykit_lib::bodies::PrivatePaymentList {
        version: paykit_lib::ListVersion::new(1, 2).unwrap(),
        payment_endpoints: std::collections::BTreeMap::from([(
            crate::common::endpoint("btc-lightning-bolt12"),
            paykit_lib::bodies::ListEndpoint {
                payload: PaymentEndpointPayload::new("lno1afterloss").unwrap(),
                single_use: false,
            },
        )]),
        expires_at: w.clock.now_ms() + 30 * pubky_dispatch_core::records::DAY_MS,
    }
    .to_body()
    .unwrap();
    let signed = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.private_payment_list",
        Vec::new(),
        body,
    );
    next.send_plaintext(w.bob_id(), shop.app().cert(), &signed, &[wallet.app_id()])
        .unwrap();
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let held = wallet.app().shared_record(&key).await.unwrap();
    assert!(
        held.as_ref()
            .is_some_and(|r| r.content.value().is_some() && r.version.generation == 2),
        "expected {{0, 0}} creation in generation 2 once past residual loss window, got {held:?}"
    );
    assert!(wallet.held_lists().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_wire_privacy_no_paykit_collection_names_on_the_wire() {
    // Across full Paykit flows touching all 10 Paykit collections, no Paykit collection name
    // ever appears in any HTTP request path, query string, or body sent to a Dispatch, and
    // every `collection` query parameter and signed record op carries an opaque 32-byte ID
    // (Paykit spec 6, Dispatch spec 13.3).
    let w = World::new();
    let (transport, recorded) =
        RecordingTransport::new(Arc::clone(&w.router) as Arc<dyn Transport>);
    let transport: Arc<dyn Transport> = Arc::new(transport);

    let join_recorded = |signer: &TestSigner, name: &str, scopes: RequestedScopes| {
        let mut env = w.env(signer, store());
        env.transport = Arc::clone(&transport);
        let req = w.approve(signer, name, &scopes);
        let rail = Arc::clone(&w.rail) as Arc<dyn Rail>;
        let timer = w.timer();
        async move {
            let mut app = Paykit::join(env, PaykitConfig::default(), req, rail, timer)
                .await
                .unwrap();
            app.receive(None).await.unwrap();
            app
        }
    };

    let mut wallet = join_recorded(
        &w.alice,
        "wallet",
        AppScopes::new()
            .pay()
            .manage_contacts()
            .allowance_execute()
            .build()
            .unwrap(),
    )
    .await;
    let mut recovery = join_recorded(
        &w.alice,
        "recovery",
        AppScopes::new().recovery().build().unwrap(),
    )
    .await;
    let mut shop = join_recorded(
        &w.bob,
        "shop",
        AppScopes::new()
            .request()
            .manage_contacts()
            .allowance()
            .build()
            .unwrap(),
    )
    .await;
    let label = Label::parse("shop1").unwrap();
    let mut labelled_shop = join_recorded(
        &w.bob,
        "labelled-shop",
        AppScopes::new().request_label(&label).build().unwrap(),
    )
    .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    labelled_shop.app_mut().invite(&w.alice_id()).await.unwrap();

    // 1. Plain request -> pay -> confirm -> receipt (`payer_activity`, `payee_activity`,
    // `settlements`).
    let req = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(matches!(
        wallet
            .pay_request(&req, PayOptions::default())
            .await
            .outcome
            .unwrap(),
        PayOutcome::Paid { .. }
    ));
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
    wallet.receive(None).await.unwrap();

    // 2. Labelled request -> pay -> confirm (`payee_activity` labelled, `settlements`).
    let labelled_req = request_from(
        &mut labelled_shop,
        w.alice_id(),
        draft("2", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    assert!(matches!(
        wallet
            .pay_request(&labelled_req, PayOptions::default())
            .await
            .outcome
            .unwrap(),
        PayOutcome::Paid { .. }
    ));
    labelled_shop.receive(None).await.unwrap();
    let labelled_sale = labelled_shop.payee_activity().await.unwrap()[0].record;
    assert!(labelled_shop
        .confirm_payment(&labelled_sale)
        .await
        .unwrap()
        .is_some());
    wallet.receive(None).await.unwrap();

    // 3. Private payment list publication (`private_list_publications`, `payment_lists`).
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        crate::common::endpoint("btc-lightning-bolt12"),
        PaymentEndpointPayload::new("lno1wireprivacy").unwrap(),
    );
    shop.set_list_endpoints(endpoints).await.unwrap();
    shop.publish_list_to(w.alice_id()).await.unwrap();
    wallet.receive(None).await.unwrap();

    // 4. Allowance proposal -> acceptance -> execution (`allowance_proposals`, `allowances`,
    // `allowance_ledgers`).
    w.rail.set_history_payer(wallet.identity());
    let terms = AllowanceTerms {
        asset: Asset::new("btc").unwrap(),
        per_payment_amount: None,
        period_limits: Vec::new(),
        lifetime_amount_limit: Some(Decimal::new("100").unwrap()),
        active_from: None,
        expires_at: None,
        allowed_payment_endpoint_identifiers: None,
    };
    wallet
        .propose_executable_allowance(w.bob_id(), terms, UserConfirmed::new())
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    let shop_views = shop.allowances().await.unwrap();
    assert_eq!(shop_views.len(), 1);
    shop.accept_allowance(&shop_views[0].record).await.unwrap();
    wallet.receive(None).await.unwrap();
    let active = wallet.allowances().await.unwrap();
    assert_eq!(active.len(), 1);
    wallet
        .resume_allowance_executor(&active[0].record)
        .await
        .unwrap();
    let allowance_req = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(matches!(
        wallet
            .pay_under_allowance(&allowance_req, &active[0].record)
            .await
            .outcome
            .unwrap(),
        PayOutcome::Paid { .. }
    ));

    // 5. Block + unblock (`block_floor`).
    let carol = [99u8; 32];
    wallet.block(&carol).await.unwrap();
    wallet.unblock(&carol).await.unwrap();

    // 6. Recovery upload record (`recovery_uploads`).
    let recovery_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::RecoveryUploads.name(),
            Collection::RecoveryUploads.fixed_policy(),
        ),
        b"wire-privacy-upload",
    );
    recovery
        .app_mut()
        .put_record(&recovery_target, b"{}", Vec::new())
        .await
        .unwrap();

    // Build the full set of expected opaque collection IDs for both identities.
    let mut expected_ids: BTreeSet<[u8; 32]> = BTreeSet::new();
    for (id, naming) in [
        (w.alice_id(), wallet.app().naming_key()),
        (w.bob_id(), shop.app().naming_key()),
    ] {
        for name in ALL_COLLECTION_NAMES {
            expected_ids.insert(pubky_dispatch_core::ident::collection_id(&id, naming, name));
        }
    }

    let calls = recorded.lock().unwrap();
    let mut saw_ops_record_write = 0usize;
    let mut saw_collection_list = 0usize;
    for (method, path_and_query, body) in calls.iter() {
        for forbidden in ALL_COLLECTION_NAMES
            .iter()
            .chain(BARE_COLLECTION_SUFFIXES.iter())
            .copied()
        {
            assert!(
                !path_and_query.contains(forbidden),
                "collection name {forbidden:?} leaked in {method} {path_and_query}"
            );
            assert!(
                !body
                    .windows(forbidden.len())
                    .any(|window| window == forbidden.as_bytes()),
                "collection name {forbidden:?} leaked in body of {method} {path_and_query}"
            );
        }
        if let Some(query) = path_and_query.split_once('?').map(|(_, q)| q) {
            for pair in query.split('&') {
                if let Some(raw) = pair.strip_prefix("collection=") {
                    let decoded = pubky_dispatch_core::enc::unb64(raw)
                        .expect("collection query param must be base64url");
                    let id: [u8; 32] = decoded
                        .try_into()
                        .expect("collection query param must be 32-byte opaque ID");
                    assert!(
                        expected_ids.contains(&id),
                        "unexpected opaque collection ID in {path_and_query}"
                    );
                    saw_collection_list += 1;
                }
            }
        }
        if method == "POST" && path_and_query.ends_with("/ops") {
            let parsed = pubky_dispatch_core::ops::OpsRequest::parse(body).unwrap();
            for entry in parsed.entries {
                let pubky_dispatch_core::ops::Entry::Signed(doc) = entry else {
                    continue;
                };
                let raw_doc = pubky_dispatch_core::enc::unb64(&doc.body).unwrap();
                let op_json: serde_json::Value = serde_json::from_slice(&raw_doc).unwrap();
                assert_no_collection_name_in_json(&op_json);
                if op_json.get("op").and_then(|v| v.as_str()) == Some("record.put") {
                    let raw = op_json["collection"]
                        .as_str()
                        .expect("record op carries collection ID");
                    let decoded = pubky_dispatch_core::enc::unb64(raw)
                        .expect("record op collection must be base64url");
                    let id: [u8; 32] = decoded
                        .try_into()
                        .expect("record op collection must be 32-byte opaque ID");
                    assert!(
                        expected_ids.contains(&id),
                        "unexpected opaque collection ID in record.put"
                    );
                    saw_ops_record_write += 1;
                }
            }
        }
    }
    assert!(
        saw_ops_record_write > 0,
        "expected signed record ops on the wire"
    );
    assert!(
        saw_collection_list > 0,
        "expected collection list queries on the wire"
    );
}

/// Recursively verify that no JSON string value or object key equals any Paykit collection name
/// (while allowing scope names such as `"paykit_settlements"` that contain a collection name as
/// a substring).
fn assert_no_collection_name_in_json(value: &serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            assert!(
                !ALL_COLLECTION_NAMES.contains(&s.as_str())
                    && !BARE_COLLECTION_SUFFIXES.contains(&s.as_str()),
                "collection name {s:?} leaked as a JSON string value in signed op"
            );
        }
        serde_json::Value::Array(items) => {
            for item in items {
                assert_no_collection_name_in_json(item);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                assert!(
                    !ALL_COLLECTION_NAMES.contains(&k.as_str())
                        && !BARE_COLLECTION_SUFFIXES.contains(&k.as_str()),
                    "collection name {k:?} leaked as a JSON object key in signed op"
                );
                assert_no_collection_name_in_json(v);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn test_protected_confirm_held_list_places_absent_list_after_loss() {
    // Paykit spec 6, "Missing history": a held list over an absent `payment_lists` key can be
    // explicitly confirmed by the user via `confirm_held_list`, creating the record at `{0, 0}`
    // and clearing the hold.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;

    w.list_to_alice(
        &mut shop,
        &[wallet.app_id()],
        paykit_lib::ListVersion::new(1, 1).unwrap(),
    )
    .await;
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.held_lists().await.unwrap().len(), 1);

    // Declare provider loss so the list predates `uncertain_until_ms` and stays held.
    let next_origin = "https://next-alice-confirm-list.dispatch.test";
    let next = ScriptedDispatch::recovering(
        w.alice.identity().key(),
        [45; 32],
        Arc::clone(&w.clock),
        2,
        1,
    )
    .unwrap();
    let doc = w
        .alice
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = Inbox::new(next_origin, next.service_key());
            body.recovery_from = Some(1);
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    w.router.remove("https://alice.dispatch.test");
    w.router.add_dispatch(next_origin, &next);
    let _ = crate::provider_loss::follow_loss(&mut wallet).await;

    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.fixed_policy(),
        ),
        &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    let key = wallet.app().record_key(&target).unwrap();
    assert!(wallet.app().shared_record(&key).await.unwrap().is_none());
    let held = wallet.held_lists().await.unwrap();
    assert_eq!(held.len(), 1);

    // User confirms the held list: record is created at `{0, 0}` in generation 2 and hold clears.
    wallet
        .confirm_held_list(&held[0], UserConfirmed::new())
        .await
        .unwrap();
    assert!(wallet.held_lists().await.unwrap().is_empty());
    let placed = wallet.app().shared_record(&key).await.unwrap();
    assert!(
        placed
            .as_ref()
            .is_some_and(|r| r.content.value().is_some() && r.version.generation == 2),
        "expected confirmed held list at generation 2, got {placed:?}"
    );
    // Confirming again returns NotFound.
    let again = wallet
        .confirm_held_list(&held[0], UserConfirmed::new())
        .await
        .unwrap_err();
    assert!(
        matches!(again.refusal(), Some(Refusal::NotFound)),
        "expected NotFound after hold cleared, got {again:?}"
    );
}

#[tokio::test]
async fn test_protected_chain_gap_with_real_loss_reports_real_boundary_and_refuses_statement() {
    use pubky_dispatch_client::app::AppEvent;
    use pubky_dispatch_client::testing::Retention;

    // When a wallet holds a real kept provider loss AND later hits an unverified chain gap,
    // `recovery_members()` still reports the REAL declared `LossBoundary` (not a synthetic
    // `{gen, 0, 0}`), and `confirm_not_paid_before_loss` returns a non-retryable `HeldForUser`
    // refusal while the gap is open (never `NotNow(ReadAgain)` or `LossChanged` with `{0, 0}`).
    // Once reconciliation ends, `confirm_not_paid_before_loss` succeeds for that real loss.
    let w = World::new();
    let mut wallet = w
        .join(
            &w.alice,
            "wallet",
            AppScopes::new()
                .pay()
                .contacts()
                .manage_contacts()
                .recovery()
                .build()
                .unwrap(),
        )
        .await;
    let mut phone = w
        .join(
            &w.alice,
            "phone",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
        )
        .await;

    // Declare provider loss on Alice's Dispatch -> generation 2.
    let next_origin = "https://next-alice-gap-loss.dispatch.test";
    let next = ScriptedDispatch::recovering(
        w.alice.identity().key(),
        [46; 32],
        Arc::clone(&w.clock),
        2,
        1,
    )
    .unwrap();
    let doc = w
        .alice
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = Inbox::new(next_origin, next.service_key());
            body.recovery_from = Some(1);
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    w.router.remove("https://alice.dispatch.test");
    w.router.add_dispatch(next_origin, &next);
    let _ = crate::provider_loss::follow_loss(&mut wallet).await;
    let _ = crate::provider_loss::follow_loss(&mut phone).await;

    let before_gap_members = wallet
        .recovery_members()
        .await
        .unwrap()
        .expect("real recovery members before gap");
    let real_loss = before_gap_members.loss;
    assert!(real_loss.declared_at_ms() > 0);
    assert!(real_loss.uncertain_until_ms() >= real_loss.declared_at_ms());

    // Induce a chain gap on `next` while `wallet` is idle for 31 days.
    next.set_retention(Some(Retention {
        checkpoint_behind: 3,
        ..Retention::default()
    }));
    for n in 1..=5u8 {
        phone.app_mut().deny(&[n; 32]).await.unwrap();
    }
    phone.receive(None).await.unwrap();
    w.clock
        .advance_ms(31 * pubky_dispatch_core::records::DAY_MS);
    phone.app_mut().deny(&[6u8; 32]).await.unwrap();

    let mut saw_gap = false;
    for _ in 0..4 {
        let summary = wallet.receive(None).await.unwrap();
        if summary
            .report
            .events
            .iter()
            .any(|e| matches!(e, AppEvent::ContinuityUnverified { .. }))
        {
            saw_gap = true;
        }
    }
    assert!(saw_gap, "expected AppEvent::ContinuityUnverified");
    assert!(wallet.app().chain_gap());

    // `recovery_members()` still reports the REAL loss boundary (not `{gen, 0, 0}`).
    let during_gap = wallet
        .recovery_members()
        .await
        .unwrap()
        .expect("real recovery members during gap");
    assert_eq!(during_gap.loss, real_loss);

    // `confirm_not_paid_before_loss` returns non-retryable `HeldForUser` (not `NotNow` or
    // `LossChanged`).
    let err = wallet
        .confirm_not_paid_before_loss(&[7u8; 32], &real_loss, UserConfirmed::new())
        .await
        .unwrap_err();
    assert!(
        matches!(
            err.refusal(),
            Some(Refusal::HeldForUser(HeldForUserReason::Unresolved(_)))
        ),
        "expected non-retryable HeldForUser during chain gap, got {err:?}"
    );

    // Finishing reconciliation clears `chain_gap` and allows confirming against `real_loss`.
    wallet.reconcile().await.unwrap();
    wallet.end_reconcile(UserConfirmed::new()).await.unwrap();
    assert!(!wallet.app().chain_gap());
    wallet
        .confirm_not_paid_before_loss(&[7u8; 32], &real_loss, UserConfirmed::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn test_protected_onetime_request_within_clock_tolerance_requires_maybe_credited() {
    // Paykit spec 6, "Continuous history" / 7.3: a one-time request whose `created_at` falls
    // in `(uncertain_until_ms, uncertain_until_ms + CLOCK_TOLERANCE_MS)` may have been signed
    // by an own app with a fast clock and credited at the lost service, so crediting a proof
    // settled after `uncertain_until_ms` requires `Refusal::MaybeCredited` confirmation.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut buyer = w.wallet("buyer").await;

    // Declare provider loss on Bob's (shop's) Dispatch -> generation 2.
    let next_origin = "https://next-bob-tolerance.dispatch.test";
    let next =
        ScriptedDispatch::recovering(w.bob.identity().key(), [47; 32], Arc::clone(&w.clock), 2, 1)
            .unwrap();
    let doc = w
        .bob
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = Inbox::new(next_origin, next.service_key());
            body.recovery_from = Some(1);
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    w.router.remove("https://bob.dispatch.test");
    w.router.add_dispatch(next_origin, &next);
    let uncertain_until_ms = crate::provider_loss::follow_loss(&mut shop).await;

    // Position the clock strictly after `uncertain_until_ms`, but inside
    // `uncertain_until_ms + CLOCK_TOLERANCE_MS`.
    let created_ms = uncertain_until_ms + CLOCK_TOLERANCE_MS - 1_000;
    let now = w.clock.now_ms();
    if created_ms > now {
        w.clock.advance_ms(created_ms - now);
    }
    let request = request_from(&mut shop, w.alice_id(), draft("1", created_ms)).await;
    buyer.receive(None).await.unwrap();
    let outcome = buyer
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");

    // Advance past `uncertain_until_ms + CLOCK_TOLERANCE_MS` so the proof settles well after
    // `uncertain_until_ms` (`settlement_uncertain` is false), while the request's `created_at`
    // stays inside `(uncertain_until_ms, uncertain_until_ms + CLOCK_TOLERANCE_MS)`.
    w.clock.advance_ms(60_000);
    shop.receive(None).await.unwrap();
    let sale = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.request_hash == Some(request.request_hash))
        .expect("shop holds payee activity record");
    let err = shop.confirm_payment(&sale.record).await.unwrap_err();
    assert!(
        matches!(err.refusal(), Some(Refusal::MaybeCredited)),
        "expected Refusal::MaybeCredited for one-time request inside CLOCK_TOLERANCE_MS, got {err:?}"
    );
    let receipt = shop
        .confirm_payment_with(
            &sale.record,
            ReceiptDetails::default().with_maybe_credited_confirmed(UserConfirmed::new()),
        )
        .await
        .unwrap();
    assert!(receipt.is_some());
}

#[tokio::test]
async fn test_protected_provider_move_chain_gap_holds_list_in_same_receive() {
    use pubky_dispatch_client::app::AppEvent;
    use pubky_dispatch_client::testing::Retention;

    // When a chain gap is discovered on the old service during an orderly provider move
    // (`TakeOver::ReadAgain`) and the new service's feed delivers a `paykit.private_payment_list`
    // at an absent `payment_lists` key in the SAME `App::receive` call, `list_effect` sees
    // `cx.reconcile_mode() || cx.chain_gap()` immediately and holds the list instead of creating
    // a fresh record at `{0, 0}` (Paykit spec 6, "Missing history").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w
        .join(
            &w.alice,
            "phone",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
        )
        .await;
    let mut shop = w.shop().await;

    // Configure old Dispatch retention so advancing > 30 days triggers `ContinuityUnverified`.
    w.alice.dispatch().set_retention(Some(Retention {
        checkpoint_behind: 3,
        ..Retention::default()
    }));
    let _ = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();

    for n in 1..=5u8 {
        phone.app_mut().deny(&[n; 32]).await.unwrap();
    }
    phone.receive(None).await.unwrap();
    w.clock
        .advance_ms(31 * pubky_dispatch_core::records::DAY_MS);
    phone.app_mut().deny(&[6u8; 32]).await.unwrap();

    // Orderly provider move (NO provider loss: `recovery_from: None`): freeze the old
    // Dispatch, import into the new Dispatch, activate the new generation, and queue Bob's
    // Private Payment List on the new Dispatch before `wallet` runs its receive.
    let next_origin = "https://next-alice-move-gap.dispatch.test";
    let next_secret = [48u8; 32];
    let next_service_key =
        pubky_dispatch_core::keys::IdentityKey::from_secret(next_secret).public();
    let freeze = pubky_dispatch_core::records::Freeze::sign(
        w.alice.identity().key(),
        pubky_dispatch_core::records::FreezeBody {
            identity: w.alice_id(),
            inbox: Inbox::new(next_origin, next_service_key),
            next_generation: 2,
            issued_at: w.clock.now_ms(),
            nonce: [2u8; 16],
        },
    )
    .unwrap();
    w.alice.dispatch().freeze(&freeze).unwrap();
    let next = w.alice.dispatch().import_into_at(next_secret, next_origin);
    let doc = w
        .alice
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = Inbox::new(next_origin, next.service_key());
            body.recovery_from = None;
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    w.router.add_dispatch(next_origin, &next);

    // Queue Bob's Private Payment List on the new Dispatch before `wallet` runs its receive.
    let list_body = paykit_lib::bodies::PrivatePaymentList {
        version: paykit_lib::ListVersion::new(1, 1).unwrap(),
        payment_endpoints: std::collections::BTreeMap::from([(
            crate::common::endpoint("btc-lightning-bolt12"),
            paykit_lib::bodies::ListEndpoint {
                payload: PaymentEndpointPayload::new("lno1movegap").unwrap(),
                single_use: true,
            },
        )]),
        expires_at: w.clock.now_ms() + 30 * pubky_dispatch_core::records::DAY_MS,
    }
    .to_body()
    .unwrap();
    let signed_list = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.private_payment_list",
        Vec::new(),
        list_body,
    );
    next.send_plaintext(
        w.bob_id(),
        shop.app().cert(),
        &signed_list,
        &[wallet.app_id()],
    )
    .unwrap();

    // A single `receive` crosses the checkpoint gap on the old service, follows the freeze
    // move (`TakeOver::ReadAgain`), and delivers the list on the new service; `list_effect`
    // sees `cx.reconcile_mode() || cx.chain_gap()` immediately and holds the list instead of
    // creating `{0, 0}`.
    let mut saw_gap = false;
    for _ in 0..4 {
        let summary = wallet.receive(None).await.unwrap();
        if summary
            .report
            .events
            .iter()
            .any(|e| matches!(e, AppEvent::ContinuityUnverified { .. }))
        {
            saw_gap = true;
        }
    }
    assert!(
        saw_gap,
        "expected AppEvent::ContinuityUnverified during move"
    );
    assert_eq!(wallet.app().own_identity().generation(), 2);
    assert!(wallet.app().chain_gap());
    let target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.fixed_policy(),
        ),
        &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    let key = wallet.app().record_key(&target).unwrap();
    assert!(
        wallet.app().shared_record(&key).await.unwrap().is_none(),
        "list arriving in same receive as provider-move chain gap must not create at {{0, 0}}"
    );
    assert_eq!(wallet.held_lists().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_protected_disappeared_live_records_held_under_missing_history() {
    // Paykit spec 6, "A record that disappears": when a held live `payment_lists` or
    // `payer_activity` record is reported absent by the service with no delete and no covering
    // provider loss, the app keeps its held copy and holds the key under Missing history:
    // - A newer incoming Private Payment List is held rather than written at `{0, 0}` over the
    //   old copy's `used` marks; explicit `confirm_held_list` places it while retaining known
    //   `used` marks.
    // - `pay_request` on the disappeared `payer_activity` record refuses rather than treating
    //   the disappeared record as never written (`Fresh::Missing`).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;

    // 1. Establish a live `payment_lists` record and a live `payer_activity` record.
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id()],
        paykit_lib::ListVersion::new(1, 1).unwrap(),
    )
    .await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();

    let list_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.fixed_policy(),
        ),
        &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    let list_key = wallet.app().record_key(&list_target).unwrap();
    assert!(wallet
        .app()
        .shared_record(&list_key)
        .await
        .unwrap()
        .is_some());

    let act_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayerActivity.name(),
            Collection::PayerActivity.fixed_policy(),
        ),
        &natural_key::request_record(&w.bob_id(), &request.request_hash),
    );
    let act_key = wallet.app().record_key(&act_target).unwrap();
    assert!(wallet
        .app()
        .shared_record(&act_key)
        .await
        .unwrap()
        .is_some());

    // Drop BOTH live records on Alice's Dispatch with NO delete and NO provider loss.
    w.alice.dispatch().drop_record(&list_key).unwrap();
    w.alice.dispatch().drop_record(&act_key).unwrap();

    // Reading the disappeared `payment_lists` key marks it gone in the client while keeping
    // the held copy.
    let read_list = wallet
        .app_mut()
        .read_record_fresh(&list_target)
        .await
        .unwrap();
    assert!(matches!(
        read_list,
        RecordRead::Kept {
            reason: KeptReason::NotFound,
            record: Some(_),
        }
    ));

    // Deliver a newer list from Bob: `list_effect` must hold it rather than rebuilding at
    // `{0, 0}` on top of the disappeared record.
    w.list_to_alice(
        &mut shop,
        &[wallet.app_id()],
        paykit_lib::ListVersion::new(1, 2).unwrap(),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(
        w.alice.dispatch().record(&list_key).is_none(),
        "newer list over a disappeared payment_lists record must not auto-write at {{0, 0}}"
    );
    let held = wallet.held_lists().await.unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].version, paykit_lib::ListVersion::new(1, 2).unwrap());

    // Explicit `confirm_held_list` recreates the record with the confirmed list and clears hold.
    wallet
        .confirm_held_list(&held[0], UserConfirmed::new())
        .await
        .unwrap();
    assert!(wallet.held_lists().await.unwrap().is_empty());
    assert!(w.alice.dispatch().record(&list_key).is_some());

    // Attempting to reject the disappeared `payer_activity` record reads it fresh (`NotFound`
    // while held live) and must refuse as unreadable/conflict rather than `NotFound` (missing).
    let reject_err = wallet.reject_request(&request, None).await.unwrap_err();
    assert!(
        !matches!(reject_err.refusal(), Some(Refusal::NotFound)),
        "disappeared live payer_activity record must not be treated as never-written NotFound: {reject_err:?}"
    );
}

#[tokio::test]
async fn test_protected_post_loss_joined_app_can_pay_onetime_request_by_hand_over_unverified_doubt()
{
    // An app joined AFTER a provider loss sees `recovery_from` on `identity.json` with no
    // local `LossBoundary` (`LossDoubt::Unverified { real: None }`): automatic payment is
    // refused, and manual payment of a one-time request first returns `Refusal::MayBePaid`
    // carrying a confirmable `PaymentDoubt { unverified_history: true, before_loss: None }`
    // that succeeds once confirmed via `with_may_be_paid_confirmed` (Paykit spec 7.3).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let _ = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();

    // Declare provider loss on Alice's Dispatch -> generation 2 (`recovery_from: Some(1)`).
    let next_origin = "https://next-alice-laptop.dispatch.test";
    let next = ScriptedDispatch::recovering(
        w.alice.identity().key(),
        [49; 32],
        Arc::clone(&w.clock),
        2,
        1,
    )
    .unwrap();
    let doc = w
        .alice
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = Inbox::new(next_origin, next.service_key());
            body.recovery_from = Some(1);
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    w.router.remove("https://alice.dispatch.test");
    w.router.add_dispatch(next_origin, &next);
    let _ = crate::provider_loss::follow_loss(&mut wallet).await;

    // Join a brand-new `laptop` AFTER the loss (no local `LossBoundary`, `recovery_from: Some(1)`).
    let join_req = w.approve(&w.alice, "laptop", &AppScopes::new().pay().build().unwrap());
    next.deliver_identity(&w.homeserver.identity_doc(&w.alice_id()).unwrap())
        .unwrap();
    let mut laptop = Paykit::join(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        join_req,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::finish_listing(&mut laptop).await;
    laptop.receive(None).await.unwrap();
    assert!(laptop.app().own_identity().body().recovery_from.is_some());
    assert!(laptop.app().recovery_info().await.unwrap().is_none());

    // Deliver a request to `laptop` in generation 2 so it holds the request record.
    laptop.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut()
        .identity_of(&w.alice_id(), true)
        .await
        .unwrap();
    let request2 = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    laptop.receive(None).await.unwrap();

    // First manual payment returns `Refusal::MayBePaid { doubt: Some(doubt) }` with
    // `unverified_history == true` and `before_loss == None`.
    let err = laptop
        .pay_request(&request2, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = err.refusal()
    else {
        panic!("expected confirmable MayBePaid doubt on post-loss newly joined app, got {err:?}");
    };
    assert!(doubt.unverified_history);
    assert!(doubt.before_loss.is_none());

    // Confirming that exact doubt pays the one-time request by hand.
    let outcome = laptop
        .pay_request(
            &request2,
            PayOptions::default().with_may_be_paid_confirmed((**doubt).clone()),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_protected_disappeared_activity_not_rebuilt_on_incoming_reply_or_receipt() {
    // Paykit spec 6, "A record that disappears": when a live `payee_activity` or
    // `payer_activity` record disappears with no delete and no covering provider loss,
    // receiving a reply or receipt for it must hold the entry rather than rebuilding the
    // record at `{0, 0}` from this app's stale local copy.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;

    // 1. Payee side (`payee_activity` via `place_with`): drop live `payee_activity`, read
    // it fresh so the client marks it `gone`, then deliver Alice's rejection.
    let req1 = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let payee_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayeeActivity.name(),
            Collection::PayeeActivity.fixed_policy(),
        ),
        &natural_key::request_record(&w.bob_id(), &req1.request_hash),
    );
    let payee_key = shop.app().record_key(&payee_target).unwrap();
    assert!(w.bob.dispatch().record(&payee_key).is_some());

    w.bob.dispatch().drop_record(&payee_key).unwrap();
    assert!(matches!(
        shop.app_mut()
            .read_record_fresh(&payee_target)
            .await
            .unwrap(),
        RecordRead::Kept {
            reason: KeptReason::NotFound,
            record: Some(_),
        }
    ));

    wallet.reject_request(&req1, None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(
        w.bob.dispatch().record(&payee_key).is_none(),
        "incoming reply over disappeared payee_activity must not rebuild the record at {{0, 0}}"
    );

    // 2. Payer side (`payer_activity` via `receipt_effect` / `place_with`): establish a
    // paid request, drop live `payer_activity`, read it fresh so the client marks it `gone`,
    // then have Bob send the receipt.
    let req2 = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request(&req2, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    shop.receive(None).await.unwrap();

    let payer_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayerActivity.name(),
            Collection::PayerActivity.fixed_policy(),
        ),
        &natural_key::request_record(&w.bob_id(), &req2.request_hash),
    );
    let payer_key = wallet.app().record_key(&payer_target).unwrap();
    assert!(w.alice.dispatch().record(&payer_key).is_some());

    w.alice.dispatch().drop_record(&payer_key).unwrap();
    assert!(matches!(
        wallet
            .app_mut()
            .read_record_fresh(&payer_target)
            .await
            .unwrap(),
        RecordRead::Kept {
            reason: KeptReason::NotFound,
            record: Some(_),
        }
    ));

    let payee_target2 = RecordTarget::new(
        DispatchCollection::new(
            Collection::PayeeActivity.name(),
            Collection::PayeeActivity.fixed_policy(),
        ),
        &natural_key::request_record(&w.bob_id(), &req2.request_hash),
    );
    let payee_key2 = shop.app().record_key(&payee_target2).unwrap();
    shop.confirm_payment(&payee_key2).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(
        w.alice.dispatch().record(&payer_key).is_none(),
        "incoming receipt over disappeared payer_activity must not rebuild the record at {{0, 0}}"
    );
}

#[tokio::test]
async fn test_protected_unchanged_list_over_disappeared_record_is_not_held() {
    // When a `payment_lists` record has disappeared with no delete and no covering loss,
    // receiving a list no newer than the held copy must not create an unconfirmable hold.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;

    let v11 = paykit_lib::ListVersion::new(1, 1).unwrap();
    w.list_to_alice(&mut shop, &[wallet.app_id()], v11).await;
    wallet.receive(None).await.unwrap();

    let list_target = RecordTarget::new(
        DispatchCollection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.fixed_policy(),
        ),
        &natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    let list_key = wallet.app().record_key(&list_target).unwrap();
    assert!(w.alice.dispatch().record(&list_key).is_some());

    w.alice.dispatch().drop_record(&list_key).unwrap();
    assert!(matches!(
        wallet
            .app_mut()
            .read_record_fresh(&list_target)
            .await
            .unwrap(),
        RecordRead::Kept {
            reason: KeptReason::NotFound,
            record: Some(_),
        }
    ));

    // Deliver the same list version again: nothing changes, so nothing is held and nothing
    // is written to the disappeared record.
    w.list_to_alice(&mut shop, &[wallet.app_id()], v11).await;
    wallet.receive(None).await.unwrap();
    assert!(wallet.held_lists().await.unwrap().is_empty());
    assert!(w.alice.dispatch().record(&list_key).is_none());
}
