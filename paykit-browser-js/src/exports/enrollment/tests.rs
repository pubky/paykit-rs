//! An enrollment from its begin to a wallet, for a user at the scripted Dispatch. Node has no
//! durable store: the exported functions are called up to its opening, and what they do with an
//! open store on one in memory.

use js_sys::{Array, Function, Reflect};
use paykit_sdk::{Rail, RequestedScopes};
use pubky_dispatch_client::store::MemoryStore;
use pubky_dispatch_client::testing::TestSigner;
use pubky_dispatch_client::transport::{Request, TimeoutClass, TransportError};
use serde_json::{json, Value};
use wasm_bindgen::JsCast;
use wasm_bindgen_test::wasm_bindgen_test;

use super::*;
use crate::exports::tests::{refused, resolved, run, told};
use crate::host::tests::{js, method, rail};
use crate::input::{bytes_text, pubky_id_text};
use crate::runtime::in_callback;
use crate::test_world::{approve, newcomer};

const SCOPES: &str = "{ pay: true, manageContacts: true }";

fn scopes() -> RequestedScopes {
    AppScopes::new().pay().manage_contacts().build().unwrap()
}

fn text(text: &str) -> JsValue {
    JsValue::from_str(text)
}

fn reference() -> JsValue {
    text(&bytes_text(&[1; 16]))
}

/// A sign-in request, with `members` in place of its own.
fn sign_in(capabilities: &str, members: &str) -> JsValue {
    js(&format!(
        "{{ clientId: 'wallet.example', clientKey: '{}', secret: '{}',
            capabilities: '{capabilities}', ...{members} }}",
        bytes_text(&[7; 32]),
        bytes_text(&[8; 32]),
    ))
}

/// A page with a store in memory, and the user's signer.
struct Page {
    store: Arc<dyn StateStore>,
    user: TestSigner,
}

impl Page {
    fn new() -> Self {
        Self {
            store: Arc::new(MemoryStore::new()),
            user: newcomer(),
        }
    }

    fn store(&self) -> Opening<Arc<dyn StateStore>> {
        let store = Arc::clone(&self.store);
        Ok(Box::pin(async { Ok(store) }))
    }

    fn host(&self) -> Opening<WalletHost> {
        let mut env = self.user.env(Arc::clone(&self.store));
        let own_dispatch = OwnDispatch::before(&mut env);
        let host = WalletHost {
            store: Arc::clone(&self.store),
            env,
            rail: Arc::new(rail("{}")),
            own_dispatch,
        };
        Ok(Box::pin(async { Ok(host) }))
    }

    /// Begin and prepare. Returns the App ID, and the claim of the user's signer.
    async fn approved(&self) -> (JsValue, JsValue) {
        let begun = told(begin(self.store(), &reference(), &js(SCOPES))).await;
        let capabilities = begun["capabilities"].as_str().unwrap();
        let auth = sign_in(capabilities, "{}");
        let prepared = prepare(self.store(), &reference(), &auth, &js(SCOPES));
        let prepared = told(prepared).await;
        assert_eq!(prepared["appId"], begun["appId"]);
        let signed = prepared["signedRequest"].as_str().unwrap();
        let signed = input::bytes(signed, "signedRequest").unwrap();
        let auth = auth_request_of(&auth).unwrap();
        let claim = approve(&self.user, &auth, &signed, &scopes());
        let app_id = begun["appId"].as_str().unwrap();
        (text(app_id), text(&bytes_text(&claim)))
    }

    fn identity(&self) -> JsValue {
        text(&pubky_id_text(&self.user.identity().public()))
    }
}

#[wasm_bindgen_test]
async fn test_exports_enrollment_ends_in_a_wallet_that_opens_again() {
    let page = Page::new();
    let (app_id, claim) = page.approved().await;
    let accepted = accept(page.store(), &reference(), &page.identity(), &claim);
    assert!(resolved(accepted).await.is_undefined());

    let completed = complete(page.host(), &reference());
    let receive = "const report = await w.receive(); await w.close(); return report.stopped;";
    let wallet = resolved(completed).await;
    assert_eq!(run(&wallet, receive).await, json!(false));
    let wallet = resolved(open(page.host(), &app_id)).await;
    assert_eq!(run(&wallet, receive).await, json!(false));
}

