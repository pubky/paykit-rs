//! What the package gives JavaScript: the functions that enroll and open a wallet ([`enrollment`]),
//! and the wallet's own calls ([`wallet`]). `wasm32-unknown-unknown` only.
//!
//! Each reads its arguments, makes one call of this crate and gives its answer as a plain value
//! ([`views`](crate::views)). So everything that crosses can be posted between a worker and its
//! page, but for the host's callbacks, its stop signal and the wallet itself.
//!
//! Every export returns a promise, which rejects with an [`ErrorView`] as a plain object, and never
//! throws: an argument of the wrong form is `InvalidInput`, with the name of the argument or its
//! member in `field`. A call is in the wallet's queue before its function returns, so calls run in
//! the order they were made. One made inside a host callback, before that returns, is `Reentrant`,
//! except in the callback of [`follow_feed`](wallet::JsWallet::follow_feed).

use std::future::Future;
use std::sync::{Arc, Mutex};

use js_sys::{Promise, JSON};
use serde::Serialize;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::future_to_promise;

use crate::error::WalletError;
use crate::host::{list, text};
use crate::input;
use crate::refusals::Refusals;
use crate::runtime::refuse_reentry;
use crate::views::error::ErrorView;
use crate::views::js::js_value;

pub mod enrollment;
pub mod wallet;

/// The refusals of one wallet, which its calls share.
type SharedRefusals = Arc<Mutex<Refusals>>;

/// The promise of what `call` answers, as `view` writes it. An error comes as its view, and
/// `refusals` keeps the refusal behind it that a user may confirm.
///
/// `call` is the error of an argument, or the call that was made with them.
fn promise<T: 'static>(
    call: Result<impl Future<Output = Result<T, WalletError>> + 'static, WalletError>,
    refusals: SharedRefusals,
    view: impl FnOnce(T, &mut Refusals) -> Result<JsValue, JsValue> + 'static,
) -> Promise {
    answer(call, refusals, |told, refusals| match told {
        Ok(told) => view(told, refusals),
        Err(error) => Err(js_value(&ErrorView::new(&error, refusals))?),
    })
}

/// As [`promise`], where `view` writes the error too.
fn answer<T: 'static>(
    call: Result<impl Future<Output = Result<T, WalletError>> + 'static, WalletError>,
    refusals: SharedRefusals,
    view: impl FnOnce(Result<T, WalletError>, &mut Refusals) -> Result<JsValue, JsValue> + 'static,
) -> Promise {
    // Now: the promise's own code runs only after a callback has returned.
    let call = refuse_reentry().and(call);
    future_to_promise(async move {
        let told = match call {
            Ok(call) => call.await,
            Err(error) => Err(error),
        };
        with(&refusals, |refusals| view(told, refusals))
    })
}

/// Use `refusals`, which nothing else holds meanwhile: `call` never waits.
fn with<T>(refusals: &SharedRefusals, call: impl FnOnce(&mut Refusals) -> T) -> T {
    call(&mut refusals.lock().unwrap_or_else(|e| e.into_inner()))
}

/// The view of an answer that holds no refusal.
fn plain<T, V: Serialize>(
    view: impl FnOnce(T) -> V,
) -> impl FnOnce(T, &mut Refusals) -> Result<JsValue, JsValue> {
    |told, _| js_value(&view(told))
}

/// The view of a call that answers nothing: `undefined`.
fn nothing((): (), _: &mut Refusals) -> Result<JsValue, JsValue> {
    Ok(JsValue::UNDEFINED)
}

/// The text of the argument `field`.
fn argument(value: &JsValue, field: &'static str) -> Result<String, WalletError> {
    value.as_string().ok_or(WalletError::InvalidInput { field })
}

/// The Pubky ID that the argument `field` is.
fn pubky_id_of(value: &JsValue, field: &'static str) -> Result<[u8; 32], WalletError> {
    input::pubky_id(&argument(value, field)?, field)
}

/// The JSON text of an argument, empty for what has none. A parser of [`input`](crate::input) then
/// names what is wrong.
fn json(value: &JsValue) -> String {
    // It throws for some values, and gives `undefined` for others.
    let json = JSON::stringify(value).ok();
    json.and_then(|json| json.as_string()).unwrap_or_default()
}

/// The text of the member `field` of an argument.
fn member(object: &JsValue, field: &'static str) -> Result<String, WalletError> {
    text(object, field).ok_or(WalletError::InvalidInput { field })
}

/// The entries of the array `field`, each read with `read`.
fn entries<T>(
    array: &JsValue,
    field: &'static str,
    read: impl Fn(&JsValue) -> Result<T, WalletError>,
) -> Result<Vec<T>, WalletError> {
    let entries = list(array).ok_or(WalletError::InvalidInput { field })?;
    entries.iter().map(read).collect()
}

#[cfg(test)]
mod tests;
