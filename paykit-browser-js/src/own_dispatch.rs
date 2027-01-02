//! Whether the user's own Dispatch answers, as the wallet's requests show it ([`OwnDispatch`]).

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use paykit_sdk::AppEnv;
use pubky_dispatch_client::app::DOC_CACHE_MS;
use pubky_dispatch_client::transport::{
    BoxFuture, FirstSend, Request, Response, TimeoutClass, Transport, TransportError,
};
use pubky_dispatch_core::records::{IdentityDoc, VersionOrder};

use crate::input::pubky_id_text;

/// How many reads of the feed go on without an answer as soon as a look found news. The Dispatch client
/// looks for the own `identity.json` itself, and only in a read that begins after another of its
/// requests got no answer, so mostly the second one takes the document.
const READS_AT_ONCE: u8 = 2;

/// How long after the last of these reads another one goes on, while the wallet still lacks the
/// document. The client looks for it at most every [`DOC_CACHE_MS`], also for a payment. After one that
/// was tried during the silence, the reads at once come too early, and one of the later ones takes the
/// document.
pub(crate) const READ_INTERVAL_MS: u64 = 3 * 60_000;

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
    /// When it was made, by the worker's monotonic clock.
    made_ms: Option<u64>,
    found: Option<IdentityDoc>,
    /// How many reads went on for it, and when the last one did.
    reads: u8,
    last_read_ms: u64,
}

impl Look {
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
        let over = |made_ms| now_ms.saturating_sub(made_ms) >= DOC_CACHE_MS;
        let due = look.made_ms.is_none_or(over) && !look.found_news(held);
        if due {
            *look = Look {
                made_ms: Some(now_ms),
                ..Look::default()
            };
        }
        due
    }

    /// Keep what a look found. One that ends after a later look takes nothing away from that one.
    pub(crate) fn found(&self, doc: Option<IdentityDoc>) {
        let mut look = self.look();
        let replaces = |doc: &IdentityDoc| {
            let held = look.found.as_ref();
            held.is_none_or(|held| held.compare(doc) == VersionOrder::Newer)
        };
        if doc.as_ref().is_some_and(replaces) {
            look.found = doc;
        }
    }

    /// Whether a read of the feed goes on at `now_ms` though the Dispatch doesn't answer, because the
    /// last look found what the wallet still lacks: [`READS_AT_ONCE`], and then one every
    /// [`READ_INTERVAL_MS`], since each can hold the wallet until the time limits of its requests. If
    /// so, it counts as one of them.
    pub(crate) fn reads_on(&self, held: &Held, now_ms: u64) -> bool {
        let mut look = self.look();
        if !look.found_news(held) {
            return false;
        }
        let since_ms = now_ms.saturating_sub(look.last_read_ms);
        let reads_on = look.reads < READS_AT_ONCE || since_ms >= READ_INTERVAL_MS;
        if reads_on {
            look.reads = look.reads.saturating_add(1);
            look.last_read_ms = now_ms;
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
