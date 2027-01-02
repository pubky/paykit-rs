//! Requests and payments, by JavaScript calls alone.

use paykit_sdk::{
    payload_hash, AttemptId, PaykitError, PaymentDoubt, PaymentEndpointPayload, ReceiptDetails,
};
use pubky_dispatch_client::testing::START_MS;
use serde_json::{json, Value};
use wasm_bindgen::JsCast;
use wasm_bindgen_test::wasm_bindgen_test;

use super::super::tests::{a_destination, payer};
use super::*;
use crate::driver::Driver;
use crate::exports::tests::{in_time, run};
use crate::host::tests::js;
use crate::input::{bytes_text, pubky_id_text};
use crate::test_world::{
    may_be_paid, priced_draft, received, recurring_draft, say_it_failed, send, World, BOLT11,
    PAYLOAD, PUBLIC_PAYLOAD,
};

/// What the payment method answers once it paid.
const PAID: &str =
    "{ status: 'Paid', proofJson: '{\"preimage\":\"00\"}', paidAtMs: 1767225600000 }";

/// What the pages share: `named(shown, ...refs)` for the options that pay a shown destination, and
/// `handoffs`, the attempts the payment method was given.
const PAGE: &str = "
    const named = (destination, ...confirmed) => ({ destination, confirmed });
    const { handoffs } = globalThis;
";

/// A wallet whose payment method answers a payment, which it is given, with `pay`, and has `members`
/// too.
async fn paying(pay: &str, members: &str) -> (World, Driver) {
    js("globalThis.handoffs = []");
    let members = format!(
        "{{
            pay: (payment) => {{
                globalThis.handoffs.push(payment.attemptId);
                return ({pay})(payment);
            }},
            ...{members}
        }}"
    );
    payer(&members).await
}

/// The same, for JavaScript, with a method that pays at once.
async fn wallet() -> (World, JsValue) {
    let (world, driver) = paying(&format!("() => ({PAID})"), "{}").await;
    (world, page(driver))
}

fn page(driver: Driver) -> JsValue {
    JsWallet::new(driver).into()
}

/// What `body` returns, with the names of [`PAGE`] and the `id` of the world's request.
async fn on_page(world: &World, wallet: &JsValue, body: &str) -> Value {
    let id = id_of(world);
    run(wallet, &format!("{PAGE} const id = {id}; {body}")).await
}

fn btc(value: &str) -> Value {
    json!({ "asset": "btc", "value": value })
}

/// The `id` of the world's request.
fn id_of(world: &World) -> Value {
    json!({
        "payee": pubky_id_text(&world.request.payee),
        "requestHash": bytes_text(&world.request.request_hash),
    })
}

