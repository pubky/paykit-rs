//! Asking for payments, by JavaScript calls alone.

use std::sync::Arc;

use js_sys::Reflect;
use paykit_sdk::{AppScopes, PaykitConfig};
use pubky_dispatch_client::store::MemoryStore;
use pubky_dispatch_client::testing::START_MS;
use serde_json::{json, Value};
use wasm_bindgen_test::wasm_bindgen_test;

use super::super::tests::payer;
use super::*;
use crate::driver::Driver;
use crate::exports::tests::{in_time, run};
use crate::host::tests::{js, rail};
use crate::host::WorkerRuntime;
use crate::input::pubky_id_text;
use crate::own_dispatch::OwnDispatch;
use crate::test_world::{join, World, BOLT11, PAYLOAD};

/// The payment method of a payer, which pays at once. Each payment has its attempt in the proof.
const PAYS: &str = "{ pay: ({ attemptId }) => ({
    status: 'Paid', proofJson: JSON.stringify({ attemptId }), paidAtMs: 1767225600000,
}) }";

/// The payment method of a payee, which confirms every payment and names its settlement.
const CONFIRMS: &str = "{
    verify: () => 1767225600000,
    settlementId: (identifier, proofJson) => JSON.parse(proofJson).attemptId,
}";

/// What the pages share, where `payer` and `shop` are wallets. `received(wallet, done)` reads until
/// `done` answers true, as the sender of a message is looked up beside the reads. `order(reference,
/// members)` is a draft. `ask(reference)` has the payer receive a request and gives its `id`,
/// `pay(id)` has them pay it and the shop receive the proof, `entry(id)` is its entry in the shop's
/// list, and `paid(reference)` does it all.
const PAGE: &str = "
    const { payer, shop, to } = w;
    const order = (paymentReference, members) => ({
        amount: { asset: 'btc', value: '0.002' }, paymentReference,
        destination: {
            kind: 'Endpoints',
            endpoints: [{ identifier: 'btc-lightning-bolt11', payload: 'lnbc1invoice' }],
        },
        ...members,
    });
    const received = (wallet, done) => until(async () => {
        await wallet.receive();
        return done();
    });
    const asked = (id) => received(payer, async () => (await payer.requests()).entries
        .some(({ id: { requestHash } }) => requestHash === id.requestHash));
    const ask = async (reference) => {
        const { request } = await shop.sendRequest(to, order(reference));
        await shop.flush();
        await asked(request);
        return request;
    };
    const pay = async (id) => {
        const [destination] = await payer.requestDestinationPreview(id, {});
        const { outcome } = await payer.payRequest(id, { destination });
        await payer.flush();
        await received(shop, async () => (await entry(id)).status === 'ProofReceived');
        return outcome;
    };
    const entry = async (id) => (await shop.payeeActivity()).entries
        .find(({ requestHash }) => requestHash === id.requestHash);
    const paid = async (reference) => {
        const id = await ask(reference);
        await pay(id);
        return entry(id);
    };
    const kinds = async (wallet) => (await wallet.notices()).map(({ kind }) => kind);
";

/// A payer's wallet, and that of an app of the payee whose payment method has `members`. Both send
/// nothing inside their calls, as outside of tests.
async fn page(members: &str) -> (World, JsValue) {
    let (world, payer) = payer(PAYS).await;
    let apart = payer.call(|wallet| {
        Box::pin(async {
            wallet.send_apart(true);
            Ok(())
        })
    });
    in_time(apart).await.unwrap();

    let rail = Arc::new(rail(members));
    let router = Arc::clone(&world.router) as Arc<_>;
    let mut env = world.payee.env_with(Arc::new(MemoryStore::new()), router);
    let own_dispatch = OwnDispatch::before(&mut env);
    let joined = join(
        &world.payee,
        env,
        PaykitConfig::default(),
        AppScopes::new().request(),
        Arc::clone(&rail) as Arc<_>,
        Arc::new(WorkerRuntime),
    );
    let mut shop = in_time(joined).await;
    shop.send_apart(true);
    let shop = Driver::start(shop, rail, own_dispatch);

    let page = js("{}");
    let to = pubky_id_text(&world.payer.identity().public());
    for (name, value) in [
        ("payer", JsWallet::new(payer).into()),
        ("shop", JsWallet::new(shop).into()),
        ("to", JsValue::from(to)),
    ] {
        Reflect::set(&page, &name.into(), &value).unwrap();
    }
    (world, page)
}