#[wasm_bindgen_test]
async fn test_exports_enrollment_refusals_reject_with_their_case() {
    let page = Page::new();
    let unavailable = [
        prepare(
            page.store(),
            &reference(),
            &sign_in("/pub/a/:rw", "{}"),
            &js(SCOPES),
        ),
        accept(page.store(), &reference(), &page.identity(), &text("AA")),
        complete(page.host(), &reference()),
    ];
    for call in unavailable {
        assert_eq!(refused(call).await["kind"], "EnrollmentUnavailable");
    }
    let unknown = open(page.host(), &text(&bytes_text(&[9; 16])));
    assert_eq!(refused(unknown).await["kind"], "NotJoined");
    let none = begin(page.store(), &reference(), &js("{}"));
    assert_eq!(field(refused(none).await), "scopes");

    // A sign-in the app's request can't carry.
    let begun = told(begin(page.store(), &reference(), &js(SCOPES))).await;
    let capabilities = begun["capabilities"].as_str().unwrap();
    for (members, name) in [
        ("{ clientId: '' }", "authRequest"),
        ("{ capabilities: '/pub/a/:rw' }", "capabilities"),
    ] {
        let auth = sign_in(capabilities, members);
        let call = prepare(page.store(), &reference(), &auth, &js(SCOPES));
        assert_eq!(field(refused(call).await), name);
    }
}

/// The field an argument was refused for.
fn field(error: Value) -> String {
    assert_eq!(error["kind"], "InvalidInput", "{error}");
    assert!(!error.to_string().contains("hidden"), "{error}");
    error["field"].as_str().unwrap().to_owned()
}

#[wasm_bindgen_test]
async fn test_exports_enrollment_names_the_argument_it_refuses() {
    let page = Page::new();
    let (reference, scopes) = (reference(), js(SCOPES));
    for wrong in ["undefined", "null", "1", "{}", "'hidden'", "'AA'"] {
        let wrong = js(wrong);
        let auth = sign_in("/pub/a/:rw", "{}");
        for call in [
            begin(page.store(), &wrong, &scopes),
            prepare(page.store(), &wrong, &auth, &scopes),
            accept(page.store(), &wrong, &page.identity(), &text("AA")),
            complete(page.host(), &wrong),
        ] {
            assert_eq!(field(refused(call).await), "reference");
        }
        let call = accept(page.store(), &reference, &wrong, &text("AA"));
        assert_eq!(field(refused(call).await), "identity");
        let call = open(page.host(), &wrong);
        assert_eq!(field(refused(call).await), "appId");
    }
    for wrong in ["undefined", "1", "'not base64url'", "new Uint8Array(1)"] {
        let call = accept(page.store(), &reference, &page.identity(), &js(wrong));
        assert_eq!(field(refused(call).await), "claim");
    }
    // The last three have no JSON.
    for wrong in [
        "null",
        "{ hidden: true }",
        "[true]",
        "undefined",
        "() => 1",
        "{ pay: 1n }",
    ] {
        let wrong = js(wrong);
        let call = begin(page.store(), &reference, &wrong);
        assert_eq!(field(refused(call).await), "scopes");
        let auth = sign_in("/pub/a/:rw", "{}");
        let call = prepare(page.store(), &reference, &auth, &wrong);
        assert_eq!(field(refused(call).await), "scopes");
    }
    let secret = |length| format!("{{ secret: '{}' }}", bytes_text(&vec![8; length]));
    for (members, name) in [
        ("{ clientId: 1 }", "clientId"),
        ("{ clientKey: undefined }", "clientKey"),
        ("{ clientKey: 'hidden' }", "clientKey"),
        ("{ capabilities: null }", "capabilities"),
        ("{ secret: undefined }", "secret"),
        ("{ secret: 'hidden' }", "secret"),
        // One byte short, and one too many.
        (&secret(31), "secret"),
        (&secret(33), "secret"),
    ] {
        let auth = sign_in("/pub/a/:rw", members);
        let call = prepare(page.store(), &reference, &auth, &scopes);
        assert_eq!(field(refused(call).await), name);
    }
    for none in ["undefined", "null"] {
        let call = prepare(page.store(), &reference, &js(none), &scopes);
        assert_eq!(field(refused(call).await), "secret");
    }
}

/// What a wallet needs of the host, with `members` in place of its own.
fn host(members: &str) -> JsValue {
    let host = js(&format!(
        "{{ storeName: 'wallet', wrappingKey: 'origin', homeserver: {{ get: () => null }},
            ...{members} }}"
    ));
    if !Reflect::has(&host, &"paymentMethod".into()).unwrap() {
        Reflect::set(&host, &"paymentMethod".into(), &method("{}")).unwrap();
    }
    host
}

