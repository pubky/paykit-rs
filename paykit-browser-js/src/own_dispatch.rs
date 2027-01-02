//! Whether the user's own Dispatch answers, as the wallet's requests show it ([`OwnDispatch`]).

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use paykit_sdk::AppEnv;
use pubky_dispatch_client::app::DOC_CACHE_MS;
use pubky_dispatch_client::transport::{
    BoxFuture, FirstSend, Request, Response, TimeoutClass, Transport, TransportError,
};
use pubky_dispatch_core::records::{IdentityDoc, VersionOrder};

use crate::input::pubky_id_text;

/// How many reads of the feed go on without an answer for one look, until [`DOC_CACHE_MS`] after the
/// last of them. The Dispatch client needs two: it looks for the own `identity.json` itself, and only
/// in a read that begins after another of its requests got no answer.
const READS_PER_LOOK: u8 = 2;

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
    look: Mutex<Look>,
}

/// The last look for the own `identity.json` at the Homeserver, while the Dispatch doesn't answer.
#[derive(Default)]
struct Look {
    /// When it was made, or the last read went on for it, by the worker's monotonic clock.
    last_ms: Option<u64>,
    found: Option<IdentityDoc>,
    /// The reads that went on for it, up to [`READS_PER_LOOK`].
    reads: u8,
}

impl Look {
    fn is_over(&self, now_ms: u64) -> bool {
        self.last_ms
            .is_none_or(|at| now_ms.saturating_sub(at) >= DOC_CACHE_MS)
    }

    fn found_news(&self, held: &Held) -> bool {
        self.found.as_ref().is_some_and(|doc| held.lacks(doc))
    }
}

/// What the wallet holds of its own account.
pub(crate) struct Held {
    pub(crate) app: [u8; 16],
    pub(crate) doc: IdentityDoc,
}

impl Held {
    /// Whether `doc`, a verified document of the account, has the wallet go on without its Dispatch:
    /// the account is at a later generation, or the signer removed the app (Dispatch spec 12.2, 12.5,
    /// 12.6).
    fn lacks(&self, doc: &IdentityDoc) -> bool {
        self.doc.compare(doc) == VersionOrder::Newer
            && (doc.generation() > self.doc.generation() || doc.listed_cert(&self.app).is_none())
    }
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
            look: Mutex::default(),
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

    /// Whether the Homeserver is to be asked at `now_ms` for the own `identity.json`: at most every
    /// [`DOC_CACHE_MS`], and not while the last look found what the wallet still lacks. If so, that
    /// counts as done, whatever comes of it.
    pub(crate) fn look_due(&self, held: &Held, now_ms: u64) -> bool {
        let mut look = self.look();
        let due = look.is_over(now_ms) && !look.found_news(held);
        if due {
            *look = Look {
                last_ms: Some(now_ms),
                ..Look::default()
            };
        }
        due
    }

    /// Keep what the look found.
    pub(crate) fn found(&self, doc: Option<IdentityDoc>) {
        self.look().found = doc;
    }

    /// Whether a read of the feed goes on at `now_ms` though the Dispatch doesn't answer, because the
    /// last look found what the wallet still lacks. If so, it counts as one of [`READS_PER_LOOK`]:
    /// each can hold the wallet until its time limit.
    pub(crate) fn reads_on(&self, held: &Held, now_ms: u64) -> bool {
        let mut look = self.look();
        if !look.found_news(held) {
            return false;
        }
        if look.is_over(now_ms) {
            look.reads = 0;
        }
        let reads_on = look.reads < READS_PER_LOOK;
        if reads_on {
            look.reads += 1;
            look.last_ms = Some(now_ms);
        }
        reads_on
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn set_unanswered(&self, error: TransportError) {
        *self.noted() = Some(error);
    }

    fn noted(&self) -> MutexGuard<'_, Option<TransportError>> {
        self.unanswered.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn look(&self) -> MutexGuard<'_, Look> {
        self.look.lock().unwrap_or_else(|e| e.into_inner())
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
