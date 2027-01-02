//! The calls of a wallet at the scripted Dispatch, made by JavaScript.

use js_sys::Reflect;
use paykit_sdk::{
    payload_hash, AppScopes, PaykitConfig, PaykitError, PaymentDoubt, PaymentEndpointPayload,
    Timer, MAX_OPEN_REQUESTS_PER_SENDER,
};
use pubky_dispatch_client::store::MemoryStore;
use pubky_dispatch_client::testing::{Seeds, TestIdentity};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use serde_json::{json, Value};
use wasm_bindgen_test::wasm_bindgen_test;

use super::*;
use crate::exports::enrollment::{open, WalletHost};
use crate::exports::tests::{in_time, refused, resolved, run};
use crate::host::tests::{self, js, rail};
use crate::host::WorkerRuntime;
use crate::input::{bytes_text, pubky_id_text};
use crate::own_dispatch::OwnDispatch;
use crate::runtime::in_callback;
use crate::test_world::{
    give_up_a_message, join, may_be_paid, newcomer, received, send_request, World, BOLT11, PAYLOAD,
    REJECTION,
};

/// A wallet with a request to pay.
pub(super) async fn payer(members: &str) -> (World, Driver) {
    in_time(tests::payer(members)).await
}

/// The same, for JavaScript.
async fn wallet() -> (World, JsValue) {
    let (world, driver) = payer("{}").await;
    (world, JsWallet::new(driver).into())
}

/// The Pubky ID of someone the wallet knows nothing of, quoted.
fn someone(name: &str) -> String {
    let id = TestIdentity::new(&Seeds::default(), name).public();
    format!("'{}'", pubky_id_text(&id))
}

/// A destination as a preview writes one, which no payee offers.
pub(super) fn a_destination() -> Value {
    let payload = PaymentEndpointPayload::new(PAYLOAD).unwrap();
    json!({
        "appId": bytes_text(&[0; 16]), "identifier": BOLT11, "payload": PAYLOAD,
        "payloadHash": bytes_text(&payload_hash(&payload)),
        "amount": { "asset": "btc", "value": "1" }, "publicEndpoints": false, "confirmations": [],
    })
}

/// A request to send, and a Private Payment List.
const A_DRAFT: &str = "{ amount: { asset: 'btc', value: '1' }, paymentReference: 'order-1',
    destination: { kind: 'Any' } }";
const A_LIST: &str =
    "[{ identifier: 'btc-lightning-bolt11', payload: 'lnbc1invoice', singleUse: true }]";

/// Every call of a wallet but `close`, with good arguments. But no wallet here has given the `ref`
/// of `confirmPossiblyCancelled`, so that one is refused before its turn.
fn calls() -> Vec<(&'static str, String)> {
    let one = someone("one");
    let of = |arguments: &str| arguments.to_owned();
    let event = format!("'{}'", "A".repeat(32));
    // A request, a payment and a record that the wallet doesn't know.
    let request = format!("{{ payee: {one}, requestHash: '{}' }}", "A".repeat(43));
    let attempt = format!("'{}'", "A".repeat(22));
    let record = format!("'{}'", "A".repeat(43));
    let pay = format!("{request}, {{ destination: {} }}", a_destination());
    vec![
        ("allowList", of("")),
        ("keptPeer", one.clone()),
        ("keepPeer", one.clone()),
        ("keepPeers", format!("[{one}]")),
        ("removePeers", format!("[{one}]")),
        ("removeKeptPeer", one.clone()),
        ("removeReply", one.clone()),
        ("block", one.clone()),
        ("unblock", one.clone()),
        ("blockedCounterparties", of("")),
        ("receive", of("")),
        ("followFeed", of("() => false")),
        ("unacknowledgedEvents", of("")),
        ("acknowledgeEvents", event),
        ("notices", of("")),
        ("acknowledgeNotice", of("'none'")),
        ("flush", of("")),
        ("messageDelivery", of("'none'")),
        ("messageDeliveryAfterTry", of("'none'")),
        ("requests", of("")),
        ("request", request.clone()),
        ("rejectRequest", request.clone()),
        ("cancelRequest", request.clone()),
        ("requestDestinationPreview", format!("{request}, {{}}")),
        ("payRequest", pay),
        ("confirmPossiblyCancelled", format!("{request}, {attempt}")),
        ("payments", of("")),
        ("payment", attempt.clone()),
        ("resumePayments", of("")),
        ("paymentOutcomes", of("")),
        (
            "acknowledgePaymentOutcome",
            format!("{{ kind: 'Pending', attemptId: {attempt}, paid: 'Maybe' }}"),
        ),
        ("receipts", of("")),
        ("requestReceipts", request),
        ("sendRequest", format!("{one}, {A_DRAFT}")),
        ("cancelSentRequest", record.clone()),
        ("payeeActivity", of("")),
        ("verifyPayment", record.clone()),
        ("confirmPayment", format!("{record}, {{}}")),
        ("retainedPayeeReceipts", of("")),
        ("publishListTo", format!("{one}, {A_LIST}")),
        ("withdrawListFrom", one),
    ]
}