/// Call the function that JavaScript finds under `name`.
fn call(name: &str, arguments: &[JsValue]) -> Promise {
    let function = Reflect::get(&wasm_bindgen::exports(), &name.into()).unwrap();
    let function: Function = function
        .dyn_into()
        .unwrap_or_else(|_| panic!("no function is exported as {name}"));
    let promise = function.apply(&JsValue::UNDEFINED, &Array::from_iter(arguments));
    promise.unwrap().dyn_into().unwrap()
}

/// The JavaScript name of each exported function, and good arguments for it after its `host`, each
/// with the field that another value there is refused for. Those that open a wallet are last.
fn functions() -> [(&'static str, Vec<(JsValue, &'static str)>); 5] {
    let reference = || (reference(), "reference");
    let scopes = || (js(SCOPES), "scopes");
    let identity = text(&pubky_id_text(&newcomer().identity().public()));
    let auth = sign_in("/pub/a/:rw", "{}");
    let app_id = text(&bytes_text(&[9; 16]));
    [
        ("beginEnrollment", vec![reference(), scopes()]),
        (
            "prepareEnrollment",
            vec![reference(), (auth, "secret"), scopes()],
        ),
        (
            "acceptApproval",
            vec![reference(), (identity, "identity"), (text("AA"), "claim")],
        ),
        ("completeEnrollment", vec![reference()]),
        ("openWallet", vec![(app_id, "appId")]),
    ]
}

/// The promise of each of [`functions`] on `host`.
fn exported(host: &JsValue) -> [Promise; 5] {
    functions().map(|(name, arguments)| {
        let arguments = arguments.into_iter().map(|(argument, _)| argument);
        let arguments: Vec<_> = [host.clone()].into_iter().chain(arguments).collect();
        call(name, &arguments)
    })
}

#[wasm_bindgen_test]
async fn test_exports_enrollment_functions_have_their_names_and_arguments() {
    for (name, arguments) in functions() {
        for (at, (_, refused_field)) in arguments.iter().enumerate() {
            let mut given: Vec<_> = arguments.iter().map(|(good, _)| good.clone()).collect();
            given[at] = js("7");
            given.insert(0, host("{}"));
            let error = refused(call(name, &given)).await;
            assert_eq!(field(error), *refused_field, "{name}");
        }
    }
}

#[wasm_bindgen_test]
fn test_exports_enrollment_reads_the_whole_sign_in() {
    let auth = auth_request_of(&sign_in("/pub/a/:rw", "{}")).unwrap();
    assert_eq!(auth.client_id, "wallet.example");
    assert_eq!((auth.client_key, auth.secret), ([7; 32], [8; 32]));
    assert_eq!(auth.caps, "/pub/a/:rw");
}

#[wasm_bindgen_test]
async fn test_exports_enrollment_opens_the_store_the_host_named() {
    for ports in ["undefined", "null", "[]", "[8443, 65535]"] {
        for call in exported(&host(&format!("{{ extraPorts: {ports} }}"))) {
            let error = refused(call).await;
            assert_eq!(error["kind"], "Storage", "{error}");
        }
    }
    for call in exported(&host("{ storeName: '../hidden' }")) {
        assert_eq!(field(refused(call).await), "storeName");
    }
}

#[wasm_bindgen_test]
async fn test_exports_enrollment_opens_the_store_with_the_key_of_the_host() {
    // The store takes only an AES-GCM key, and says so before it opens anything.
    let key = js("crypto.subtle.generateKey(
        { name: 'AES-KW', length: 256 }, false, ['wrapKey', 'unwrapKey'])");
    let key = resolved(key.unchecked_into()).await;
    let host = host("{}");
    Reflect::set(&host, &"wrappingKey".into(), &key).unwrap();
    for call in exported(&host) {
        assert_eq!(field(refused(call).await), "wrappingKey");
    }
}

