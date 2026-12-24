//! A turn on the wallet's worker asks nothing of another identity's servers: those may take
//! seconds to answer, and every other call of the wallet would wait for them. Each journey
//! run by [`super::wallet::run`] is checked for that, but for [`STILL_ASKED`].

use crate::wallet::current_app;
use pubky_dispatch_client::{
    app::HomeserverReader,
    transport::{BoxFuture, FirstSend, Request, Response, Transport, TransportError},
};
use pubky_dispatch_core::enc::pubky_id;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

/// What a turn still asks for, by how it begins, each with the work that makes it. An entry
/// goes once that work is done between two turns, as a recipient's look-up is
/// (`crate::senders`). None is added: a new request to another identity is made there too.
/// While the payee's look-up is listed, a recipient's in a turn isn't told apart from it;
/// [`super::lookups`] tests that there is none.
const STILL_ASKED: &[(&str, &str)] = &[
    ("POST inbox", "the append of a message"),
    ("GET directory", "the append of a message"),
    ("PUT peers", "the append of a message"),
    ("GET identity", "the payee's look-up"),
    (
        "Homeserver /pub/pubky-dispatch/v1/apps/",
        "the payee's look-up",
    ),
    (
        "Homeserver /pub/pubky-dispatch/v1/identity.json",
        "the payee's look-up, and the check of a message's sender",
    ),
];

/// Only an identity's own apps make these requests, so they show which identity an app has.
const OWN: &[&str] = &["feed", "ops", "allow", "records", "claims"];

/// What the apps of a journey asked for during their turns, by app: whom, and what for.
type Asked = Arc<Mutex<BTreeMap<[u8; 16], BTreeSet<(String, String)>>>>;

thread_local! {
    static ASKED: RefCell<Asked> = RefCell::default();
}

/// Check what the wallets opened on this thread asked for during their turns.
pub(super) fn check() {
    let asked = ASKED.take();
    let asked = asked.lock().unwrap();
    let mut waits = BTreeSet::new();
    for asked in asked.values() {
        let is_own = |what: &str| OWN.iter().any(|own| what.ends_with(own));
        let own = asked.iter().find(|(_, what)| is_own(what));
        let Some((own, _)) = own else { continue };
        let others = asked.iter().filter(|(whom, _)| whom != own);
        waits.extend(others.map(|(_, what)| what.as_str()));
    }
    waits.retain(|what| {
        STILL_ASKED
            .iter()
            .all(|(still, _)| !what.starts_with(still))
    });
    assert!(
        waits.is_empty(),
        "a turn waits for another identity's server: {waits:?}"
    );
}

/// A host's transport or Homeservers, noting what is asked for during a turn.
pub(super) struct Noted<T: ?Sized> {
    inner: Arc<T>,
    asked: Asked,
}

impl<T: ?Sized> Noted<T> {
    pub(super) fn over(inner: Arc<T>) -> Arc<Self> {
        let asked = ASKED.with_borrow(Arc::clone);
        Arc::new(Self { inner, asked })
    }

    fn note(&self, whom: String, what: String) {
        if let Some(app) = current_app() {
            let mut asked = self.asked.lock().unwrap();
            asked.entry(app).or_default().insert((whom, what));
        }
    }

    fn note_request(&self, request: &Request) {
        let mut path = request.path_and_query.split(['/', '?']).skip(2);
        if let (Some(whom), Some(what)) = (path.next(), path.next()) {
            self.note(whom.into(), format!("{} {what}", request.method));
        }
    }
}

impl Transport for Noted<dyn Transport> {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        self.note_request(&request);
        self.inner.send(request)
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        self.note_request(&request);
        self.inner.send_before(request, first)
    }
}

impl HomeserverReader for Noted<dyn HomeserverReader> {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        self.note(pubky_id(&identity), format!("Homeserver {path}"));
        self.inner.get(identity, path)
    }
}
