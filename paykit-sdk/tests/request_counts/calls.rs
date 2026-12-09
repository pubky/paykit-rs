//! The record of every call the measured apps make: requests to a Dispatch or a Homeserver,
//! store calls, timers and rail calls, each stamped with its place in one order and its time
//! on the virtual clock, and tagged with the action it was made in.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// A point of the record: its place in the order of everything recorded, and its time on the
/// virtual clock. Two calls made at one virtual time still have an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub seq: u64,
    pub ms: u64,
}

/// Who answers a request. The identity is read from the request (the account a Dispatch
/// request's path names, or the identity an enrollment is signed for; the identity of a
/// Homeserver read), not from the origin, so that two identities served by one Dispatch
/// still read apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Callee {
    /// The Dispatch of the calling app's own identity.
    OwnDispatch,
    /// The Dispatch of another identity: the counterparty's.
    PeerDispatch,
    /// The Homeserver of the calling app's own identity.
    OwnHomeserver,
    /// The Homeserver of another identity.
    PeerHomeserver,
}

impl Callee {
    /// Every callee, in the order the files list them.
    pub const ALL: [Callee; 4] = [
        Callee::OwnDispatch,
        Callee::PeerDispatch,
        Callee::OwnHomeserver,
        Callee::PeerHomeserver,
    ];

    /// The callee's name in the files.
    pub fn name(self) -> &'static str {
        match self {
            Callee::OwnDispatch => "own-dispatch",
            Callee::PeerDispatch => "peer-dispatch",
            Callee::OwnHomeserver => "own-homeserver",
            Callee::PeerHomeserver => "peer-homeserver",
        }
    }

    /// Whether the callee is a Dispatch, whose requests the harness also records.
    pub fn is_dispatch(self) -> bool {
        matches!(self, Callee::OwnDispatch | Callee::PeerDispatch)
    }
}

/// One request to a Dispatch or a Homeserver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetCall {
    /// The app that sent it, by its name in the scenario.
    pub caller: String,
    pub callee: Callee,
    pub method: String,
    /// The path as sent, without the query. A Homeserver path starts with the identity whose
    /// Homeserver it is, as `/<Pubky ID>`.
    pub path: String,
    /// The query as sent, without the `?`.
    pub query: String,
    /// The seconds a feed read asked the Dispatch to hold it (Dispatch wire 7.4.4).
    pub long_poll_s: Option<u32>,
    /// Sent with [`pubky_dispatch_client::transport::Transport::send_before`].
    pub first_send: bool,
    /// The bytes of the request body.
    pub up: usize,
    pub answer: Option<NetAnswer>,
}

/// How a request was answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetAnswer {
    pub at: Stamp,
    /// The HTTP status of a Dispatch answer; `found`, `missing` or `written` for a
    /// Homeserver; `failed` for a transport error.
    pub outcome: String,
    /// The bytes of the answer body.
    pub down: usize,
}

/// The methods of the host's store ([`pubky_dispatch_client::store::StateStore`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StoreMethod {
    Get,
    Scan,
    Commit,
    CommitIf,
    Acquire,
}

impl StoreMethod {
    /// Every method, in the order the files list them.
    pub const ALL: [StoreMethod; 5] = [
        StoreMethod::Get,
        StoreMethod::Scan,
        StoreMethod::Commit,
        StoreMethod::CommitIf,
        StoreMethod::Acquire,
    ];

    /// The method's name, as the trait spells it.
    pub fn name(self) -> &'static str {
        match self {
            StoreMethod::Get => "get",
            StoreMethod::Scan => "scan",
            StoreMethod::Commit => "commit",
            StoreMethod::CommitIf => "commit_if",
            StoreMethod::Acquire => "acquire",
        }
    }
}

/// One store call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreCall {
    pub method: StoreMethod,
    /// The key family read or scanned ([`key_family`]); empty for the other methods.
    pub family: String,
    /// The bytes read (a value got, or the keys and values scanned) or written (every
    /// write's namespace, key and value, as the store counts a batch; none for a commit the
    /// store refused or failed).
    pub bytes: u64,
    /// The entries read: the value got, if any, or the keys scanned; none for a write.
    pub entries: u64,
}

/// The key family of a store key or scan prefix: its first `/`-ended segment, such as
/// `dir/`, or, in the protocol key space `p/<protocol>/` where Paykit keeps its state
/// (`state.rs`), its first three, such as `p/paykit/jr/`.
pub fn key_family(key: &[u8]) -> String {
    let text = String::from_utf8_lossy(key);
    let segments = if text.starts_with("p/") { 3 } else { 1 };
    let mut end = 0;
    for _ in 0..segments {
        match text[end..].find('/') {
            Some(at) => end += at + 1,
            None => return text.into_owned(),
        }
    }
    text[..end].to_owned()
}