#[wasm_bindgen_test]
async fn test_exports_request_is_previewed_then_paid() {
    let (world, wallet) = wallet().await;
    let told = on_page(
        &world,
        &wallet,
        "const [listed] = (await w.requests()).entries;
        const shown = await w.requestDestinationPreview(id, {});
        const paidFor = handoffs.length;
        const result = await w.payRequest(id, named(shown[0]));
        const { attemptId } = result.outcome;
        const list = await w.requests();
        return {
            listed, shown, paidFor, result, handoffs, list,
            request: await w.request(id),
            payments: await w.payments(),
            payment: await w.payment(attemptId),
            unknown: await w.payment('A'.repeat(22)),
            outcomes: await w.paymentOutcomes(),
        };",
    )
    .await;
    let id = id_of(&world);
    let record = &told["listed"]["record"];
    let mut request = json!({
        "id": id, "record": record, "amount": btc("0.001"), "paymentReference": "order-1",
        "label": null, "proposalExpiresAtMs": START_MS + 86_400_000, "createdAtMs": START_MS,
        "paymentDeadlineMs": null, "acceptedEndpointIdentifiers": null, "conversion": null,
        "metadataJson": null, "status": "Open", "stopReason": null, "stoppedBy": null,
        "held": null, "manualOnly": false, "divergent": false, "receipt": null,
        "allowance": null, "proofJson": null,
    });
    assert_eq!(told["listed"], request);

    let app = bytes_text(&world.shop.app_id());
    let hash = &told["shown"][0]["payloadHash"];
    let shown = json!([{
        "appId": app, "identifier": BOLT11, "payload": PAYLOAD, "payloadHash": hash,
        "amount": btc("0.001"), "publicEndpoints": false, "confirmations": [],
    }]);
    assert_eq!(told["shown"], shown);
    assert_eq!(told["paidFor"], 0);

    let attempt = &told["handoffs"][0];
    let proof = &told["result"]["outcome"]["proofMessageId"];
    assert!(attempt.is_string() && proof.is_string(), "{told}");
    let outcome = json!({
        "kind": "Paid", "attemptId": attempt, "proofMessageId": proof, "paid": "Yes",
    });
    let result = json!({ "outcome": outcome, "publicFailures": [] });
    assert_eq!(told["result"], result);
    assert_eq!(told["handoffs"], json!([attempt]));
    assert_eq!(told["outcomes"], json!([outcome]));

    request["status"] = json!("Paid");
    // It was paid by hand.
    request["manualOnly"] = json!(true);
    request["proofJson"] = json!(r#"{"preimage":"00"}"#);
    assert_eq!(told["request"], request);
    let list = json!({ "entries": [request], "leftOut": 0, "notLoaded": 0, "complete": true });
    assert_eq!(told["list"], list);
    let payment = json!({
        "attemptId": attempt, "obligation": told["payment"]["obligation"], "payee": id["payee"],
        "requestHash": id["requestHash"], "period": null, "allowance": null,
        "amount": btc("0.001"), "endpoint": BOLT11, "stage": "Finished", "commitPending": false,
        "restored": false, "paidByMethod": true, "proofJson": r#"{"preimage":"00"}"#,
        "recordHeld": false, "paid": btc("0.001"), "rate": null, "receipt": null,
    });
    assert_eq!(told["payment"], payment);
    assert_eq!(told["payments"], json!([payment]));
    assert_eq!(told["unknown"], Value::Null);
}

#[wasm_bindgen_test]
async fn test_exports_destination_that_changed_is_not_paid() {
    let (world, wallet) = wallet().await;
    let other_app = format!("appId: '{}'", bytes_text(&[9; 16]));
    let other = payload_hash(&PaymentEndpointPayload::new("lnbc1other").unwrap());
    let other = bytes_text(&other);
    let other_payload = format!("payload: 'lnbc1other', payloadHash: '{other}'");
    for change in [
        "amount: { asset: 'btc', value: '0.002' }",
        "identifier: 'btc-bitcoin-p2tr'",
        &other_app,
        &other_payload,
    ] {
        let told = on_page(
            &world,
            &wallet,
            &format!(
                "const [shown] = await w.requestDestinationPreview(id, {{}});
                const options = named({{ ...shown, {change} }});
                const error = await refused(w.payRequest(id, options));
                return [error, handoffs, (await w.request(id)).status];"
            ),
        )
        .await;
        let error = json!({
            "kind": "NeedsUser", "code": "destination_changed", "context": told[0]["context"],
            "field": null, "serviceCode": null, "retryAfterMs": null, "quotaLimit": null,
            "settlementBucket": null, "settlementWarning": null, "keptBatch": null,
            "refusal": told[0]["refusal"], "publicFailures": [],
        });
        assert_eq!(told, json!([error, [], "Open"]), "{change}");
        assert_eq!(error["refusal"]["ref"], Value::Null);
    }
}

/// A wallet whose payment of the request meets the refusal with `code`, which a user may confirm.
async fn refused_with(code: &str) -> (World, JsValue) {
    let pays = format!("() => ({PAID})");
    match code {
        "blocked" => {
            let (world, wallet) = wallet().await;
            on_page(&world, &wallet, "await w.block(id.payee);").await;
            (world, wallet)
        }
        "transfer" => {
            let transfer = "{ transfer: () => ({ asset: 'btc', value: '0.002' }) }";
            let (world, driver) = paying(&pays, transfer).await;
            (world, page(driver))
        }
        "priced_by_rate" => {
            let (mut world, driver) = paying(&pays, "{}").await;
            let payer = world.payer.identity().public();
            world.request = in_time(send(&mut world.shop, payer, priced_draft())).await;
            in_time(driver.receive()).await.unwrap();
            (world, page(driver))
        }
        "held_after_restore" => {
            let (world, wallet) = wallet().await;
            world.miss_a_message();
            on_page(&world, &wallet, "await w.receive();").await;
            (world, wallet)
        }
        "may_be_paid" => {
            // The method still has the payment that the user says has failed.
            let pending_first =
                format!("() => handoffs.length === 1 ? {{ status: 'Pending' }} : {PAID}");
            let history = "{ payment: () => ({ status: 'Pending' }) }";
            let (world, driver) = paying(&pending_first, history).await;
            let first = driver.pay_request(world.request, PayOptions::default());
            let first = in_time(first).await.unwrap().outcome.unwrap();
            in_time(say_it_failed(&driver, first.attempt_id())).await;
            (world, page(driver))
        }
        other => panic!("{other}"),
    }
}

#[wasm_bindgen_test]
async fn test_exports_each_refusal_a_user_may_confirm_is_paid_once_confirmed() {
    for (code, evidence, told_by) in [
        ("blocked", "Blocked", "destination"),
        ("transfer", "Transfer", "destination"),
        ("priced_by_rate", "PricedByRate", "destination"),
        ("held_after_restore", "HeldAfterRestore", "preview"),
        // The preview asks the method nothing.
        ("may_be_paid", "MayBePaid", "payment"),
    ] {
        let (world, wallet) = refused_with(code).await;
        let told = on_page(
            &world,
            &wallet,
            &format!(
                "const confirmed = [];
                const preview = () => w.requestDestinationPreview(id, {{ confirmed }});
                let refusal;
                if ('{told_by}' === 'preview') {{
                    ({{ refusal }} = await refused(preview()));
                    confirmed.push(refusal.ref);
                }}
                const [shown] = await preview();
                refusal ??= shown.confirmations[0];
                const earlier = handoffs.length;
                const error = await refused(w.payRequest(id, named(shown)));
                refusal ??= error.refusal;
                const refusedFor = handoffs.length - earlier;
                const {{ outcome }} = await w.payRequest(id, named(shown, refusal.ref));
                return {{
                    refusal, error, refusedFor, outcome, paidFor: handoffs.slice(earlier),
                    status: (await w.request(id)).status,
                    shown: shown.confirmations.length,
                }};"
            ),
        )
        .await;
        let refusal = &told["refusal"];
        assert_eq!(refusal["code"], code, "{refusal}");
        assert!(refusal["ref"].is_string(), "{refusal}");
        assert_eq!(refusal["attemptFailed"], false);
        assert_eq!(refusal["evidence"]["kind"], evidence);
        let shown = u32::from(told_by == "destination");
        assert_eq!(told["shown"], shown, "{code}");
        // The payment is refused with the same one, and the method isn't given it.
        let error = &told["error"];
        assert_eq!((&error["code"], &error["refusal"]), (&json!(code), refusal));
        assert_eq!(told["refusedFor"], 0, "{code}");
        assert_eq!(told["outcome"]["kind"], "Paid", "{code}: {told}");
        assert_eq!(told["paidFor"], json!([told["outcome"]["attemptId"]]));
        assert_eq!(told["status"], "Paid");
    }
}

#[wasm_bindgen_test]
async fn test_exports_confirmation_of_one_refusal_lifts_no_other() {
    let (world, wallet) = refused_with("transfer").await;
    let told = on_page(
        &world,
        &wallet,
        "await w.block(id.payee);
        const [shown] = await w.requestDestinationPreview(id, {});
        const refs = Object.fromEntries(shown.confirmations.map((c) => [c.code, c.ref]));
        const pay = (...confirmed) => w.payRequest(id, named(shown, ...confirmed));
        const codes = [
            (await refused(pay(refs.blocked))).code, (await refused(pay(refs.transfer))).code,
        ];
        const unpaid = handoffs.length;
        const { outcome } = await pay(refs.transfer, refs.blocked);
        return [codes, unpaid, outcome.kind, handoffs.length];",
    )
    .await;
    assert_eq!(told, json!([["transfer", "blocked"], 0, "Paid", 1]));
}

/// A wallet with a request that names no endpoint, of a payee with the public endpoint
/// [`PUBLIC_PAYLOAD`]. The page finds the payload that its payment method was given in `paidTo`.
async fn asked_for_any_endpoint() -> (World, JsValue) {
    let pays = format!("({{ payload }}) => {{ globalThis.paidTo = payload; return {PAID}; }}");
    let (mut world, driver) = paying(&pays, "{}").await;
    in_time(world.ask_for_any_endpoint()).await;
    in_time(driver.receive()).await.unwrap();
    (world, page(driver))
}

#[wasm_bindgen_test]
async fn test_exports_destination_is_paid_by_the_public_endpoints_it_was_previewed_with() {
    let (mut world, wallet) = asked_for_any_endpoint().await;
    let told = on_page(
        &world,
        &wallet,
        "const [shown] = await w.requestDestinationPreview(id, { publicEndpoints: true });
        // The payee gave the wallet no endpoint in private.
        const asPrivate = { ...shown, publicEndpoints: false };
        const error = await refused(w.payRequest(id, named(asPrivate)));
        return [shown, error.code, handoffs.length];",
    )
    .await;
    let shown = &told[0];
    assert_eq!(shown["payload"], PUBLIC_PAYLOAD);
    assert_eq!(shown["publicEndpoints"], true);
    assert_eq!(told, json!([shown, "waiting_for_list", 0]));

    // The user approved an endpoint that the payee then replaces.
    let replaced = "lnbc1replaced";
    in_time(world.publish_endpoint(replaced)).await;
    let told = on_page(
        &world,
        &wallet,
        &format!(
            "const {{ kind, code, refusal }} = await refused(w.payRequest(id, named({shown})));
            const unpaid = [handoffs.length, (await w.request(id)).status];
            const [now] = await w.requestDestinationPreview(id, {{ publicEndpoints: true }});
            const {{ outcome }} = await w.payRequest(id, named(now));
            return [[kind, code, refusal.ref], unpaid, now.payload, outcome.kind, paidTo,
                handoffs.length];"
        ),
    )
    .await;
    let expected = json!([
        ["NeedsUser", "public_endpoint_changed", null],
        [0, "Open"],
        replaced,
        "Paid",
        replaced,
        1
    ]);
    assert_eq!(told, expected);
}

#[wasm_bindgen_test]
async fn test_exports_payee_its_dispatch_does_not_confirm_is_paid_once_the_user_says_so() {
    let (world, wallet) = asked_for_any_endpoint().await;
    world.lose_payee_dispatch();
    let told = on_page(
        &world,
        &wallet,
        "const choices = { publicEndpoints: true };
        const goesOn = { unconfirmedIdentity: true };
        const errors = [await refused(w.requestDestinationPreview(id, choices))];
        const [shown] = await w.requestDestinationPreview(id, { ...choices, ...goesOn });
        // What the user said for the preview doesn't count for the payment.
        errors.push(await refused(w.payRequest(id, named(shown))));
        const unpaid = handoffs.length;
        const { outcome } = await w.payRequest(id, { ...named(shown), ...goesOn });
        return [errors.map(({ code, refusal }) => [code, refusal.code, refusal.ref]), unpaid,
            outcome.kind, paidTo, handoffs.length];",
    )
    .await;
    let unconfirmed = json!(["identity_unconfirmed", "identity_unconfirmed", null]);
    let expected = json!([[unconfirmed, unconfirmed], 0, "Paid", PUBLIC_PAYLOAD, 1]);
    assert_eq!(told, expected);
}

#[wasm_bindgen_test]
async fn test_exports_payment_of_a_held_request_goes_on_once_the_user_confirmed() {
    // Whether the first handoff paid isn't known, and the history forgets at once.
    let forgets = "{ declaration: {
        idempotent: true, history: true, historySurvivesRestore: false, historyRetentionMs: 0,
        longestCompletionMs: 86400000, paymentTimeToleranceMs: 7200000,
    } }";
    let pays = format!(
        "() => {{
            if (handoffs.length === 1) throw new Error('lost');
            return {PAID};
        }}"
    );
    let (world, driver) = paying(&pays, forgets).await;
    let wallet = page(driver);
    let told = on_page(
        &world,
        &wallet,
        "const [shown] = await w.requestDestinationPreview(id, {});
        return (await w.payRequest(id, named(shown))).outcome.kind;",
    )
    .await;
    assert_eq!(told, "Pending");
    world.miss_a_message();
    let told = on_page(
        &world,
        &wallet,
        "await w.receive();
        const [waiting] = await w.resumePayments();
        const [{ held, status }] = (await w.requests()).entries;
        const earlier = handoffs.length;
        const confirmed = await w.confirmPossiblyCancelled(id, held.ref);
        const released = [(await w.request(id)).held, handoffs.length];
        const [paid] = await w.resumePayments();
        return [waiting.kind, held.code, status, earlier, confirmed === undefined, released,
            paid.kind, handoffs.length, new Set(handoffs).size];",
    )
    .await;
    let expected = json!([
        "Uncertain",
        "held_after_restore",
        "BeingPaidHere",
        1,
        true,
        [null, 1],
        "Paid",
        2,
        1
    ]);
    assert_eq!(told, expected);
}

