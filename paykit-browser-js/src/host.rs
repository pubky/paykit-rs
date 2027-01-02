//! What the host's JavaScript gives a wallet, in the worker that runs it: the Homeserver reader,
//! the payment method, the choice of the store's wrapping key, and the callback that takes what the
//! feed loop reads. `wasm32-unknown-unknown` only.
//!
//! A callback may return a promise or a plain value. Nothing of an error it throws is passed on
//! or shown: only the error's `code` is read, and compared with the codes named here. Calling the
//! wallet before a callback returns is refused ([`WalletError::Reentrant`]), except from the one of
//! the feed loop ([`hand_over`]), which the wallet doesn't wait for.

use js_sys::{Array, Function, Object, Promise, Reflect};
use paykit_browser::send::run_local;
use paykit_browser::timer::JsTimer;
use paykit_sdk::Timer;
use pubky_dispatch_client::transport::BoxFuture;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::error::WalletError;
use crate::runtime::{in_callback, Runtime};

mod environment;
mod feed;
mod homeserver;
mod method;

pub use environment::{app_env, config, open_store, wrapping_key};
pub use feed::{hand_over, until_aborted};
pub use homeserver::JsHomeserver;
pub use method::host_rail;

#[wasm_bindgen]
extern "C" {
    // A global in a worker, which has no `window`.
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    fn performance_now() -> f64;
}

/// The worker's timer, event loop and monotonic clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct WorkerRuntime;

impl Timer for WorkerRuntime {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        JsTimer.sleep(ms)
    }
}

impl Runtime for WorkerRuntime {
    fn monotonic_ms(&self) -> u64 {
        // Counted from the worker's start. The cast drops the fraction.
        performance_now() as u64
    }

    fn spawn(&self, task: BoxFuture<'static, ()>) {
        wasm_bindgen_futures::spawn_local(task);
    }
}

/// What a callback gave: its value, or what it threw.
type Given = Result<JsValue, JsValue>;

/// A function of an object the host gave.
#[derive(Clone)]
struct Callback {
    object: JsValue,
    function: Function,
}

impl Callback {
    /// The function `name` of `object`, looked up once.
    fn of(object: &JsValue, name: &'static str) -> Result<Self, WalletError> {
        let function = member(object, name).and_then(|function| function.dyn_into().ok());
        Ok(Self {
            object: object.clone(),
            function: function.ok_or(WalletError::InvalidInput { field: name })?,
        })
    }

    /// Call it and read its answer with `read`, both as the host's code.
    fn call<T>(&self, arguments: &[JsValue], read: impl FnOnce(Given) -> T) -> T {
        in_callback(|| {
            read(
                self.function
                    .apply(&self.object, &Array::from_iter(arguments)),
            )
        })
    }

    /// As [`Self::call`], for an answer that may be a promise. The function is called once the
    /// future is polled. Without an answer, `read` gets `undefined` as what was thrown.
    fn call_async<T: Send + 'static>(
        &self,
        arguments: Vec<JsValue>,
        read: impl Fn(Given) -> T + Send + 'static,
    ) -> BoxFuture<'static, T> {
        let callback = self.clone();
        Box::pin(async move {
            let given = run_local(async move {
                let returned = callback.call(&arguments, |given| given)?;
                JsFuture::from(Promise::resolve(&returned)).await
            });
            let given = given.await.unwrap_or(Err(JsValue::UNDEFINED));
            in_callback(|| read(given))
        })
    }
}

/// The member `name` of `object`, `None` when it can't be read.
fn member(object: &JsValue, name: &str) -> Option<JsValue> {
    Reflect::get(object, &name.into()).ok()
}

/// The member `name`, `None` when it is left out or null.
pub(crate) fn optional(object: &JsValue, name: &str) -> Option<JsValue> {
    member(object, name).filter(|value| !value.is_null() && !value.is_undefined())
}

/// The member `name`.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming it, when it is left out or null.
pub(crate) fn required(object: &JsValue, name: &'static str) -> Result<JsValue, WalletError> {
    optional(object, name).ok_or(WalletError::InvalidInput { field: name })
}

/// The text `name`, `None` when it is anything else.
pub(crate) fn text(object: &JsValue, name: &str) -> Option<String> {
    member(object, name)?.as_string()
}

/// The entries of an array, `None` for anything else.
pub(crate) fn list(value: &JsValue) -> Option<Vec<JsValue>> {
    Some(value.dyn_ref::<Array>()?.to_vec())
}

/// Whether what a callback threw has this `code`.
fn has_code(thrown: &JsValue, code: &str) -> bool {
    member(thrown, "code").is_some_and(|known| known.as_string().as_deref() == Some(code))
}

/// An object with these members.
fn object<const N: usize>(members: [(&str, JsValue); N]) -> JsValue {
    let object = Object::new();
    for (name, value) in members {
        // A plain new object takes every member.
        let _ = Reflect::set(&object, &name.into(), &value);
    }
    object.into()
}

#[cfg(test)]
pub(crate) mod tests;