/// Each of [`calls`] by its name, with the entry for it in `told`.
fn by_call(told: &Value) -> Vec<(&'static str, &Value)> {
    let (told, calls) = (told.as_array().unwrap(), calls());
    assert_eq!(told.len(), calls.len());
    let names = calls.into_iter().map(|(name, _)| name);
    names.zip(told).collect()
}

/// An array of what each of [`calls`] rejects with, `null` for one that is answered.
fn all_told() -> String {
    let calls = calls().into_iter();
    let calls = calls.map(|(name, arguments)| {
        format!("await w.{name}({arguments}).then(() => null, (error) => error)")
    });
    format!("[{}]", calls.collect::<Vec<_>>().join(", "))
}

#[wasm_bindgen_test]
async fn test_exports_wallet_has_exactly_the_calls_tested_here() {
    let (_world, wallet) = wallet().await;
    let told = run(
        &wallet,
        "const own = ['constructor', 'free', '__destroy_into_raw'];
        const names = Object.getOwnPropertyNames(Object.getPrototypeOf(w));
        return names.filter((name) => !own.includes(name)).sort();",
    )
    .await;
    let mut expected: Vec<_> = calls().into_iter().map(|(name, _)| name).collect();
    expected.push("close");
    expected.sort_unstable();
    assert_eq!(told, json!(expected));
}

#[wasm_bindgen_test]
async fn test_exports_calls_after_close_are_refused() {
    let (_world, wallet) = wallet().await;
    let told = run(
        &wallet,
        &format!(
            "const closed = await w.close();
            return [closed === undefined, {}, (await w.close()) === undefined];",
            all_told()
        ),
    )
    .await;
    let told = told.as_array().unwrap();
    assert_eq!((&told[0], &told[2]), (&json!(true), &json!(true)));
    for (name, error) in by_call(&told[1]) {
        let kind = match name {
            "confirmPossiblyCancelled" => "InvalidInput",
            _ => "Closed",
        };
        assert_eq!(error["kind"], kind, "{name}: {error}");
        // Every error of a payment says which apps of the payee failed.
        let failures = (name == "payRequest").then(|| json!([]));
        assert_eq!(error.get("publicFailures"), failures.as_ref(), "{name}");
    }
}

#[wasm_bindgen_test]
async fn test_exports_calls_from_inside_a_callback_are_refused() {
    let (_world, wallet) = wallet().await;
    let calls = calls().into_iter().chain([("close", String::new())]);
    for (name, arguments) in calls {
        // It is called before the callback returns, and its promise looked at after that.
        let call: Function = js(&format!("(w) => w.{name}({arguments})")).unchecked_into();
        let promise = in_callback(|| call.call1(&JsValue::UNDEFINED, &wallet)).unwrap();
        let error = refused(promise.unchecked_into()).await;
        assert_eq!(error["kind"], "Reentrant", "{name}: {error}");
        let failures = (name == "payRequest").then(|| json!([]));
        assert_eq!(error.get("publicFailures"), failures.as_ref(), "{name}");
        // It did nothing.
        let stand = format!(
            "return [await w.blockedCounterparties(), await w.keptPeer({})];",
            someone("one")
        );
        assert_eq!(run(&wallet, &stand).await, json!([[], "NotKept"]), "{name}");
    }
}