#[wasm_bindgen_test]
async fn test_exports_only_the_hold_shown_now_is_confirmed_as_possibly_cancelled() {
    let (world, wallet) = refused_with("blocked").await;
    let told = on_page(
        &world,
        &wallet,
        "const [shown] = await w.requestDestinationPreview(id, {});
        const other = shown.confirmations[0];
        const error = await refused(w.confirmPossiblyCancelled(id, other.ref));
        return [other.code, error.kind, error.field];",
    )
    .await;
    assert_eq!(told, json!(["blocked", "InvalidInput", "ref"]));

    let (world, wallet) = refused_with("held_after_restore").await;
    let held = on_page(&world, &wallet, "return (await w.request(id)).held.ref;").await;
    world.miss_a_message();
    let told = on_page(
        &world,
        &wallet,
        &format!(
            "await w.receive();
            const {{ code, refusal }} = await refused(w.confirmPossiblyCancelled(id, {held}));
            const now = (await w.request(id)).held;
            await w.confirmPossiblyCancelled(id, refusal.ref);
            return [code, refusal.ref === {held}, refusal.ref === now.ref,
                (await w.request(id)).held];"
        ),
    )
    .await;
    assert_eq!(told, json!(["held_after_restore", false, true, null]));
}

#[wasm_bindgen_test]
async fn test_exports_recurring_request_is_not_found_and_gives_no_hold_to_confirm() {
    let (mut world, driver) = paying(&format!("() => ({PAID})"), "{}").await;
    let payer = world.payer.identity().public();
    world.request = in_time(send(&mut world.shop, payer, recurring_draft())).await;
    in_time(driver.receive()).await.unwrap();
    world.miss_a_message();
    let told = on_page(
        &world,
        &page(driver),
        "await w.receive();
        // The one-time request, whose hold has the only `ref` a page gets.
        const [{ held }] = (await w.requests()).entries;
        const error = await refused(w.confirmPossiblyCancelled(id, held.ref));
        return [held.code, error.code, error.refusal?.ref ?? null];",
    )
    .await;
    assert_eq!(told, json!(["held_after_restore", "not_found", null]));
}