/// What was recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallKind {
    Net(NetCall),
    Store(StoreCall),
    /// A timer the app armed, for `ms`, and when it fired, if it did.
    Timer {
        ms: u64,
        fired: Option<Stamp>,
    },
    /// A call to the payment method, by its name in [`paykit_sdk::rail::Rail`], and when
    /// an async one returned.
    Rail {
        method: &'static str,
        returned: Option<Stamp>,
    },
}

/// One recorded call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// The action open when it was made, by its index in [`Calls::actions`].
    pub action: Option<usize>,
    pub at: Stamp,
    pub kind: CallKind,
}

/// When an action measured started and ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionSpan {
    pub start: Stamp,
    pub end: Option<Stamp>,
}

/// The record shared by every decorator of a scenario.
#[derive(Default)]
pub struct Calls {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    next_seq: u64,
    open: Option<usize>,
    actions: Vec<ActionSpan>,
    calls: Vec<Call>,
}

/// Where a call is in the record, for its answer.
#[derive(Clone, Copy, Debug)]
pub struct CallId(usize);

impl Calls {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record `kind`, made at `ms`.
    pub fn record(&self, ms: u64, kind: CallKind) -> CallId {
        let mut inner = self.lock();
        let at = inner.stamp(ms);
        let action = inner.open;
        inner.calls.push(Call { action, at, kind });
        CallId(inner.calls.len() - 1)
    }

    /// Change the call `id` as it ends.
    pub fn update(&self, id: CallId, change: impl FnOnce(&mut CallKind, Stamp), ms: u64) {
        let mut inner = self.lock();
        let at = inner.stamp(ms);
        if let Some(call) = inner.calls.get_mut(id.0) {
            change(&mut call.kind, at);
        }
    }

    /// Open an action at `ms`: calls from now on are its own, until [`Calls::end_action`].
    /// Returns its index, for [`Calls::of_action`].
    pub fn start_action(&self, ms: u64) -> usize {
        let mut inner = self.lock();
        let start = inner.stamp(ms);
        inner.actions.push(ActionSpan { start, end: None });
        let index = inner.actions.len() - 1;
        inner.open = Some(index);
        index
    }

    /// End the open action at `ms`.
    pub fn end_action(&self, ms: u64) {
        let mut inner = self.lock();
        let end = inner.stamp(ms);
        if let Some(index) = inner.open.take() {
            if let Some(action) = inner.actions.get_mut(index) {
                action.end = Some(end);
            }
        }
    }

    /// The action `index` and the calls made in it, in their order.
    pub fn of_action(&self, index: usize) -> Option<(ActionSpan, Vec<Call>)> {
        let inner = self.lock();
        let span = inner.actions.get(index)?.clone();
        let calls = inner
            .calls
            .iter()
            .filter(|call| call.action == Some(index))
            .cloned()
            .collect();
        Some((span, calls))
    }
}

impl Inner {
    fn stamp(&mut self, ms: u64) -> Stamp {
        let seq = self.next_seq;
        self.next_seq += 1;
        Stamp { seq, ms }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_request_counts_key_family_takes_the_first_segment() {
        assert_eq!(key_family(b"dir/abc/def"), "dir/");
        assert_eq!(key_family(b"p/paykit/jr/attempt"), "p/paykit/jr/");
    }

    #[test]
    fn test_request_counts_key_family_keeps_a_shorter_key_whole() {
        assert_eq!(key_family(b"state"), "state");
        assert_eq!(key_family(b"p/paykit/"), "p/paykit/");
        assert_eq!(key_family(b"p/paykit/journal"), "p/paykit/journal");
        assert_eq!(key_family(b""), "");
    }

    #[test]
    fn test_request_counts_calls_belong_to_the_open_action_only() {
        let calls = Calls::default();
        let rail = |method| CallKind::Rail {
            method,
            returned: None,
        };
        calls.record(0, rail("before"));
        let index = calls.start_action(10);
        calls.record(10, rail("during"));
        calls.end_action(90);
        calls.record(100, rail("after"));
        let (span, recorded) = calls.of_action(index).expect("the action was recorded");
        assert_eq!(span.start.ms, 10);
        assert_eq!(span.end.map(|end| end.ms), Some(90));
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].kind, rail("during"));
        assert!(calls.of_action(index + 1).is_none());
    }
}