#[wasm_bindgen_test]
async fn test_exports_removed_app_still_reads_and_acknowledges() {
    let (world, driver) = payer("{}").await;
    let app = driver.read(|wallet| Box::pin(async { Ok(wallet.app_id()) }));
    world.remove(in_time(app).await.unwrap());
    let wallet = JsWallet::new(driver).into();
    // The first call finds it out.
    let told = format!(
        "await refused(w.keepPeer({})); return {};",
        someone("one"),
        all_told()
    );
    let told = run(&wallet, &told).await;
    for (name, error) in by_call(&told) {
        let code = match name {
            "keptPeer"
            | "blockedCounterparties"
            | "unacknowledgedEvents"
            | "notices"
            | "messageDelivery"
            | "messageDeliveryAfterTry"
            | "requests"
            | "payments"
            | "payment"
            | "paymentOutcomes"
            | "acknowledgePaymentOutcome"
            | "receipts"
            | "requestReceipts"
            | "payeeActivity"
            | "retainedPayeeReceipts" => {
                assert_eq!(error, &Value::Null, "{name}");
                continue;
            }
            // They run, and know no such event, notice or request.
            "acknowledgeEvents" => "client_usage",
            "acknowledgeNotice" | "request" => "not_found",
            "confirmPossiblyCancelled" => {
                assert_eq!(error["field"], "ref", "{error}");
                continue;
            }
            _ => "app_removed",
        };
        assert_eq!(error["code"], code, "{name}: {error}");
    }
}

#[wasm_bindgen_test]
async fn test_exports_argument_of_another_form_is_named() {
    let (_world, wallet) = wallet().await;
    let mut wrong = Vec::new();
    for name in [
        "keptPeer",
        "keepPeer",
        "removeKeptPeer",
        "removeReply",
        "block",
        "unblock",
    ] {
        for value in ["undefined", "null", "7", "'hidden'", "{}"] {
            wrong.push((format!("{name}({value})"), "peer"));
        }
    }
    for name in ["keepPeers", "removePeers"] {
        for value in ["undefined", "'hidden'", "{}", "[7]", "[null]"] {
            wrong.push((format!("{name}({value})"), "peers"));
        }
    }
    for value in ["undefined", "7", "'hidden'"] {
        wrong.push((format!("acknowledgeEvents({value})"), "through"));
    }
    for (name, argument) in [
        ("acknowledgeNotice", "id"),
        ("messageDelivery", "messageId"),
        ("messageDeliveryAfterTry", "messageId"),
    ] {
        for value in ["undefined", "7"] {
            wrong.push((format!("{name}({value})"), argument));
        }
    }
    for value in ["undefined", "'hidden'", "{}"] {
        wrong.push((format!("followFeed({value})"), "onRead"));
    }
    for value in ["7", "{ aborted: true }", "new AbortController()"] {
        wrong.push((format!("followFeed(() => true, {value})"), "signal"));
    }
    let one = someone("one");
    let request = format!("{{ payee: {one}, requestHash: '{}' }}", "A".repeat(43));
    for (name, options) in [
        ("request", ""),
        ("rejectRequest", ""),
        ("cancelRequest", ""),
        ("requestReceipts", ""),
        ("requestDestinationPreview", ", {}"),
        ("payRequest", ", {}"),
        ("confirmPossiblyCancelled", ", 'none'"),
    ] {
        for value in ["undefined", "null", "'hidden'", "{}", "[]", "() => 1", "1n"] {
            wrong.push((format!("{name}({value}{options})"), "id"));
        }
        let peer = format!("{{ payee: 'hidden', requestHash: '{}' }}", "A".repeat(43));
        wrong.push((format!("{name}({peer}{options})"), "payee"));
        let hash = format!("{{ payee: {one}, requestHash: 'hidden' }}");
        wrong.push((format!("{name}({hash}{options})"), "requestHash"));
    }
    for name in ["rejectRequest", "cancelRequest"] {
        for value in ["7", "{}", "false"] {
            wrong.push((format!("{name}({request}, {value})"), "reason"));
        }
    }
    for name in ["requestDestinationPreview", "payRequest"] {
        for value in ["undefined", "null", "'hidden'", "{ hidden: 1 }"] {
            wrong.push((format!("{name}({request}, {value})"), "options"));
        }
    }
    // A payment names what the user saw.
    wrong.push((format!("payRequest({request}, {{}})"), "destination"));
    for value in ["undefined", "7", "'hidden'"] {
        wrong.push((
            format!("confirmPossiblyCancelled({request}, {value})"),
            "ref",
        ));
    }
    for value in ["undefined", "7", "'hidden'"] {
        wrong.push((format!("payment({value})"), "attemptId"));
    }
    for value in ["undefined", "'hidden'", "{}"] {
        wrong.push((format!("acknowledgePaymentOutcome({value})"), "outcome"));
    }
    for value in ["undefined", "7", "'hidden'"] {
        wrong.push((format!("sendRequest({value}, {A_DRAFT})"), "to"));
        wrong.push((format!("publishListTo({value}, {A_LIST})"), "recipient"));
        wrong.push((format!("withdrawListFrom({value})"), "recipient"));
        wrong.push((format!("sendRequest({one}, {value})"), "draft"));
        for (name, options) in [
            ("cancelSentRequest", ""),
            ("verifyPayment", ""),
            ("confirmPayment", ", {}"),
        ] {
            wrong.push((format!("{name}({value}{options})"), "record"));
        }
    }
    let recurring = format!("{{ ...{A_DRAFT}, recurrence: {{}} }}");
    wrong.push((format!("sendRequest({one}, {recurring})"), "draft"));
    let record = format!("'{}'", "A".repeat(43));
    for value in ["7", "{}", "false"] {
        wrong.push((format!("cancelSentRequest({record}, {value})"), "reason"));
    }
    for value in ["undefined", "null", "'hidden'", "{ hidden: 1 }"] {
        wrong.push((format!("confirmPayment({record}, {value})"), "options"));
    }
    for value in ["undefined", "'hidden'", "{}", "[]"] {
        wrong.push((format!("publishListTo({one}, {value})"), "endpoints"));
    }
    for (call, argument) in wrong {
        let error = run(&wallet, &format!("return await refused(w.{call});")).await;
        assert_eq!(error["kind"], "InvalidInput", "{call}: {error}");
        assert_eq!(error["field"], argument, "{call}");
        assert!(!error.to_string().contains("hidden"), "{error}");
    }
}

