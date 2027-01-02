//! Whether the user's own Dispatch answers, as the wallet's requests show it ([`OwnDispatch`]).

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use paykit_sdk::AppEnv;
use pubky_dispatch_client::app::DOC_CACHE_MS;
use pubky_dispatch_client::transport::{
    BoxFuture, FirstSend, Request, Response, TimeoutClass, Transport, TransportError,
};

use crate::input::pubky_id_text;

/// A wallet's transport, which notes whether the last request to the user's own account got an
/// answer. After one that didn't, the Dispatch is asked without the wallet before the feed is read
/// ([`Driver::follow_feed`](crate::driver::Driver::follow_feed),
/// [`Driver::receive`](crate::driver::Driver::receive)).
///
/// Each wallet has its own: [`Self::before`] puts it into what the wallet is opened on, and
/// [`Driver::start`](crate::driver::Driver::start) takes the same one.
pub struct OwnDispatch {
    inner: Arc<dyn Transport>,
    /// How the path of a request to the own account begins, once the wallet has its driver.
    account: OnceLock<String>,
    /// Why the last request to that account got no answer, `None` after an answer.
    unanswered: Mutex<Option<TransportError>>,
    /// When the own `identity.json` was last looked for, by the worker's monotonic clock
    /// ([`Self::identity_look_due`]).
    looked_ms: Mutex<Option<u64>>,
}

impl OwnDispatch {
    /// Put one before the transport of `env`. It notes nothing until the wallet has its driver.
    pub fn before(env: &mut AppEnv) -> Arc<Self> {
        let own_dispatch = Self::over(Arc::clone(&env.transport));
        env.transport = Arc::clone(&own_dispatch) as Arc<_>;
        own_dispatch
    }

    /// One that sends with `inner`.
    pub(crate) fn over(inner: Arc<dyn Transport>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            account: OnceLock::new(),
            unanswered: Mutex::default(),
            looked_ms: Mutex::default(),
        })
    }

    /// Note the requests to the account of `identity` from now on.
    pub(crate) fn belongs_to(&self, identity: &[u8; 32]) {
        let account = || format!("/v1/{}/", pubky_id_text(identity));
        self.account.get_or_init(account);
    }

    /// Why the last request to the own account got no answer, `None` if it got one.
    pub(crate) fn unanswered(&self) -> Option<TransportError> {
        self.noted().clone()
    }

    /// Whether the Homeserver is to be asked at `now_ms` if the account goes on at another Dispatch.
    /// If so, that counts as done, whatever comes of it: the next time is [`DOC_CACHE_MS`] later.
    pub(crate) fn identity_look_due(&self, now_ms: u64) -> bool {
        let mut looked_ms = self.looked_ms.lock().unwrap_or_else(|e| e.into_inner());
        let due = looked_ms.is_none_or(|at| now_ms.saturating_sub(at) >= DOC_CACHE_MS);
        if due {
            *looked_ms = Some(now_ms);
        }
        due
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn set_unanswered(&self, error: TransportError) {
        *self.noted() = Some(error);
    }

    fn noted(&self) -> MutexGuard<'_, Option<TransportError>> {
        self.unanswered.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Note what became of a request with this path (Dispatch wire 7.4).
    fn note(&self, path: &str, answer: &Result<Response, TransportError>) {
        use TransportError as Error;
        let own = self.account.get();
        if !own.is_some_and(|own| path.starts_with(own)) {
            return;
        }
        *self.noted() = match answer {
            Ok(_) | Err(Error::TooLarge(_) | Error::UnreadableSignedHeader { .. }) => None,
            // Its deadline kept it here, which says nothing of the Dispatch.
            Err(Error::FirstSendUnavailable | Error::FirstSendExpired) => return,
            Err(error) => Some(error.clone()),
        };
    }
}

impl Transport for OwnDispatch {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let path = request.path_and_query.clone();
            let answer = self.inner.send(request).await;
            self.note(&path, &answer);
            answer
        })
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(async move {
            let path = request.path_and_query.clone();
            let answer = self.inner.send_before(request, first).await;
            self.note(&path, &answer);
            answer
        })
    }

    fn send_to_another(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        self.inner.send_to_another(request)
    }

    fn limit_ms(&self, class: TimeoutClass) -> Option<u64> {
        self.inner.limit_ms(class)
    }

    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
