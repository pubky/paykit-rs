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

    /// Note that a request to that account ended without an answer, keeping the reason of one
    /// noted already.
    pub(crate) fn no_answer(&self) {
        self.unanswered.send_if_modified(|noted| {
            let answered = noted.is_none();
            noted.get_or_insert(Error::Timeout);
            answered
        });
    }

    /// Note what became of a request with this path (Dispatch wire 7.4).
    fn note(&self, path: &str, answer: Result<Response, Error>) -> Result<Response, Error> {
        let own = self.own.get().map(|own| format!("/v1/{}/", pubky_id(own)));
        if own.is_some_and(|own| path.starts_with(&own)) {
            self.unanswered.send_replace(match &answer {
                Ok(_) | Err(Error::TooLarge(_) | Error::UnreadableSignedHeader { .. }) => None,
                Err(error) => Some(error.clone()),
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

    fn send_to_another(&self, request: Request) -> BoxFuture<'_, Result<Response, Error>> {
        self.inner.send_to_another(request)
    }

    fn limit_ms(&self, class: TimeoutClass) -> Option<u64> {
        self.inner.limit_ms(class)
    }

    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Unused;

    impl Transport for Unused {
        fn send(&self, _: Request) -> BoxFuture<'_, Result<Response, Error>> {
            unreachable!("no request is made")
        }

        fn sleep(&self, _: u64) -> BoxFuture<'static, ()> {
            unreachable!("nothing waits")
        }
    }

    /// What is noted once a request without an answer was followed by one that ended in `answer`.
    fn noted(answer: Result<u16, Error>) -> Option<Error> {
        let own = [7; 32];
        let dispatch = OwnDispatch::over(Arc::new(Unused));
        dispatch.own.set(own).unwrap();
        dispatch.unanswered.send_replace(Some(Error::Timeout));
        let answer = answer.map(|status| Response {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        });
        let _ = dispatch.note(&format!("/v1/{}/feed", pubky_id(&own)), answer);
        let noted = dispatch.unanswered.borrow().clone();
        noted
    }

    #[test]
    fn test_own_dispatch_takes_what_came_back_for_an_answer() {
        for answer in [
            Ok(200),
            Ok(429),
            Ok(503),
            Err(Error::TooLarge(1)),
            Err(Error::UnreadableSignedHeader { status: 200 }),
        ] {
            assert_eq!(noted(answer.clone()), None, "{answer:?}");
        }
    }

    #[test]
    fn test_own_dispatch_notes_a_request_that_nothing_answered() {
        for error in [
            Error::Connect("offline".into()),
            Error::Timeout,
            Error::Other("closed".into()),
            // Nothing was sent.
            Error::FirstSendUnavailable,
            Error::FirstSendExpired,
            Error::Refused("address".into()),
            Error::InvalidRequest("header".into()),
        ] {
            assert_eq!(noted(Err(error.clone())), Some(error));
        }
    }

    /// Keeps the requests to other people's Dispatches apart, none of which answers.
    struct Apart;

    impl Transport for Apart {
        fn send(&self, _: Request) -> BoxFuture<'_, Result<Response, Error>> {
            unreachable!("the request is for another person's Dispatch")
        }

        fn send_to_another(&self, _: Request) -> BoxFuture<'_, Result<Response, Error>> {
            Box::pin(async { Err(Error::Timeout) })
        }

        fn sleep(&self, _: u64) -> BoxFuture<'static, ()> {
            unreachable!("nothing waits")
        }
    }

    #[tokio::test]
    async fn test_own_dispatch_hands_on_what_goes_to_another() {
        let dispatch = OwnDispatch::over(Arc::new(Apart));
        dispatch.own.set([7; 32]).unwrap();
        let request = Request {
            method: "POST".into(),
            origin: "https://dispatch.example".into(),
            path_and_query: format!("/v1/{}/inbox", pubky_id(&[8; 32])),
            headers: Vec::new(),
            body: Vec::new(),
            timeout: TimeoutClass::Ordinary,
        };
        let answer = dispatch.send_to_another(request).await;
        assert!(matches!(answer, Err(Error::Timeout)));
        assert_eq!(*dispatch.unanswered.borrow(), None);
    }
}