#[wasm_bindgen_test]
async fn test_exports_calls_run_in_the_order_they_were_made() {
    let (_world, wallet) = wallet().await;
    let one = someone("one");
    let told = run(
        &wallet,
        &format!(
            "return await Promise.all([w.keptPeer({one}), w.keepPeer({one}), w.keptPeer({one}),
                w.removeKeptPeer({one}), w.keptPeer({one})]);"
        ),
    )
    .await;
    let void = "undefined";
    assert_eq!(told, json!(["NotKept", void, "Kept", void, "NotKept"]));
}

#[wasm_bindgen_test]
async fn test_exports_several_contacts_have_an_answer_each() {
    let (_world, wallet) = wallet().await;
    let (one, two) = (someone("one"), someone("two"));
    let told = run(
        &wallet,
        &format!(
            "const kept = await w.keepPeers([{one}, 'nobody', {two}]);
            const stand = [await w.keptPeer({one}), await w.keptPeer({two})];
            const removed = await w.removePeers([{two}, 'nobody']);
            return [kept.map(({{ peer, error }}) => [peer, error && error.kind]), stand,
                removed.map(({{ peer, error }}) => [peer, error && error.field]),
                await w.keptPeer({one}), await w.keptPeer({two})];"
        ),
    )
    .await;
    let plain = |id: &str| id.trim_matches('\'').to_owned();
    let (one, two) = (plain(&one), plain(&two));
    let expected = json!([
        [[one, null], ["nobody", "InvalidInput"], [two, null]],
        ["Kept", "Kept"],
        [[two, null], ["nobody", "peers"]],
        "Kept",
        "NotKept"
    ]);
    assert_eq!(told, expected);
}

#[wasm_bindgen_test]
async fn test_exports_contact_and_its_grant_to_reply_go_apart() {
    let (world, wallet) = wallet().await;
    // The wallet has let the payee reply.
    let payee = pubky_id_text(&world.request.payee);
    let listed = format!(
        "const listed = async () => {{
            const {{ peers, deny }} = await w.allowList();
            const entry = peers.find(({{ pubky }}) => pubky === '{payee}');
            return [entry?.kept ?? false, Boolean(entry?.reply), deny.length];
        }};"
    );
    let told = run(
        &wallet,
        &format!(
            "{listed}
            const told = [await listed()];
            await w.keepPeer('{payee}');
            told.push(await listed());
            told.push(await w.removeReply('{payee}'), await listed());
            await w.removeKeptPeer('{payee}');
            told.push(await listed());
            return told;"
        ),
    )
    .await;
    let expected = json!([
        [false, true, 0],
        [true, true, 0],
        "undefined",
        [true, false, 0],
        [false, false, 0]
    ]);
    assert_eq!(told, expected);
    // The other way round: the grant stays as the contact goes.
    let (world, wallet) = self::wallet().await;
    assert_eq!(pubky_id_text(&world.request.payee), payee);
    let keep = format!(
        "{listed} await w.keepPeer('{payee}'); await w.removeKeptPeer('{payee}');
        return await listed();"
    );
    assert_eq!(run(&wallet, &keep).await, json!([false, true, 0]));
}

