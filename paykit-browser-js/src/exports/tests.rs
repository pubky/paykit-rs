//! What the tests of the exports share. They call them with plain JavaScript values, under Node.

use std::future::Future;

use serde_json::Value;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use super::*;
use crate::host::tests::js;
use crate::host::WorkerRuntime;
use crate::runtime::within;

/// What `call` gives. It fails after half a minute: Node ends without an error once nothing but an
/// unanswered promise is left.
pub(super) async fn in_time<T>(call: impl Future<Output = T>) -> T {
    // Boxed: some are too large for the stack of a debug build.
    let told = within(&WorkerRuntime, 30_000, Box::pin(call)).await;
    told.expect("it never ends")
}

/// What the JavaScript `body`, an async function's, returns, [`in_time`]. `w` is `given` there,
/// `refused(call)` the error a call rejects with, and `until(done)` waits until `done` answers
/// true. Whatever comes from the package is cloned on the way, as for a message to another thread.
/// `undefined` comes as the text `"undefined"`, to tell it from `null`.
pub(super) async fn run(given: &JsValue, body: &str) -> Value {
    let run: js_sys::Function = js(&format!(
        "async (w) => {{
            const refused = async (call) => {{
                try {{ await call; }} catch (error) {{ return structuredClone(error); }}
                throw new Error('it is answered');
            }};
            const until = async (done) => {{
                for (let n = 0; n < 2000; n += 1) {{
                    if (await done()) return;
                    await new Promise((resolve) => setTimeout(resolve, 1));
                }}
                throw new Error('it never is');
            }};
            const told = structuredClone(await (async () => {{ {body} }})());
            return JSON.stringify(told, (_, v) => v === undefined ? 'undefined' : v);
        }}"
    ))
    .unchecked_into();
    let told = run.call1(&JsValue::UNDEFINED, given).unwrap();
    let told = resolved(told.unchecked_into()).await;
    serde_json::from_str(&told.as_string().unwrap()).unwrap()
}

/// The value itself that `promise` resolves with, such as a wallet.
pub(super) async fn resolved(promise: Promise) -> JsValue {
    let told = in_time(JsFuture::from(promise)).await;
    told.unwrap_or_else(|thrown| panic!("{thrown:?}"))
}

/// What `promise` resolves with.
pub(super) async fn told(promise: Promise) -> Value {
    run(&promise.into(), "return await w;").await
}

/// The error `promise` rejects with.
pub(super) async fn refused(promise: Promise) -> Value {
    run(&promise.into(), "return await refused(w);").await
}