#[wasm_bindgen_test]
async fn test_exports_reference_the_wallet_did_not_give_confirms_nothing() {
    let (world, other) = refused_with("blocked").await;
    let of_another = on_page(
        &world,
        &other,
        "const [shown] = await w.requestDestinationPreview(id, {});
        return shown.confirmations[0].ref;",
    )
    .await;
    let (world, wallet) = refused_with("blocked").await;
    for reference in [of_another, json!(bytes_text(&[9; 16])), json!("blocked")] {
        let told = on_page(
            &world,
            &wallet,
            &format!(
                "const [shown] = await w.requestDestinationPreview(id, {{}});
                const known = shown.confirmations[0].ref;
                const pay = (...refs) => refused(w.payRequest(id, named(shown, ...refs)));
                const preview = refused(
                    w.requestDestinationPreview(id, {{ confirmed: [{reference}] }}));
                const errors = [await pay({reference}), await pay(known, {reference}),
                    await preview];
                return [errors.map(({{ kind, field }}) => [kind, field]), handoffs];"
            ),
        )
        .await;
        let named = json!(["InvalidInput", "confirmed"]);
        assert_eq!(told, json!([[named, named, named], []]), "{reference}");
    }
}

#[wasm_bindgen_test]
async fn test_exports_feed_read_keeps_a_refusal_for_its_own_wallet() {
    let (world, driver) = paying(&format!("() => ({PAID})"), "{}").await;
    let wallet = JsWallet::new(driver);
    let refusal = may_be_paid(PaymentDoubt::default());
    js("globalThis.reads = []");
    let on_read = js("(read) => { reads.push(read); return true; }").unchecked_into();
    let mut hand = wallet.hand_reads(on_read);
    let read = Err(WalletError::from(PaykitError::from(refusal)));
    assert!(in_time(hand(read)).await);

    let pay = "const [shown] = await w.requestDestinationPreview(id, {});
        const { ref } = reads[0].error.refusal;
        const told = await w.payRequest(id, named(shown, ref)).catch((error) => error);
        return [told.field ?? null, told.outcome?.kind ?? null, handoffs.length];";
    let told = on_page(&world, &wallet.into(), pay).await;
    assert_eq!(told, json!([null, "Paid", 1]));
    let (world, another) = self::wallet().await;
    let told = on_page(&world, &another, pay).await;
    assert_eq!(told, json!(["confirmed", null, 0]));
}