#[wasm_bindgen_test]
async fn test_exports_block_holds_until_it_is_taken_back() {
    let (_world, wallet) = wallet().await;
    let one = someone("one");
    let told = run(
        &wallet,
        &format!(
            "const stand = async () => [await w.blockedCounterparties(), await w.keptPeer({one})];
            return [await w.block({one}), await stand(), await w.unblock({one}), await stand()];"
        ),
    )
    .await;
    let one = one.trim_matches('\'');
    let (blocked, after) = (json!([[one], "Blocked"]), json!([[], "NotKept"]));
    assert_eq!(told, json!(["undefined", blocked, "undefined", after]));
}

#[wasm_bindgen_test]
async fn test_exports_contact_changes_need_the_scope_to_manage_contacts() {
    let user = newcomer();
    let mut env = user.env(Arc::new(MemoryStore::new()));
    let own_dispatch = OwnDispatch::before(&mut env);
    let rail = Arc::new(rail("{}"));
    let pay_only = AppScopes::new().pay();
    let timer = Arc::new(WorkerRuntime);
    let joined = join(
        &user,
        env,
        PaykitConfig::default(),
        pay_only,
        Arc::clone(&rail) as Arc<_>,
        timer,
    );
    let driver = Driver::start(in_time(joined).await, rail, own_dispatch);
    let wallet = JsWallet::new(driver).into();
    let one = someone("one");
    for change in [
        format!("keepPeer({one})"),
        // Also with an entry that is refused by itself.
        format!("keepPeers(['nobody', {one}])"),
        format!("removePeers([{one}])"),
        format!("removeKeptPeer({one})"),
        format!("removeReply({one})"),
        format!("block({one})"),
        format!("unblock({one})"),
    ] {
        let error = run(&wallet, &format!("return await refused(w.{change});")).await;
        let told = (&error["kind"], &error["code"]);
        let expected = (&json!("NeedsUser"), &json!("scope_missing"));
        assert_eq!(told, expected, "{change}: {error}");
    }
    // The wallet still reads, and nothing was changed.
    let told = run(
        &wallet,
        &format!(
            "const {{ peers, deny }} = await w.allowList();
            return [peers, deny, await w.keptPeer({one}), await w.blockedCounterparties()];"
        ),
    )
    .await;
    assert_eq!(told, json!([[], [], "NotKept", []]));
}

#[wasm_bindgen_test]
async fn test_exports_call_the_dispatch_does_not_answer_rejects() {
    let (world, wallet) = wallet().await;
    world.lose_own_dispatch();
    let one = someone("one");
    let told = run(
        &wallet,
        &format!(
            "return [(await refused(w.receive())).kind, (await refused(w.allowList())).kind,
                (await refused(w.keepPeer({one}))).kind, await w.notices()];"
        ),
    )
    .await;
    assert_eq!(
        told,
        json!(["RetryLater", "RetryLater", "OutcomeUnknown", []])
    );
}