#[wasm_bindgen_test]
async fn test_exports_enrollment_wallet_runs_on_what_the_host_gave() {
    let page = Page::new();
    let host = host("{ homeserver: { get: () => new Uint8Array([1, 2]) } }");
    let method = method(
        "{ declaration: {
            idempotent: true, history: true, historySurvivesRestore: false,
            longestCompletionMs: 1234, paymentTimeToleranceMs: 0,
        } }",
    );
    Reflect::set(&host, &"paymentMethod".into(), &method).unwrap();
    let given = wallet_host(page.store(), &host).unwrap().await.unwrap();
    assert!(Arc::ptr_eq(&given.store, &page.store));
    assert!(Arc::ptr_eq(given.env.store.store(), &page.store));
    assert_eq!(given.rail.declaration().longest_completion_ms, 1234);
    let transport = Arc::as_ptr(&given.env.transport).cast::<()>();
    assert_eq!(transport, Arc::as_ptr(&given.own_dispatch).cast());
    let file = given.env.homeserver.get([7; 32], "/pub/file".into(), None);
    assert_eq!(file.await, Ok(Some(vec![1, 2])));
}

/// Send a request to `origin` from a wallet whose host gave `extra_ports`. Returns the URLs that
/// `fetch` was called with, joined by `,`, and the error.
async fn fetched(extra_ports: &str, origin: &str) -> (String, Option<TransportError>) {
    let host = host(&format!("{{ extraPorts: {extra_ports} }}"));
    let opening = wallet_host(Page::new().store(), &host);
    let transport = opening.unwrap().await.unwrap().env.transport;
    let request = Request {
        method: "GET".into(),
        origin: origin.into(),
        path_and_query: "/v1/time".into(),
        headers: Vec::new(),
        body: Vec::new(),
        timeout: TimeoutClass::Ordinary,
    };
    // A panic runs no destructor here. So nothing is asserted before `fetch` is the real one again.
    let restore = js("(() => {
        const real = globalThis.fetch;
        const asked = [];
        globalThis.fetch = async (request) => {
            asked.push(request.url);
            return new Response('');
        };
        return () => {
            globalThis.fetch = real;
            return asked.join();
        };
    })()");
    let sent = transport.send(request).await;
    let asked = restore
        .unchecked_ref::<Function>()
        .call0(&JsValue::UNDEFINED);
    (asked.unwrap().as_string().unwrap(), sent.err())
}

#[wasm_bindgen_test]
async fn test_exports_enrollment_wallet_sends_only_to_the_ports_of_the_host() {
    let reached = fetched("[8443]", "https://dispatch.example:8443").await;
    let url = "https://dispatch.example:8443/v1/time";
    assert_eq!(reached, (url.to_owned(), None));
    for (extra_ports, port) in [("[8443]", 9443), ("[]", 8443), ("null", 8443)] {
        let origin = format!("https://dispatch.example:{port}");
        let (asked, error) = fetched(extra_ports, &origin).await;
        assert_eq!(asked, "", "{extra_ports}");
        assert!(
            matches!(error, Some(TransportError::Refused(_))),
            "{error:?}"
        );
    }
}

#[wasm_bindgen_test]
async fn test_exports_enrollment_names_the_host_member_it_refuses() {
    for (members, name) in [
        ("{ storeName: undefined }", "storeName"),
        ("{ wrappingKey: undefined }", "wrappingKey"),
        ("{ wrappingKey: 'hidden' }", "wrappingKey"),
    ] {
        for call in exported(&host(members)) {
            assert_eq!(field(refused(call).await), name);
        }
    }
    for none in ["undefined", "null", "'hidden'"] {
        for call in exported(&js(none)) {
            assert_eq!(field(refused(call).await), "storeName");
        }
    }
    for (members, name) in [
        ("{ homeserver: undefined }", "homeserver"),
        ("{ homeserver: {} }", "get"),
        ("{ paymentMethod: null }", "paymentMethod"),
        ("{ paymentMethod: {} }", "declaration"),
        ("{ extraPorts: 8443 }", "extraPorts"),
        ("{ extraPorts: ['8443'] }", "extraPorts"),
        ("{ extraPorts: [443, 65536] }", "extraPorts"),
        ("{ extraPorts: [8443, 0] }", "extraPorts"),
    ] {
        let [begin, prepare, accept, complete, open] = exported(&host(members));
        for call in [complete, open] {
            assert_eq!(field(refused(call).await), name);
        }
        // An enrollment needs only the store before its end.
        for call in [begin, prepare, accept] {
            assert_eq!(refused(call).await["kind"], "Storage");
        }
    }
}

#[wasm_bindgen_test]
async fn test_exports_enrollment_from_inside_a_callback_is_refused() {
    for call in in_callback(|| exported(&host("{}"))) {
        assert_eq!(refused(call).await["kind"], "Reentrant");
    }
}