#[wasm_bindgen_test]
async fn test_exports_method_without_a_history_is_given_no_payment() {
    let declares = "{ declaration: {
        idempotent: true, history: false, historySurvivesRestore: false,
        longestCompletionMs: 86400000, paymentTimeToleranceMs: 7200000,
    } }";
    let (world, driver) = paying(&format!("() => ({PAID})"), declares).await;
    let told = on_page(
        &world,
        &page(driver),
        &format!(
            "const errors = [await refused(w.requestDestinationPreview(id, {{}})),
                await refused(w.payRequest(id, named({})))];
            return [errors.map(({{ kind }}) => kind), errors[1].publicFailures, handoffs,
                (await w.request(id)).status];",
            a_destination()
        ),
    )
    .await;
    let kind = "PaymentMethodWithoutLookup";
    assert_eq!(told, json!([[kind, kind], [], [], "Open"]));
}

/// A payment method that answers once the page calls `globalThis.answer`.
const ANSWERS_LATER: &str = "() => new Promise((resolve) => { globalThis.answer = resolve; })";

#[wasm_bindgen_test]
async fn test_exports_two_payments_of_one_request_hand_off_once() {
    // The second is made while the first waits for its turn, or for the method.
    for waits in ["", "await until(() => handoffs.length === 1);"] {
        let (world, driver) = paying(ANSWERS_LATER, "{}").await;
        let told = on_page(
            &world,
            &page(driver),
            &format!(
                "const [shown] = await w.requestDestinationPreview(id, {{}});
                const pay = () => w.payRequest(id, named(shown));
                const first = pay();
                {waits}
                const error = await refused(pay());
                answer({PAID});
                const {{ outcome }} = await first;
                const again = await refused(pay());
                return [error.code, error.publicFailures, outcome.kind, again.code,
                    handoffs.length];"
            ),
        )
        .await;
        let expected = json!(["payment_in_progress", [], "Paid", "already_paid", 1]);
        assert_eq!(told, expected, "{waits}");
    }
}