#[wasm_bindgen_test]
async fn test_exports_event_comes_again_until_it_is_acknowledged() {
    let (mut world, driver) = payer("{}").await;
    let app = driver.read(|wallet| Box::pin(async { Ok(wallet.app_id()) }));
    let app = in_time(app).await.unwrap();
    let identity = world.payer.identity().public();
    let another = in_time(send_request(&mut world.shop, identity)).await;
    in_time(driver.receive()).await.unwrap();
    // The end of each message is an event.
    for request in [world.request, another] {
        in_time(give_up_a_message(&driver, request)).await;
    }
    let wallet = JsWallet::new(driver).into();
    let told = run(
        &wallet,
        "const ids = (events) => events.map(({ id }) => id).filter((id) => id !== null);
        const report = await w.receive();
        const first = await w.unacknowledgedEvents();
        const again = await w.unacknowledgedEvents();
        await w.close();
        return [ids(report.events), ids(first), ids(again)];",
    )
    .await;
    let waiting = told[0].as_array().unwrap();
    assert_eq!(waiting.len(), 2, "{told}");
    assert_eq!(told, json!([waiting, waiting, waiting]));

    // Not closing the wallet but an acknowledgement ends them, with all before.
    let mut env = world.env();
    let own_dispatch = OwnDispatch::before(&mut env);
    let host = WalletHost {
        store: Arc::clone(&world.store) as Arc<_>,
        env,
        rail: Arc::new(rail("{}")),
        own_dispatch,
    };
    let app = JsValue::from_str(&bytes_text(&app));
    let opened = open(Ok(Box::pin(async { Ok(host) })), &app);
    let wallet = resolved(opened).await;
    let left = run(
        &wallet,
        "const ids = async () => (await w.unacknowledgedEvents()).map(({ id }) => id);
        const waiting = await ids();
        const told = [waiting];
        told.push(await w.acknowledgeEvents(waiting[0]), await ids());
        await w.acknowledgeEvents(waiting[1]);
        told.push(await ids());
        return told;",
    )
    .await;
    assert_eq!(left, json!([waiting, "undefined", [waiting[1]], []]));
}

#[wasm_bindgen_test]
async fn test_exports_message_is_told_where_it_stands() {
    let (mut world, driver) = payer("{}").await;
    let apart = driver.call(|wallet| {
        Box::pin(async {
            wallet.send_apart(true);
            Ok(())
        })
    });
    in_time(apart).await.unwrap();
    world.router.remove(world.payee.origin());
    let rejected = driver.reject_request(world.request, None);
    let message = in_time(rejected).await.unwrap();
    let wallet: JsValue = JsWallet::new(driver).into();
    let told = run(
        &wallet,
        &format!(
            "const tried = await w.messageDeliveryAfterTry('{message}');
            const now = await w.messageDelivery('{message}');
            return [tried.kind, tried.tries, now.kind, await w.messageDelivery('none'),
                await w.messageDeliveryAfterTry('none')];"
        ),
    )
    .await;
    assert_eq!(told, json!(["Queued", 1, "Queued", null, null]));
    let payee = &world.payee;
    world.router.add_dispatch(payee.origin(), payee.dispatch());
    let told = run(
        &wallet,
        &format!(
            "const flushed = await w.flush();
            const {{ kind }} = await w.messageDelivery('{message}');
            return [flushed === undefined, kind];"
        ),
    )
    .await;
    assert_eq!(told, json!([true, "Accepted"]));
    assert_eq!(in_time(received(&mut world.shop)).await, [REJECTION]);
}

/// How the loop ends for an `onRead`, and how many reads it was given. It takes no second read.
async fn followed(on_read: &str) -> Value {
    let (_world, wallet) = wallet().await;
    let body = format!(
        "let reads = 0;
        const onRead = {on_read};
        const end = await w.followFeed(() => {{ reads += 1; return reads < 2 && onRead(); }});
        return [end, reads];"
    );
    run(&wallet, &body).await
}

#[wasm_bindgen_test]
async fn test_exports_feed_goes_on_only_while_the_host_takes_each_read() {
    for on_read in [
        "() => false",
        "() => undefined",
        "() => 1",
        "() => 'true'",
        "async () => false",
        "() => { throw new Error('no'); }",
        "async () => { throw new Error('no'); }",
    ] {
        assert_eq!(followed(on_read).await, json!(["NotTaken", 1]), "{on_read}");
    }
    for on_read in ["() => true", "async () => true"] {
        assert_eq!(followed(on_read).await, json!(["NotTaken", 2]), "{on_read}");
    }
}

