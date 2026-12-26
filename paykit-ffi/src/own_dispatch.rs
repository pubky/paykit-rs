//! Whether the wallet's own Dispatch answers, as the wallet's own requests show it.

use pubky_dispatch_client::transport::{
    BoxFuture, FirstSend, Request, Response, TimeoutClass, Transport, TransportError as Error,
};
use pubky_dispatch_core::enc::pubky_id;
use std::sync::{Arc, OnceLock};
use tokio::sync::watch;

/// A wallet's way to every Dispatch. It notes when a request to the wallet's own account gets
/// no answer: the next [`crate::NativeWallet::receive`] then asks for one before it takes the
/// wallet, which it could otherwise hold until its request's time limit.
pub(crate) struct OwnDispatch {
    inner: Arc<dyn Transport>,
    /// The identity whose account it is, once the wallet is open.
    pub(crate) own: OnceLock<[u8; 32]>,
    /// Why the last request to that account got no answer; `None` after an answer. Whatever
    /// else gives up on a request sets it here.
    pub(crate) unanswered: watch::Sender<Option<Error>>,
}

impl OwnDispatch {
    pub(crate) fn over(inner: Arc<dyn Transport>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            own: OnceLock::new(),
            unanswered: watch::Sender::default(),
        })
    }

    /// Note what became of a request with this path (Dispatch wire 7.4).
    fn note(&self, path: &str, answer: Result<Response, Error>) -> Result<Response, Error> {
        let own = self.own.get().map(|own| format!("/v1/{}/", pubky_id(own)));
        if own.is_some_and(|own| path.starts_with(&own)) {
            self.unanswered.send_replace(match &answer {
                Err(error @ (Error::Connect(_) | Error::Timeout | Error::Other(_))) => {
                    Some(error.clone())
                }
                _ => None,
            });
        }
        answer
    }
}

impl Transport for OwnDispatch {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, Error>> {
        let path = request.path_and_query.clone();
        Box::pin(async move { self.note(&path, self.inner.send(request).await) })
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, Error>> {
        let path = request.path_and_query.clone();
        Box::pin(async move { self.note(&path, self.inner.send_before(request, first).await) })
    }

    fn limit_ms(&self, class: TimeoutClass) -> Option<u64> {
        self.inner.limit_ms(class)
    }
}