#[wasm_bindgen_test]
async fn test_exports_payment_made_but_not_recorded_is_told_paid_unreported() {
    let (world, driver) = paying(ANSWERS_LATER, "{}").await;
    let wallet = page(driver);
    let told = on_page(
        &world,
        &wallet,
        "const [shown] = await w.requestDestinationPreview(id, {});
        globalThis.paying = w.payRequest(id, named(shown));
        await until(() => handoffs.length === 1);
        // The wallet goes on with this call, and the payment waits outside it.
        const [{ stage, paidByMethod }] = await w.payments();
        return [stage, paidByMethod];",
    )
    .await;
    assert_eq!(told, json!(["Paying", false]));
    // The store takes no write as the wallet records the answer.
    world.store.fail_put_once(b"");
    let told = on_page(
        &world,
        &wallet,
        &format!(
            "answer({PAID});
            const result = await paying;
            const unrecorded = (await w.payments())[0].paidByMethod;
            // It is never given to the method again, and recorded later.
            const resumed = await w.resumePayments();
            return [result, handoffs, unrecorded, resumed.map(({{ kind }}) => kind),
                (await w.request(id)).status, handoffs.length];"
        ),
    )
    .await;
    let attempt = &told[1][0];
    let outcome = json!({ "kind": "PaidUnreported", "attemptId": attempt, "paid": "Yes" });
    let result = json!({ "outcome": outcome, "publicFailures": [] });
    assert_eq!(told, json!([result, [attempt], false, ["Paid"], "Paid", 1]));
}