#[wasm_bindgen_test]
async fn test_exports_feed_callback_may_call_the_wallet() {
    let (world, driver) = payer("{}").await;
    in_time(give_up_a_message(&driver, world.request)).await;
    world.hold_feed_waits();
    let wallet: JsValue = JsWallet::new(driver).into();
    let told = run(
        &wallet,
        "const stop = new AbortController();
        const reads = [];
        const followed = w.followFeed(({ report, error }) => {
            // Called before this returns, and waited for after that.
            const listed = w.unacknowledgedEvents();
            return (async () => {
                const waiting = await listed;
                const last = report.events.map(({ id }) => id).filter((id) => id).at(-1);
                await w.acknowledgeEvents(last);
                reads.push([error, waiting.at(-1).id === last,
                    (await w.unacknowledgedEvents()).length]);
                return true;
            })();
        }, stop.signal);
        await until(() => reads.length === 1);
        // The loop waits on the feed now, and holds up no call.
        await new Promise((resolve) => setTimeout(resolve, 20));
        const blocked = await w.blockedCounterparties();
        const second = await w.followFeed(() => true);
        stop.abort();
        return [reads, blocked, second, await followed];",
    )
    .await;
    assert_eq!(
        told,
        json!([[[null, true, 0]], [], "AlreadyFollowed", "Stopped"])
    );
}

#[wasm_bindgen_test]
async fn test_exports_feed_callback_may_make_every_call_before_it_returns() {
    let (_world, wallet) = wallet().await;
    let made = calls().into_iter().map(|(name, arguments)| {
        // Another loop would read beside the one that waits here.
        let done = if name == "followFeed" {
            "(end) => end"
        } else {
            "() => null"
        };
        format!("w.{name}({arguments}).then({done}, (error) => error.kind)")
    });
    let made = made.collect::<Vec<_>>().join(", ");
    let told = run(
        &wallet,
        &format!(
            "let told;
            const end = await w.followFeed(() => {{
                const made = [{made}];
                return Promise.all(made).then((all) => {{ told = all; return false; }});
            }});
            return [end, told];"
        ),
    )
    .await;
    assert_eq!(told[0], "NotTaken");
    for (name, answer) in by_call(&told[1]) {
        let expected = match name {
            "followFeed" => json!("AlreadyFollowed"),
            // They run, and know no such event, notice, request or record.
            "acknowledgeEvents" => json!("NotSent"),
            "acknowledgeNotice"
            | "request"
            | "rejectRequest"
            | "cancelRequest"
            | "requestDestinationPreview"
            | "payRequest"
            | "verifyPayment"
            | "confirmPayment" => json!("Permanent"),
            "confirmPossiblyCancelled" => json!("InvalidInput"),
            // This app may not ask for payments.
            "sendRequest" | "cancelSentRequest" | "publishListTo" => json!("NeedsUser"),
            _ => Value::Null,
        };
        assert_eq!(answer, &expected, "{name}");
    }
}

#[wasm_bindgen_test]
async fn test_exports_feed_callback_may_end_the_loop_before_it_returns() {
    for (ends, end) in [
        ("stop.abort()", "Stopped"),
        ("closed = w.close()", "Closed"),
    ] {
        let (world, wallet) = wallet().await;
        world.hold_feed_waits();
        let told = run(
            &wallet,
            &format!(
                "const stop = new AbortController();
                let reads = 0;
                let closed;
                const end = await w.followFeed(() => {{ reads += 1; {ends}; return true; }},
                    stop.signal).catch(({{ kind }}) => kind);
                await closed;
                return [end, reads];"
            ),
        )
        .await;
        assert_eq!(told, json!([end, 1]), "{ends}");
    }
}

/// A Dispatch that calls the function `asked` of `page` as each request comes, and answers a
/// moment later.
struct SlowDispatch {
    inner: Arc<dyn Transport>,
    page: JsValue,
}

impl Transport for SlowDispatch {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let asked = Reflect::get(&self.page, &"asked".into()).unwrap();
            let asked: Function = asked.unchecked_into();
            asked.call0(&self.page).unwrap();
            WorkerRuntime.sleep(1).await;
            self.inner.send(request).await
        })
    }
}