/// What `body` returns, with the names of [`PAGE`].
async fn on_page(page: &JsValue, body: &str) -> Value {
    run(page, &format!("{PAGE} {body}")).await
}

#[wasm_bindgen_test]
async fn test_exports_shop_asks_for_a_payment_and_credits_it() {
    let (world, page) = page(CONFIRMS).await;
    let told = on_page(
        &page,
        "const sent = await shop.sendRequest(to, order('order-2', {
            metadataJson: '{\"item\":\"tea\"}', paymentDeadlineMs: 1767312000000,
        }));
        await shop.flush();
        const delivered = (await shop.messageDelivery(sent.messageId)).kind;
        const id = sent.request;
        const requested = await entry(id);

        await asked(id);
        const shown = (await payer.requests()).entries
            .find(({ id: { requestHash } }) => requestHash === id.requestHash);
        const outcome = await pay(id);
        const proven = await entry(id);

        const paidAtMs = await shop.verifyPayment(proven.record);
        const unchanged = (await entry(id)).status;
        const receipt = await shop.confirmPayment(proven.record, {});
        const again = await shop.confirmPayment(proven.record, {});
        await shop.flush();
        const list = await shop.payeeActivity();
        const retained = await shop.retainedPayeeReceipts();

        await payer.receive();
        const receipts = await payer.requestReceipts(id);
        return {
            sent, delivered, requested, shown, outcome, proven, paidAtMs, unchanged, receipt,
            again, list, credited: await entry(id), retained, receipts,
            shopNotices: await shop.notices(),
        };",
    )
    .await;
    let payee = pubky_id_text(&world.request.payee);
    let payer = pubky_id_text(&world.payer.identity().public());
    let id = &told["sent"]["request"];
    assert_eq!(id["payee"], payee, "{told}");
    assert_eq!(told["sent"]["delivery"]["kind"], "Queued");
    assert_eq!(told["delivered"], "Accepted");

    let mut entry = json!({
        "record": told["requested"]["record"], "payer": payer, "requestHash": id["requestHash"],
        "paymentReference": "order-2", "amount": { "asset": "btc", "value": "0.002" },
        "destination": {
            "kind": "Endpoints", "endpoints": [{ "identifier": BOLT11, "payload": PAYLOAD }],
        },
        "label": null, "attemptId": null, "status": "Requested", "stopReason": null,
        "stoppedBy": null, "divergent": false, "createdAtMs": START_MS,
        "acceptanceCreatedAtMs": null, "proposalExpiresAtMs": null,
        "paymentDeadlineMs": START_MS + 86_400_000, "acceptedEndpointIdentifiers": null,
        "conversion": null, "metadataJson": r#"{"item":"tea"}"#,
    });
    assert_eq!(told["requested"], entry);

    let shown = &told["shown"];
    assert_eq!(&shown["id"], id);
    assert_eq!(shown["amount"], entry["amount"]);
    assert_eq!(shown["paymentReference"], "order-2");
    assert_eq!(shown["metadataJson"], entry["metadataJson"]);
    assert_eq!(told["outcome"]["kind"], "Paid");

    entry["status"] = json!("ProofReceived");
    entry["attemptId"] = told["outcome"]["attemptId"].clone();
    entry["acceptanceCreatedAtMs"] = told["proven"]["acceptanceCreatedAtMs"].clone();
    assert_eq!(told["proven"], entry);
    assert_eq!(told["paidAtMs"], START_MS);
    assert_eq!(told["unchanged"], "ProofReceived");

    assert!(told["receipt"].is_string(), "{told}");
    assert_eq!(told["again"], told["receipt"]);
    entry["status"] = json!("Receipted");
    assert_eq!(told["credited"], entry);
    assert_eq!(told["shopNotices"], json!([]));

    // The other entry is of the request the world began with.
    let list = &told["list"];
    assert_eq!(list["entries"].as_array().unwrap().len(), 2);
    let counts = json!({
        "entries": list["entries"], "leftOut": 0, "notLoaded": 0, "complete": true,
        "recurringLeftOut": 0,
    });
    assert_eq!(list, &counts);

    let receipt = &told["retained"][0]["receipt"];
    let retained = json!([{
        "record": entry["record"],
        "receipt": {
            "messageId": told["receipt"], "sender": payee, "acceptedAtMs": null,
            "certificateBody": receipt["certificateBody"],
            "certificateSignature": receipt["certificateSignature"],
            "plaintext": receipt["plaintext"],
        },
    }]);
    assert_eq!(told["retained"], retained);
    let receipts = told["receipts"]["entries"].as_array().unwrap();
    assert_eq!(receipts.len(), 1, "{told}");
    assert_eq!(told["receipts"]["complete"], true);
}

