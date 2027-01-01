//! What crosses between the host's JavaScript and the wallet. These run under Node, which has
//! promises, timers and a secure random generator, but no durable store: opening one is for a
//! browser.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use paykit_browser::store::WrappingKey;
use paykit_sdk::{
    AttemptId, CandidateId, EndpointSource, PaidFor, PayOptions, PayOutcome, PaymentAmount,
    PaymentEndpointCandidate, PaymentEndpointIdentifier, PaymentEndpointPayload, Rail, RailError,
    RailOutcome, RequestStatus, SettlementAnswer,
};
use pubky_dispatch_client::app::HomeserverReader;
use pubky_dispatch_client::error::TransportError;
use serde_json::{json, Map, Value};
use wasm_bindgen_test::wasm_bindgen_test;

use super::homeserver::MAX_FILE_BYTES;
use super::*;
use crate::driver::Driver;
use crate::feed::FeedEnd;
use crate::input::{self, pubky_id_text};
use crate::method::HostRail;
use crate::test_world::{received, World, BOLT11, PAYLOAD};

/// The value of a JavaScript expression.
fn js(expression: &str) -> JsValue {
    js_sys::eval(&format!("({expression})")).unwrap()
}

/// A payment method, with `members` in place of its own.
fn method(members: &str) -> JsValue {
    js(&format!(
        r#"{{
        declaration: {{
            idempotent: true,
            history: true,
            historySurvivesRestore: false,
            longestCompletionMs: 86400000,
            paymentTimeToleranceMs: 7200000,
        }},
        endpoints: [{{ identifier: "{BOLT11}", fractionDigits: 11, statesPayer: false }}],
        selectEndpoints: (candidates) => ({{ payable: candidates.map((c) => c.id), undecided: [] }}),
        transfer: (identifier, payload, amount) => amount,
        settlementId: () => null,
        pay: () => ({{ status: "Pending" }}),
        payment: () => null,
        verify: () => null,
        ...{members}
    }}"#
    ))
}

fn rail(members: &str) -> HostRail {
    host_rail(&method(members)).unwrap()
}

/// The member a payment method is refused for.
fn refused_field(members: &str) -> &'static str {
    match host_rail(&method(members)) {
        Err(WalletError::InvalidInput { field }) => field,
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("{members} is taken"),
    }
}

fn amount(value: &str) -> PaymentAmount {
    input::amount("btc", value, "amount").unwrap()
}

fn bolt11() -> (PaymentEndpointIdentifier, PaymentEndpointPayload) {
    (
        PaymentEndpointIdentifier::new(BOLT11).unwrap(),
        PaymentEndpointPayload::new(PAYLOAD).unwrap(),
    )
}

/// No text a host threw is shown.
fn assert_no_host_text(shown: impl std::fmt::Debug) {
    let shown = format!("{shown:?}");
    assert!(!shown.contains("secret"), "{shown}");
}

/// What the host's `get` gives for a function body.
async fn read(get: &str, limit_ms: Option<u64>) -> Result<Option<Vec<u8>>, TransportError> {
    let homeserver = JsHomeserver::new(&js(&format!("{{ get: {get} }}"))).unwrap();
    let file = homeserver.get([7; 32], "/pub/file".into(), limit_ms).await;
    assert_no_host_text(&file);
    file
}

#[wasm_bindgen_test]
async fn test_host_homeserver_gives_a_file_or_null() {
    for get in [
        "() => new Uint8Array([1, 2])",
        "async () => new Uint8Array([1, 2])",
    ] {
        assert_eq!(read(get, None).await, Ok(Some(vec![1, 2])));
    }
    assert_eq!(read("() => null", None).await, Ok(None));
    assert_eq!(read("async () => null", None).await, Ok(None));
}

#[wasm_bindgen_test]
async fn test_host_homeserver_answer_of_another_form_is_no_absent_file() {
    for get in [
        "() => undefined",
        "async () => {}",
        "() => 'secret'",
        "() => [1]",
        "() => false",
    ] {
        let file = read(get, None).await;
        assert!(matches!(file, Err(TransportError::Other(_))), "{file:?}");
    }
}