#[wasm_bindgen_test]
async fn test_exports_feed_ended_during_a_read_still_gives_it_to_the_host() {
    for (ends, end) in [
        ("stop.abort()", "Stopped"),
        ("closed = wallet.close()", "Closed"),
    ] {
        for on_read in [
            "() => new Promise(() => {})",
            "async () => true",
            "() => { throw new Error('no'); }",
            "async () => { throw new Error('no'); }",
        ] {
            let (world, wallet) = wallet().await;
            let page = js("{ asked: () => {} }");
            Reflect::set(&page, &"wallet".into(), &wallet).unwrap();
            let slow = SlowDispatch {
                inner: world.payer.dispatch().transport(),
                page: page.clone(),
            };
            world.router.add(world.payer.origin(), Arc::new(slow));
            let told = run(
                &page,
                &format!(
                    "const {{ wallet }} = w;
                    const stop = new AbortController();
                    let closed;
                    w.asked = () => {{ w.asked = () => {{}}; {ends}; }};
                    let unhandled = 0;
                    const count = () => {{ unhandled += 1; }};
                    process.on('unhandledRejection', count);
                    const reads = [];
                    const end = await wallet.followFeed(({{ report, error }}) => {{
                        reads.push([report !== null, error]);
                        return ({on_read})();
                    }}, stop.signal).catch(({{ kind }}) => kind);
                    await closed;
                    await new Promise((resolve) => setTimeout(resolve, 5));
                    process.off('unhandledRejection', count);
                    return [end, reads, unhandled];"
                ),
            )
            .await;
            let expected = json!([end, [[true, null]], 0]);
            assert_eq!(told, expected, "{ends}, {on_read}");
        }
    }
}

#[wasm_bindgen_test]
async fn test_exports_feed_gives_a_failed_read_with_its_error() {
    let (world, wallet) = wallet().await;
    world.lose_own_dispatch();
    let told = run(
        &wallet,
        "let given;
        const end = await w.followFeed((read) => { given = structuredClone(read); });
        return [given.report, given.error.kind, end];",
    )
    .await;
    assert_eq!(told, json!([null, "RetryLater", "NotTaken"]));
}

#[wasm_bindgen_test]
async fn test_exports_feed_stops_at_its_signal_alone() {
    let (world, wallet) = wallet().await;
    world.hold_feed_waits();
    let told = run(
        &wallet,
        "let reads = 0;
        const onRead = () => { reads += 1; return true; };
        const aborted = await w.followFeed(onRead, AbortSignal.abort());
        const readNone = reads;
        // A listener is taken off again however the loop ends.
        const { signal } = new AbortController();
        let listeners = 0;
        const add = signal.addEventListener.bind(signal);
        const remove = signal.removeEventListener.bind(signal);
        signal.addEventListener = (...given) => { listeners += 1; add(...given); };
        signal.removeEventListener = (...given) => { listeners -= 1; remove(...given); };
        let during;
        const end = await w.followFeed(() => { during = listeners; return false; }, signal);
        await until(() => listeners === 0);
        // With no signal only the wallet's close ends it.
        const followed = refused(w.followFeed(onRead, null));
        await until(() => reads === 1);
        await new Promise((resolve) => setTimeout(resolve, 20));
        await w.close();
        return [aborted, readNone, end, during, (await followed).kind];",
    )
    .await;
    assert_eq!(told, json!(["Stopped", 0, "NotTaken", 1, "Closed"]));
}

#[wasm_bindgen_test]
async fn test_exports_notice_stays_until_it_is_acknowledged() {
    let (mut world, driver) = payer("{}").await;
    let identity = world.payer.identity().public();
    // One more than the requests the wallet records of a sender.
    for _ in 0..MAX_OPEN_REQUESTS_PER_SENDER {
        in_time(send_request(&mut world.shop, identity)).await;
    }
    let wallet = JsWallet::new(driver).into();
    let told = run(
        &wallet,
        "while ((await w.receive()).more) {}
        const notices = await w.notices();
        await w.notices();
        const again = (await w.notices()).length;
        const acknowledged = await w.acknowledgeNotice(notices[0].id);
        return [notices.map(({ kind }) => kind), again, acknowledged === undefined,
            await w.notices(), (await refused(w.acknowledgeNotice('none'))).code];",
    )
    .await;
    let expected = json!([["RequestsNotRecorded"], 1, true, [], "not_found"]);
    assert_eq!(told, expected);
}

#[wasm_bindgen_test]
async fn test_exports_refusal_a_user_may_confirm_is_kept_by_its_wallet() {
    let (_world, driver) = payer("{}").await;
    let wallet = JsWallet::new(driver);
    let refusal = may_be_paid(PaymentDoubt::default());
    let error = WalletError::from(PaykitError::from(refusal.clone()));
    let call = std::future::ready(Err(error));
    let told = refused(wallet.promise(Ok(call), nothing)).await;
    let reference = told["refusal"]["ref"].as_str().unwrap();
    with(&wallet.refusals, |refusals| {
        assert_eq!(refusals.get(reference, "confirmed").unwrap(), &refusal);
    });
}