#[wasm_bindgen_test]
async fn test_exports_request_that_is_refused_is_not_made() {
    let (_world, page) = page(CONFIRMS).await;
    let told = on_page(
        &page,
        "const long = JSON.stringify({ note: 'a'.repeat(20000) });
        const error = await refused(shop.sendRequest(to, order('order-2', { metadataJson: long })));
        const unable = await refused(payer.sendRequest(to, order('order-2')));
        await shop.flush();
        await payer.receive();
        const references = (await shop.payeeActivity()).entries
            .map(({ paymentReference }) => paymentReference);
        return [error.code, unable.code, references, (await payer.requests()).entries.length];",
    )
    .await;
    assert_eq!(
        told,
        json!(["message_too_large", "scope_missing", ["order-1"], 1])
    );
}

#[wasm_bindgen_test]
async fn test_exports_sent_request_is_cancelled_with_a_reason() {
    let (_world, page) = page(CONFIRMS).await;
    let told = on_page(
        &page,
        "const ends = [];
        for (const reason of ['sold out', null, undefined]) {
            const id = await ask('order-2');
            const { record } = await entry(id);
            const message = await shop.cancelSentRequest(record, reason);
            await shop.flush();
            await payer.receive();
            const { status, stopReason, stoppedBy } = await payer.request(id);
            const again = await refused(shop.cancelSentRequest(record));
            ends.push([typeof message, status, stopReason, stoppedBy, (await entry(id)).status,
                again.code]);
        }
        const unknown = await refused(shop.cancelSentRequest('A'.repeat(43)));
        return [ends, unknown.code];",
    )
    .await;
    let end = |reason: Value| {
        json!([
            "string",
            "Cancelled",
            reason,
            "Payee",
            "Cancelled",
            "cancelled"
        ])
    };
    let ends = [end(json!("sold out")), end(Value::Null), end(Value::Null)];
    assert_eq!(told, json!([ends, "not_found"]));
}

#[wasm_bindgen_test]
async fn test_exports_payment_the_method_does_not_confirm_is_neither_credited_nor_denied() {
    let (_world, page) = page("{}").await;
    let told = on_page(
        &page,
        "const { record } = await paid('order-2');
        const told = [await shop.verifyPayment(record), await shop.confirmPayment(record, {})];
        const [other] = (await shop.payeeActivity()).entries
            .filter(({ paymentReference }) => paymentReference === 'order-1');
        const unproven = [
            (await refused(shop.verifyPayment(other.record))).code,
            (await refused(shop.confirmPayment(other.record, {}))).code,
        ];
        const { status } = (await shop.payeeActivity()).entries
            .find((entry) => entry.record === record);
        return [told, status, await kinds(shop), await shop.retainedPayeeReceipts(), unproven];",
    )
    .await;
    let unproven = ["not_found", "not_found"];
    assert_eq!(
        told,
        json!([[null, null], "ProofReceived", [], [], unproven])
    );
}

#[wasm_bindgen_test]
async fn test_exports_one_settlement_credits_one_request() {
    // Every proof names the same settlement.
    let one = format!("{{ ...{CONFIRMS}, settlementId: () => 'AAAA' }}");
    let (_world, page) = page(&one).await;
    let told = on_page(
        &page,
        "const first = await paid('order-2');
        const second = await paid('order-3');
        const credited = await shop.confirmPayment(first.record, {});
        const told = [typeof credited];
        for (const options of [{}, { maybeCreditedConfirmed: true, unmarkedCreditConfirmed: true }]) {
            told.push(await shop.confirmPayment(second.record, options));
        }
        const notices = (await shop.notices()).map(({ kind, settlement }) => [kind, settlement.kind,
            settlement.record === second.record]);
        return [told, await shop.verifyPayment(second.record), notices,
            (await shop.retainedPayeeReceipts()).length];",
    )
    .await;
    let notice = json!(["SettlementCreditedElsewhere", "CreditedElsewhere", true]);
    assert_eq!(told, json!([["string", null, null], null, [notice], 1]));
}