#[wasm_bindgen_test]
async fn test_host_homeserver_file_over_the_limit_is_refused() {
    // The size the docs of `JsHomeserver` give the host.
    assert_eq!(MAX_FILE_BYTES, 524_288);
    let file = read("() => new Uint8Array(524288)", None).await;
    assert_eq!(file.unwrap().unwrap().len(), 524_288);
    for get in [
        "() => new Uint8Array(524289)",
        "async () => new Uint8Array(524289)",
    ] {
        let file = read(get, None).await;
        assert_eq!(file, Err(TransportError::TooLarge(MAX_FILE_BYTES)));
    }
}

#[wasm_bindgen_test]
async fn test_host_homeserver_error_is_known_by_its_code_alone() {
    let thrown = |error: &str| {
        [
            format!("() => {{ throw {error}; }}"),
            format!("async () => {{ throw {error}; }}"),
        ]
    };
    let coded = |code: &str| format!("Object.assign(new Error('secret'), {{ code: '{code}' }})");
    for get in thrown(&coded("Timeout")) {
        assert_eq!(read(&get, None).await, Err(TransportError::Timeout));
    }
    for get in thrown(&coded("TooLarge")) {
        let file = read(&get, None).await;
        assert_eq!(file, Err(TransportError::TooLarge(MAX_FILE_BYTES)));
    }
    for get in thrown(&coded("Refused")) {
        let file = read(&get, None).await;
        assert!(matches!(file, Err(TransportError::Refused(_))), "{file:?}");
    }
    for error in [&coded("secret"), "new Error('secret')", "'secret'", "null"] {
        for get in thrown(error) {
            let file = read(&get, None).await;
            assert!(matches!(file, Err(TransportError::Connect(_))), "{file:?}");
        }
    }
}

#[wasm_bindgen_test]
async fn test_host_homeserver_read_ends_at_its_limit() {
    let file = read("() => new Promise(() => {})", Some(20)).await;
    assert_eq!(file, Err(TransportError::Timeout));
}

#[wasm_bindgen_test]
async fn test_host_homeserver_is_given_the_file_and_a_limit_of_ten_seconds() {
    let identity = pubky_id_text(&[7; 32]);
    for (limit_ms, given) in [(None, 10_000), (Some(60_000), 10_000), (Some(500), 500)] {
        let get = format!(
            "function (identity, path, limitMs) {{
                const asked = identity === '{identity}' && path === '/pub/file'
                    && limitMs === {given} && typeof this.get === 'function';
                return new Uint8Array([asked ? 1 : 0]);
            }}"
        );
        assert_eq!(read(&get, limit_ms).await, Ok(Some(vec![1])));
    }
    let missing = JsHomeserver::new(&js("{ get: 1 }"));
    assert!(matches!(
        missing.err(),
        Some(WalletError::InvalidInput { field: "get" })
    ));
}

#[wasm_bindgen_test]
fn test_host_wrapping_key_has_no_default() {
    let origin = wrapping_key(&js("'origin'"));
    assert!(matches!(origin, Ok(WrappingKey::Origin)));
    for choice in ["undefined", "null", "'host'", "''", "{}", "true"] {
        let refused = wrapping_key(&js(choice)).err();
        let field = "wrappingKey";
        assert!(
            matches!(&refused, Some(WalletError::InvalidInput { field: f }) if *f == field),
            "{choice}: {refused:?}"
        );
    }
}

#[wasm_bindgen_test]
async fn test_host_wrapping_key_of_the_host_is_taken() {
    let key = js("crypto.subtle.generateKey(
        { name: 'AES-KW', length: 256 }, false, ['wrapKey', 'unwrapKey'])");
    let key = JsFuture::from(Promise::resolve(&key)).await.unwrap();
    assert!(matches!(wrapping_key(&key), Ok(WrappingKey::Host(_))));
}

#[wasm_bindgen_test]
fn test_host_app_publishes_no_record() {
    assert!(!config().app.publishes_record);
}