#[wasm_bindgen_test]
async fn test_exports_payment_that_was_handed_off_resolves_whatever_became_of_it() {
    for (pay, outcome, status) in [
        ("() => ({ status: 'Failed' })", "Failed", "Open"),
        (
            "async () => { throw { code: 'NotSubmitted' }; }",
            "Failed",
            "Open",
        ),
        ("() => ({ status: 'Pending' })", "Pending", "BeingPaidHere"),
        (
            "() => { throw new Error('hidden'); }",
            "Pending",
            "BeingPaidHere",
        ),
        ("() => undefined", "Pending", "BeingPaidHere"),
    ] {
        let (world, driver) = paying(pay, "{}").await;
        let told = on_page(
            &world,
            &page(driver),
            "const [shown] = await w.requestDestinationPreview(id, {});
            const result = await w.payRequest(id, named(shown));
            return [result, handoffs, (await w.request(id)).status];",
        )
        .await;
        assert_eq!(told[0]["outcome"]["kind"], outcome, "{pay}: {told}");
        let paid = if outcome == "Failed" { "No" } else { "Maybe" };
        assert_eq!(told[0]["outcome"]["paid"], paid, "{pay}");
        assert_eq!(told[1], json!([told[0]["outcome"]["attemptId"]]));
        assert_eq!(told[2], status, "{pay}");
        assert!(!told.to_string().contains("hidden"), "{told}");
    }
}