#[wasm_bindgen_test]
async fn test_exports_payment_that_may_be_credited_waits_for_the_user() {
    // The method names no settlement, so nothing shows whether a payment is credited already.
    let (_world, page) = page("{ verify: () => 1767225600000 }").await;
    let told = on_page(
        &page,
        "const [first, second] = [await paid('order-2'), await paid('order-3')];
        const code = async (options) =>
            (await refused(shop.confirmPayment(first.record, options))).code;
        const told = [
            await code({}), await code({ unmarkedCreditConfirmed: true }),
            await code({ maybeCreditedConfirmed: false }),
            (await refused(shop.verifyPayment(first.record))).code,
        ];
        const before = (await shop.retainedPayeeReceipts()).length;
        const receipt = await shop.confirmPayment(first.record, { maybeCreditedConfirmed: true });
        // It was confirmed for that one payment, and that time.
        const other = (await refused(shop.confirmPayment(second.record, {}))).code;
        return [told, before, typeof receipt, other, [...new Set(await kinds(shop))]];",
    )
    .await;
    let refused = ["maybe_credited"; 4];
    assert_eq!(
        told,
        json!([refused, 0, "string", "maybe_credited", ["CreditNeedsUser"]])
    );
}

#[wasm_bindgen_test]
async fn test_exports_credit_keeps_what_its_options_say() {
    let (_world, page) = page(CONFIRMS).await;
    let told = on_page(
        &page,
        "const told = [];
        for (const options of [{ metadataJson: '{\"till\":\"2\"}' }, { storeOnly: true }]) {
            const id = await ask('order-2');
            await pay(id);
            await shop.confirmPayment((await entry(id)).record, options);
            await shop.flush();
            await payer.receive();
            const { entries } = await payer.requestReceipts(id);
            told.push(entries.map(({ metadataJson }) => metadataJson));
        }
        return [told, (await shop.retainedPayeeReceipts()).length];",
    )
    .await;
    assert_eq!(told, json!([[[r#"{"till":"2"}"#], []], 2]));
}

#[wasm_bindgen_test]
async fn test_exports_private_list_is_shared_and_withdrawn() {
    let (_world, page) = page(CONFIRMS).await;
    let told = on_page(
        &page,
        "// The payer knows the shop's app after this, so each read is the whole answer.
        const { payee } = await ask('order-2');
        const lists = async () => (await payer.receive()).events
            .filter(({ messageKind }) => messageKind === 'paykit.private_payment_list').length;
        const offer = (payload, singleUse) =>
            [{ identifier: 'btc-lightning-bolt11', payload, singleUse }];
        const told = [await shop.publishListTo(to, offer('lnbc1one', true)), await lists()];
        await shop.flush();
        told.push(await lists());
        // The same again sends nothing.
        await shop.publishListTo(to, offer('lnbc1one', true));
        await shop.flush();
        told.push(await lists());

        const changed = [...offer('lnbc1one', true),
            { identifier: 'btc-bitcoin-p2tr', payload: 'bc1two', singleUse: false }];
        const { code, refusal: { evidence } } = await refused(shop.publishListTo(to, changed));
        told.push([code, evidence]);
        await shop.flush();
        told.push(await lists());

        told.push(await shop.withdrawListFrom(to), await lists());
        await shop.flush();
        told.push(await lists());
        told.push((await refused(payer.publishListTo(payee, offer('lnbc1three', true)))).code);
        return told;",
    )
    .await;
    let void = "undefined";
    let reused = json!(["endpoint_reused", { "kind": "EndpointReused", "identifier": BOLT11 }]);
    assert_eq!(
        told,
        json!([void, 0, 1, 0, reused, 0, void, 0, 1, "scope_missing"])
    );
}