#[wasm_bindgen_test]
fn test_host_method_declares_what_the_host_gave() {
    let declared = rail("{}").declaration();
    assert!(declared.idempotent && declared.history);
    assert!(!declared.history_survives_restore);
    assert_eq!(declared.longest_completion_ms, 86_400_000);
    assert_eq!(declared.payment_time_tolerance_ms, 7_200_000);
    assert_eq!(declared.idempotency_retention_ms, None);
    assert_eq!(declared.history_retention_ms, None);
    let declared = rail(
        "{ declaration: {
            idempotent: false, history: false, historySurvivesRestore: true,
            longestCompletionMs: 1, paymentTimeToleranceMs: 0,
            idempotencyRetentionMs: 2, historyRetentionMs: 3,
        } }",
    )
    .declaration();
    assert!(!declared.idempotent && !declared.history && declared.history_survives_restore);
    assert_eq!(declared.idempotency_retention_ms, Some(2));
    assert_eq!(declared.history_retention_ms, Some(3));
}

#[wasm_bindgen_test]
fn test_host_method_lacking_a_member_is_refused() {
    let declaration = |members: &str| {
        format!(
            "{{ declaration: {{ idempotent: true, history: true, historySurvivesRestore: true,
                longestCompletionMs: 1, paymentTimeToleranceMs: 1, ...{members} }} }}"
        )
    };
    for (members, field) in [
        ("{ idempotent: undefined }", "idempotent"),
        ("{ history: 1 }", "history"),
        ("{ historySurvivesRestore: null }", "historySurvivesRestore"),
        ("{ longestCompletionMs: -1 }", "longestCompletionMs"),
        ("{ paymentTimeToleranceMs: null }", "paymentTimeToleranceMs"),
        ("{ historyRetentionMs: 1.5 }", "historyRetentionMs"),
        ("{ idempotencyRetentionMs: '1' }", "idempotencyRetentionMs"),
    ] {
        assert_eq!(refused_field(&declaration(members)), field);
    }
    let endpoint = |members: &str| {
        format!("{{ endpoints: [{{ identifier: 'a', statesPayer: false, ...{members} }}] }}")
    };
    for (members, field) in [
        ("{ identifier: 'private' }", "identifier"),
        ("{ identifier: 1 }", "identifier"),
        ("{ fractionDigits: 19 }", "fractionDigits"),
        ("{ fractionDigits: 4294967296 }", "fractionDigits"),
        ("{ statesPayer: undefined }", "statesPayer"),
        // A method that can tell who paid has to say so.
        ("{ statesPayer: true }", "paidBy"),
    ] {
        assert_eq!(refused_field(&endpoint(members)), field);
    }
    for name in [
        "declaration",
        "endpoints",
        "selectEndpoints",
        "transfer",
        "settlementId",
        "pay",
        "payment",
        "verify",
    ] {
        assert_eq!(refused_field(&format!("{{ {name}: undefined }}")), name);
    }
}

fn candidates() -> Vec<PaymentEndpointCandidate> {
    let (endpoint, payload) = bolt11();
    [EndpointSource::Request, EndpointSource::Public]
        .into_iter()
        .enumerate()
        .map(|(id, source)| {
            PaymentEndpointCandidate::new(
                CandidateId::new(id as u32),
                endpoint.clone(),
                payload.clone(),
                source,
                PaidFor::Request,
            )
        })
        .collect()
}

#[wasm_bindgen_test]
fn test_host_method_selects_among_the_candidates() {
    let rail = rail(&format!(
        "{{ selectEndpoints: (candidates, requested) => {{
            const [first, second] = candidates;
            const given = first.identifier === '{BOLT11}' && first.payload === '{PAYLOAD}'
                && first.source === 'Request' && second.source === 'Public'
                && first.paidFor === 'Request'
                && requested.asset === 'btc' && requested.value === '0.001';
            return {{ payable: given ? [second.id] : [], undecided: [first.id] }};
        }} }}"
    ));
    let selection = rail.select_endpoints(&candidates(), Some(&amount("0.001")));
    let selection = selection.unwrap();
    assert_eq!(selection.payable, [CandidateId::new(1)]);
    assert_eq!(selection.undecided.len(), 1);
    assert_eq!(selection.undecided[0].id, CandidateId::new(0));
    assert!(matches!(
        selection.undecided[0].error,
        RailError::Unavailable(_)
    ));
}