#[wasm_bindgen_test]
async fn test_exports_outcome_comes_again_until_it_is_acknowledged() {
    let history = "{ payment: () => globalThis.listed ?? null }";
    js("globalThis.listed = { status: 'Pending' }");
    let (world, driver) = paying("() => ({ status: 'Pending' })", history).await;
    let told = on_page(
        &world,
        &page(driver),
        &format!(
            "const [shown] = await w.requestDestinationPreview(id, {{}});
            const {{ outcome: pending }} = await w.payRequest(id, named(shown));
            const told = [pending, await w.paymentOutcomes(), await w.resumePayments()];
            // That of another payment ends nothing.
            const other = {{ ...pending, attemptId: 'A'.repeat(22) }};
            await w.acknowledgePaymentOutcome(other);
            told.push(await w.paymentOutcomes());
            const ended = await w.acknowledgePaymentOutcome(pending);
            told.push(ended === undefined, await w.resumePayments());
            // What comes after it is another outcome.
            globalThis.listed = {PAID};
            const [paid] = await w.resumePayments();
            told.push(paid.kind, (await w.paymentOutcomes()).length);
            await w.acknowledgePaymentOutcome(pending);
            told.push((await w.paymentOutcomes()).length);
            const {{ proofMessageId, ...without }} = paid;
            told.push((await refused(w.acknowledgePaymentOutcome(without))).field);
            await w.acknowledgePaymentOutcome(paid);
            told.push(await w.paymentOutcomes(), (await w.payments())[0].paidByMethod,
                handoffs.length);
            return told;"
        ),
    )
    .await;
    js("globalThis.listed = undefined");
    let pending = &told[0];
    assert_eq!(pending["kind"], "Pending");
    let waiting = json!([pending]);
    let expected = json!([
        pending,
        waiting,
        waiting,
        waiting,
        true,
        [],
        "Paid",
        1,
        1,
        "outcome",
        [],
        true,
        1
    ]);
    assert_eq!(told, expected);
}

#[wasm_bindgen_test]
async fn test_exports_request_the_user_answers_is_over() {
    for (answers, status) in [
        ("rejectRequest", "Rejected"),
        ("cancelRequest", "Cancelled"),
    ] {
        for (reason, told_why) in [
            ("", None),
            (", 'sold out'", Some("sold out")),
            (", null", None),
        ] {
            let (mut world, wallet) = wallet().await;
            let told = on_page(
                &world,
                &wallet,
                &format!(
                    "const message = await w.{answers}(id{reason});
                    const {{ kind }} = await w.messageDelivery(message);
                    const {{ status, stoppedBy }} = await w.request(id);
                    const again = await refused(w.{answers}(id));
                    const preview = await refused(w.requestDestinationPreview(id, {{}}));
                    return [kind, status, stoppedBy, again.code, preview.code];"
                ),
            )
            .await;
            let code = status.to_lowercase();
            assert_eq!(told, json!(["Accepted", status, "Payer", code, code]));
            assert_eq!(in_time(received(&mut world.shop)).await.len(), 1);
            let asked = in_time(world.shop.payee_activity()).await.unwrap();
            assert_eq!(asked[0].stop_reason.as_deref(), told_why, "{answers}");
        }
    }
}

#[wasm_bindgen_test]
async fn test_exports_receipt_is_listed_with_what_it_is_for() {
    let (mut world, wallet) = wallet().await;
    let paid = on_page(
        &world,
        &wallet,
        "const [shown] = await w.requestDestinationPreview(id, {});
        await w.payRequest(id, named(shown));
        return [await w.receipts(), handoffs[0]];",
    )
    .await;
    let list = |entries: Value| json!({ "entries": entries, "leftOut": 0, "notLoaded": 0, "complete": true });
    assert_eq!(paid[0], list(json!([])));
    let attempt = AttemptId::parse(paid[1].as_str().unwrap()).unwrap();
    let proof = json!({ "preimage": "00" }).as_object().unwrap().clone();
    let receipt = world.confirm_payment(&attempt, proof, ReceiptDetails::new());
    in_time(receipt).await;
    let told = on_page(
        &world,
        &wallet,
        "await w.receive();
        const other = { ...id, requestHash: 'A'.repeat(43) };
        return [(await w.receipts()), (await w.requestReceipts(id)),
            (await w.requestReceipts(other)), (await w.request(id)).receipt];",
    )
    .await;
    let receipt = &told[3];
    assert_eq!(receipt["attemptId"], paid[1]);
    assert_eq!(receipt["requestHash"], id_of(&world)["requestHash"]);
    let one = list(json!([receipt]));
    assert_eq!(told, json!([one, one, list(json!([])), receipt]));
}
