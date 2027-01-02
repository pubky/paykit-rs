//! What the tests of the exports share. They call them with plain JavaScript values, under Node.

use serde_json::Value;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use super::*;
use crate::host::tests::js;

/// What the JavaScript `body`, an async function's, returns. `w` is `given` there, `refused(call)`
/// the error a call rejects with, and `until(done)` waits until `done` answers true. Whatever
/// comes from the package is cloned on the way, as for a message to another thread. It fails after
/// half a minute: Node ends without an error once nothing but an unanswered promise is left.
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
            let limit;
            const over = new Promise((_, reject) => {{
                limit = setTimeout(() => reject(new Error('it never ends')), 30_000);
            }});
            const told = await Promise.race([(async () => {{ {body} }})(), over]);
            clearTimeout(limit);
            return JSON.stringify(structuredClone(told)) ?? 'null';
        }}"
    ))
    .unchecked_into();
    let told = run.call1(&JsValue::UNDEFINED, given).unwrap();
    let told = JsFuture::from(Promise::from(told)).await;
    let told = told.unwrap_or_else(|thrown| panic!("{thrown:?}"));
    serde_json::from_str(&told.as_string().unwrap()).unwrap()
}

/// What `promise` resolves with.
pub(super) async fn told(promise: Promise) -> Value {
    run(&promise.into(), "return await w;").await
}

/// The error `promise` rejects with.
pub(super) async fn refused(promise: Promise) -> Value {
    run(&promise.into(), "return await refused(w);").await
}