#[wasm_bindgen_test]
fn test_host_method_selection_it_cannot_read_is_invalid() {
    for answer in [
        "undefined",
        "null",
        "{ payable: [0] }",
        "{ payable: ['secret'], undecided: [] }",
        "{ payable: [-1], undecided: [] }",
        // It has to answer at once.
        "Promise.resolve({ payable: [0], undecided: [] })",
    ] {
        let rail = rail(&format!("{{ selectEndpoints: () => ({answer}) }}"));
        let selection = rail.select_endpoints(&candidates(), None);
        assert!(
            matches!(selection, Err(RailError::InvalidSelection(_))),
            "{answer}"
        );
    }
    let throws = rail("{ selectEndpoints: () => { throw new Error('secret'); } }");
    let selection = throws.select_endpoints(&candidates(), None).err();
    assert_no_host_text(&selection);
    assert!(matches!(selection, Some(RailError::Unavailable(_))));
}

#[wasm_bindgen_test]
fn test_host_method_transfer_is_an_amount_or_unknown() {
    let (endpoint, payload) = bolt11();
    let transfer = |body: &str| {
        let rail = rail(&format!(
            "{{ transfer: (identifier, payload, amount) => {body} }}"
        ));
        let transfer = rail.transfer(&endpoint, &payload, &amount("0.001"));
        transfer.amount
    };
    assert_eq!(transfer("amount"), Some(amount("0.001")));
    assert_eq!(
        transfer("({ asset: amount.asset, value: '0.002' })"),
        Some(amount("0.002"))
    );
    for body in [
        "null",
        "undefined",
        "({ asset: 'btc', value: 0.001 })",
        "Promise.resolve(amount)",
        "{ throw new Error(); }",
    ] {
        assert_eq!(transfer(body), None, "{body}");
    }
}

#[wasm_bindgen_test]
fn test_host_method_settlement_is_told_apart_from_an_unknown_one() {
    let (endpoint, _) = bolt11();
    let proof = Map::from_iter([("n".to_owned(), json!(u64::MAX))]);
    let settlement = |body: &str| {
        let rail = rail(&format!(
            "{{ settlementId: (identifier, proofJson) => {body} }}"
        ));
        rail.settlement_answer(&endpoint, &proof)
    };
    // The proof comes as text, with every digit.
    let named = settlement("proofJson === '{\"n\":18446744073709551615}' ? 'AQI' : null");
    assert!(named == SettlementAnswer::Named(vec![1, 2]));
    assert!(settlement("null") == SettlementAnswer::NoSettlement);
    for body in ["undefined", "1", "'secret!'", "{ throw new Error(); }"] {
        assert!(settlement(body) == SettlementAnswer::NotNow, "{body}");
    }
}

/// What the method's history gives for a function body.
async fn history(body: &str) -> Result<Option<RailOutcome>, RailError> {
    let attempt = AttemptId::from_bytes([1; 16]);
    let rail = rail(&format!("{{ payment: {body} }}"));
    let listed = rail.payment(attempt).await;
    assert_no_host_text(&listed);
    listed
}

