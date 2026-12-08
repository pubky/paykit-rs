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
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitConfig, PaykitError, Rail, RequestedScopes,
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

use crate::common::{draft, request_from, store, World};

/// All ten Paykit collection names that must never appear on the Dispatch wire
/// (Paykit spec 6, Dispatch spec 13.3).
const ALL_COLLECTION_NAMES: [&str; 10] = [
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

/// Assert that local delete is refused with `Usage` and a proved delete raises
/// `Alarm::Rollback` while keeping the last verified copy intact (Paykit spec 6).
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

    // On the running wallet, `receive` sees the proved delete on the feed, raises the rollback
    // alarm, and keeps the last verified copy instead of replacing it with `Deleted`.
    let err = wallet.receive(None).await.unwrap_err();
    assert!(
        matches!(
            err,
            PaykitError::Client(AppError::Alarm(Alarm::Rollback { .. }))
        ),
        "expected rollback alarm for {}, got {err:?}",
        target.collection.name
    );
    assert!(matches!(wallet.app().alarm(), Some(Alarm::Rollback { .. })));
    let after = wallet.app().shared_record(&key).await.unwrap().unwrap();
    assert_eq!(after.content, RecordContent::Value(before_bytes));
    assert_eq!(after.version, before.version);
}

#[tokio::test]
async fn test_protected_records_refuse_local_delete_and_alarm_on_proved_delete() {
    // Protected collections (`payer_activity`, `payee_activity` plain and labelled, and
    // `payment_lists`) refuse local delete and raise `Alarm::Rollback` while keeping the
    // verified copy on any proved delete (Paykit spec 6, Paykit wire 5.1).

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

#[tokio::test]
async fn test_protected_unproved_delete_ignored_without_alarm_or_flag() {
    // An unproved delete returned without a transition proof is ignored without raising an
    // alarm, flagging a writer, or replacing the verified copy (Paykit spec 6, Dispatch spec 8.2).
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
    assert!(wallet.app().flagged_writes().await.unwrap().is_empty());
    let after = wallet.app().shared_record(&key).await.unwrap().unwrap();
    assert_eq!(after.content, before.content);
    assert_eq!(after.version, before.version);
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
        for forbidden in ALL_COLLECTION_NAMES {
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
                !ALL_COLLECTION_NAMES.contains(&s.as_str()),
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
                    !ALL_COLLECTION_NAMES.contains(&k.as_str()),
                    "collection name {k:?} leaked as a JSON object key in signed op"
                );
                assert_no_collection_name_in_json(v);
            }
        }
        _ => {}
    }
}
