//! The host's side of the feed loop ([`Driver::follow_feed`](crate::driver::Driver::follow_feed)):
//! the callback that takes each read, and the signal that stops the loop.

use futures_channel::oneshot;
use js_sys::{Function, Promise};
use paykit_browser::send::run_local;
use pubky_dispatch_client::transport::BoxFuture;
use serde::Serialize;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::AbortSignal;

use crate::error::WalletError;
use crate::views::js::js_value;

/// Give `read` to the host's `on_read`, and tell whether the host took it: it answered `true`, or a
/// promise of it. Any other answer and every error say no.
///
/// The callback is called before this returns, and the future only waits for its answer: a loop that
/// was stopped during the read drops that future, and the host still gets the read.
///
/// The loop waits for the callback without the wallet, so the callback may call the wallet and
/// await that, also before it returns. No other callback may.
pub fn hand_over(on_read: &Function, read: &impl Serialize) -> BoxFuture<'static, bool> {
    let returned = js_value(read).and_then(|read| on_read.call1(&JsValue::UNDEFINED, &read));
    // Made now too: it listens to the promise, so one that rejects later is never unhandled.
    let answer = returned.map(|returned| JsFuture::from(Promise::resolve(&returned)));
    let answered = run_local(async move { answer?.await });
    Box::pin(
        async move { matches!(answered.await, Ok(Ok(taken)) if taken.as_bool() == Some(true)) },
    )
}

/// Ends once the host's `AbortSignal` is aborted, and never without a signal (`undefined` or
/// `null`).
///
/// # Errors
///
/// [`WalletError::InvalidInput`] for any other value.
pub fn until_aborted(signal: &JsValue) -> Result<BoxFuture<'static, ()>, WalletError> {
    if signal.is_undefined() || signal.is_null() {
        return Ok(Box::pin(std::future::pending()));
    }
    let signal = signal.dyn_ref::<AbortSignal>();
    let signal = signal.ok_or(WalletError::InvalidInput { field: "signal" })?;
    if signal.aborted() {
        return Ok(Box::pin(std::future::ready(())));
    }
    let (abort, aborted) = oneshot::channel();
    let listener = Listener::new(signal.clone(), abort);
    let aborted = run_local(async move {
        let _listener = listener;
        // The listener holds the sender, so it isn't dropped before this ends.
        let _ = aborted.await;
    });
    Ok(Box::pin(async move {
        let _ = aborted.await;
    }))
}

/// A listener for the signal's `abort`, removed again when dropped.
struct Listener {
    signal: AbortSignal,
    on_abort: Closure<dyn FnMut()>,
}

impl Listener {
    fn new(signal: AbortSignal, abort: oneshot::Sender<()>) -> Self {
        // The signal is aborted at most once.
        let on_abort = Closure::once(move || {
            let _ = abort.send(());
        });
        // Adding and removing a listener fail only for arguments of the wrong type.
        let _ = signal
            .add_event_listener_with_callback("abort", Closure::as_ref(&on_abort).unchecked_ref());
        Self { signal, on_abort }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.signal.remove_event_listener_with_callback(
            "abort",
            Closure::as_ref(&self.on_abort).unchecked_ref(),
        );
    }
}