#[wasm_bindgen_test]
async fn test_host_method_history_gives_an_outcome_or_null() {
    let id = AttemptId::from_bytes([1; 16]).to_text();
    let asked = format!("async (id) => id === '{id}' ? null : undefined");
    assert_eq!(history(&asked).await, Ok(None));
    let pending = history("() => ({ status: 'Pending' })").await;
    assert_eq!(pending, Ok(Some(RailOutcome::Pending)));
    let failed = history("async () => ({ status: 'Failed' })").await;
    assert_eq!(failed, Ok(Some(RailOutcome::Failed)));
    for (time, paid_at_ms) in [
        ("1767225600000", Some(1_767_225_600_000)),
        ("undefined", None),
        // The payment was made whatever its time.
        ("-1", None),
    ] {
        let body = format!(
            "() => ({{ status: 'Paid', proofJson: '{{\"n\":18446744073709551615}}', paidAtMs: {time} }})"
        );
        let Ok(Some(RailOutcome::Paid(paid))) = history(&body).await else {
            panic!("{time}");
        };
        assert_eq!(Value::Object(paid.proof), json!({ "n": u64::MAX }));
        assert_eq!(paid.paid_at_ms, paid_at_ms);
    }
}

#[wasm_bindgen_test]
async fn test_host_method_answer_it_cannot_read_is_never_no_payment() {
    for body in [
        "() => undefined",
        "async () => {}",
        "() => ({})",
        "() => ({ status: 'paid' })",
        "() => ({ status: 'Paid' })",
        "() => ({ status: 'Paid', proofJson: 'secret' })",
        "() => ({ status: 'Paid', proofJson: '[]' })",
        "() => false",
        "() => { throw new Error('secret'); }",
        "async () => { throw Object.assign(new Error('secret'), { code: 'secret' }); }",
        "() => { throw null; }",
    ] {
        let listed = history(body).await;
        assert!(
            matches!(listed, Err(RailError::Unavailable(_))),
            "{body}: {listed:?}"
        );
    }
}

#[wasm_bindgen_test]
async fn test_host_method_error_codes() {
    let thrown = |code: &str| format!("async () => {{ throw {{ code: '{code}' }}; }}");
    let refused = history(&thrown("NotSubmitted")).await;
    assert!(matches!(refused, Err(RailError::Refused(_))), "{refused:?}");
    let invalid = history(&thrown("InvalidSelection")).await;
    assert!(
        matches!(invalid, Err(RailError::InvalidSelection(_))),
        "{invalid:?}"
    );
    let unknown = history(&thrown("notsubmitted")).await;
    assert!(
        matches!(unknown, Err(RailError::Unavailable(_))),
        "{unknown:?}"
    );
}

/// A wallet of the SDK on a payment method, with a request to pay.
async fn payer(members: &str) -> (World, Driver) {
    let rail = Arc::new(rail(members));
    let (world, wallet) = World::new(Arc::clone(&rail) as Arc<_>, Arc::new(WorkerRuntime)).await;
    (world, Driver::start(wallet, rail))
}

async fn pay(world: &World, driver: &Driver) -> PayOutcome {
    let request = world.request;
    let paid = driver.pay(
        move |wallet| {
            Box::pin(async move {
                let paid = wallet.pay_request(&request, PayOptions::default()).await;
                Ok(paid.outcome?)
            })
        },
        |wallet, attempt, _| {
            Box::pin(async move { wallet.payment_outcome(&attempt).await.ok().flatten() })
        },
    );
    paid.await.unwrap()
}

#[wasm_bindgen_test]
async fn test_host_method_pays_a_request_of_the_sdk() {
    let (world, driver) = payer(
        "{ pay: async (payment) => {
            globalThis.givenPayment = payment;
            return { status: 'Paid', proofJson: '{\"preimage\":\"00\"}', paidAtMs: 1767225600000 };
        } }",
    )
    .await;
    let outcome = pay(&world, &driver).await;
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    let request = world.request;
    let status = driver.read(move |wallet| {
        Box::pin(async move { Ok((wallet.identity(), wallet.request(&request).await?.status)) })
    });
    let (payer, status) = status.await.unwrap();
    assert_eq!(status, RequestStatus::Paid);

    let given = js("JSON.stringify(globalThis.givenPayment)");
    let given: Value = serde_json::from_str(&given.as_string().unwrap()).unwrap();
    assert_eq!(
        given,
        json!({
            "payer": pubky_id_text(&payer),
            "payee": pubky_id_text(&request.payee),
            "identifier": BOLT11,
            "payload": PAYLOAD,
            "amount": { "asset": "btc", "value": "0.001" },
            "attemptId": attempt_id.to_text(),
            "paymentReference": "order-1",
            "userStarted": true,
            "allowanceRecordKey": null,
        })
    );
}

#[wasm_bindgen_test]
async fn test_host_method_throwing_from_pay_leaves_the_payment_open() {
    let (world, driver) = payer("{ pay: () => { throw new Error('secret'); } }").await;
    let outcome = pay(&world, &driver).await;
    assert_no_host_text(&outcome);
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
}

#[wasm_bindgen_test]
async fn test_host_worker_sends_a_message_with_no_further_call() {
    let rail = Arc::new(rail("{}"));
    let (mut world, mut wallet) =
        World::new(Arc::clone(&rail) as Arc<_>, Arc::new(WorkerRuntime)).await;
    wallet.send_apart(true);
    let driver = Driver::start(wallet, rail);
    let request = world.request;
    let call = driver.call(move |wallet| {
        Box::pin(async move { Ok(wallet.reject_request(&request, None).await?) })
    });
    call.await.unwrap();
    for _ in 0..100 {
        WorkerRuntime.sleep(1).await;
        if received(&mut world.shop).await == ["paykit.payment_request_rejection"] {
            return;
        }
    }
    panic!("nothing was sent");
}

#[wasm_bindgen_test]
async fn test_host_monotonic_clock_goes_on_while_the_wall_clock_is_set_back() {
    let mut last = WorkerRuntime.monotonic_ms();
    js("globalThis.wallClock = Date.now");
    js("Date.now = () => 0");
    let begun = last;
    for _ in 0..5 {
        WorkerRuntime.sleep(2).await;
        let now = WorkerRuntime.monotonic_ms();
        assert!(now > last, "{now} after {last}");
        last = now;
    }
    js("Date.now = globalThis.wallClock");
    // Each sleep is two milliseconds, and a reading drops less than one.
    assert!(last - begun >= 9, "{begun} to {last}");
}

#[wasm_bindgen_test]
async fn test_host_worker_follows_the_feed_until_it_is_stopped() {
    let (_world, driver) = payer("{}").await;
    let reads = Arc::new(AtomicUsize::new(0));
    let read = Arc::clone(&reads);
    // The Dispatch ends every wait at once, so the loop is in a pause by then.
    let followed = driver.follow_feed(WorkerRuntime.sleep(50), move |given| {
        read.fetch_add(usize::from(given.is_ok()), Ordering::SeqCst);
        async { true }
    });
    assert_eq!(followed.await.unwrap(), FeedEnd::Stopped);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

#[wasm_bindgen_test]
async fn test_host_wallet_call_from_inside_a_callback_is_refused() {
    use std::cell::RefCell;
    use std::rc::Rc;
    use wasm_bindgen::closure::Closure;

    let (_world, driver) = payer("{}").await;
    let driver = Rc::new(driver);
    let answers = Rc::new(RefCell::new(Vec::new()));
    let again = {
        let (driver, answers) = (Rc::clone(&driver), Rc::clone(&answers));
        Closure::<dyn Fn()>::new(move || {
            let call = driver.call(|_| Box::pin(async { Ok(()) }));
            let answers = Rc::clone(&answers);
            wasm_bindgen_futures::spawn_local(async move {
                let answer = call.await;
                answers.borrow_mut().push(answer.is_ok());
            });
        })
    };
    // Before the callback returns, and from what it goes on with later.
    let calls = js("(again) => ({ get: async () => {
        again();
        await new Promise((resolve) => setTimeout(resolve, 1));
        again();
        await new Promise((resolve) => setTimeout(resolve, 1));
        return null;
    } })");
    let calls: Function = calls.dyn_into().unwrap();
    let homeserver = calls.call1(&JsValue::NULL, again.as_ref()).unwrap();
    let homeserver = JsHomeserver::new(&homeserver).unwrap();
    assert_eq!(homeserver.get([7; 32], "/".into(), None).await, Ok(None));
    driver.close().await.unwrap();
    assert_eq!(*answers.borrow(), [false, true]);
}
