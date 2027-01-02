//! The final payment check (Paykit spec 4, 7.2): the last thing before the payment method's
//! call, on a first handoff, a resume and a recovery. A late Dispatch answer that removes the
//! destination's app, or a payee copy that aged past its limit meanwhile, pays nothing.
//! An unchanged confirmation received while journaling `Paying` can complete the first call.

use std::sync::{Arc, Mutex};

use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    PayOptions, PayOutcome, Paykit, PaykitConfig, PeriodPrice, RailDeclaration, Refusal, RequestRef,
};
use pubky_dispatch_client::app::HomeserverReader;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::{StoreError, TransportError};
use pubky_dispatch_client::store::{KeyValue, MemoryStore, StateStore, Write};
use pubky_dispatch_client::transport::{BoxFuture, Transport};
use pubky_dispatch_core::records::{IdentityBody, RemovedApp, IDENTITY_PATH};

use crate::common::{
    day_window, draft, homeserver_copy, pay_hanging, request_from, ScriptedIdentityReads,
    SlowDispatch, World, BOB_ORIGIN,
};
use crate::paid_after_failure::orphan;

type Hook = Box<dyn FnOnce() + Send>;

/// One scripted read: the identity, its delay on the clock, and a hook run during it.
type Step = ([u8; 32], u64, Option<Hook>);

/// A store that runs a hook once, right after it commits the journal entry that holds the
/// signed acceptance: the last journal write before the final payment check. Armed, it
/// fails the commit after that one, applying nothing. It records the `msg_id` of every
/// acceptance journaled, to show the outbox never took one. It can
/// also run a hook during the commit that journals `Paying`, after the final payment check
/// and before the payment method's call, and then stop, as a process that died: every
/// later commit fails, applying nothing.
#[derive(Default)]
struct HookedStore {
    inner: MemoryStore,
    hook: Mutex<Option<Hook>>,
    fail_queueing: std::sync::atomic::AtomicBool,
    queueing_next: std::sync::atomic::AtomicBool,
    paying_hook: Mutex<Option<Hook>>,
    deny_hook: Mutex<Option<Hook>>,
    lookup_hook: Mutex<Option<(Vec<u8>, Hook)>>,
    attempted_hook: Mutex<Option<Hook>>,
    stop_at_outbox: std::sync::atomic::AtomicBool,
    refuse_acceptances: std::sync::atomic::AtomicBool,
    stop_after_paying: std::sync::atomic::AtomicBool,
    stop_after_asked: std::sync::atomic::AtomicBool,
    stop_after_facts_asked: std::sync::atomic::AtomicBool,
    stop_after_proof_learned: std::sync::atomic::AtomicBool,
    stop_at_proof: std::sync::atomic::AtomicBool,
    stop_at_failure: std::sync::atomic::AtomicBool,
    fail_kept_outcome: std::sync::atomic::AtomicBool,
    stop_after_finished: std::sync::atomic::AtomicBool,
    stop_after_failure: std::sync::atomic::AtomicBool,
    stopped: std::sync::atomic::AtomicBool,
    acceptances: Mutex<Vec<String>>,
    history_hook: Mutex<Option<Hook>>,
    seen_read_hook: Mutex<Option<Hook>>,
    pass_write_hook: Mutex<Option<Hook>>,
    fail_after_this: std::sync::atomic::AtomicBool,
    fail_next: std::sync::atomic::AtomicBool,
    fail_paying_journal: std::sync::atomic::AtomicBool,
    fail_next_other: std::sync::atomic::AtomicBool,
    last_journal: Mutex<Option<Vec<u8>>>,
    journal_limits: Mutex<Option<bool>>,
    fail_read_limits: std::sync::atomic::AtomicBool,
    watching: std::sync::atomic::AtomicBool,
    applied: std::sync::atomic::AtomicUsize,
    first_history: Mutex<Option<usize>>,
    first_limits: Mutex<Option<usize>>,
}

impl HookedStore {
    fn on_acceptance_journaled(&self, hook: Hook) {
        *self.hook.lock().unwrap() = Some(hook);
    }

    /// Run `hook` during the commit that journals `Attempted`: the local commit of the
    /// attempt's answer.
    fn on_attempted(&self, hook: Hook) {
        *self.attempted_hook.lock().unwrap() = Some(hook);
    }

    fn on_paying(&self, hook: Hook) {
        *self.paying_hook.lock().unwrap() = Some(hook);
    }

    fn stop_after_paying(&self) {
        self.stop_after_paying
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Stop, as a process that died, right after the commit that journals an entry the
    /// method's history is still to be asked about (`ask_method`): that commit applies, and
    /// every later one fails, applying nothing.
    fn stop_after_asked(&self) {
        self.stop_after_asked
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Stop, as a process that died, right after the commit that keeps an attempt's facts
    /// asking the method (`ask_again`): that commit applies, and every later one fails,
    /// applying nothing.
    fn stop_after_facts_asked(&self) {
        self.stop_after_facts_asked
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Stop, as a process that died, right after the commit that keeps the method's proof in
    /// an attempt's facts: that commit applies, and every later one fails, applying nothing.
    fn stop_after_proof_learned(&self) {
        self.stop_after_proof_learned
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fail the next commit that keeps an open payment's outcome for the host.
    fn fail_kept_outcome(&self) {
        self.fail_kept_outcome
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Stop, as a process that died, right after the commit that finishes a payment: that
    /// commit applies, and every later one fails.
    fn stop_after_finished(&self) {
        self.stop_after_finished
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// [`HookedStore::stop_after_finished`] for the commit that keeps the method's failure.
    fn stop_after_failure(&self) {
        self.stop_after_failure
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// [`HookedStore::stop_at_proof`] for the commit that keeps the method's failure or
    /// refusal.
    fn stop_at_failure(&self) {
        self.stop_at_failure
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Stop, as a process that died, at the commit that keeps the method's proof: that commit
    /// fails, applying nothing, and every later one too.
    fn stop_at_proof(&self) {
        self.stop_at_proof
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Stop, as a process that died, at the next commit that queues a message (the client's
    /// `out/` items): that commit fails, applying nothing, and every later one too.
    fn stop_at_outbox(&self) {
        self.stop_at_outbox
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Every commit that queues an acceptance fails, applying nothing, while `refuse` holds;
    /// the proof and every other message still queue.
    fn refuse_acceptances(&self, refuse: bool) {
        self.refuse_acceptances
            .store(refuse, std::sync::atomic::Ordering::SeqCst);
    }

    /// The process starts again on what was committed.
    fn restart(&self) {
        self.stopped
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// The `msg_id` of every acceptance a journal write held.
    fn acceptances(&self) -> Vec<String> {
        self.acceptances.lock().unwrap().clone()
    }

    /// Run `hook` during the next commit that keeps a payee app's records seen, before it
    /// applies.
    fn on_history(&self, hook: Hook) {
        *self.history_hook.lock().unwrap() = Some(hook);
    }

    /// Run `hook` when the records seen of a payee app are next read from the store.
    fn on_seen_read(&self, hook: Hook) {
        *self.seen_read_hook.lock().unwrap() = Some(hook);
    }

    /// Run `hook` during the next commit that keeps a payee app's records seen or journals
    /// read limits, before it applies.
    fn on_pass_write(&self, hook: Hook) {
        *self.pass_write_hook.lock().unwrap() = Some(hook);
    }

    /// Fail the commit after the one being made, applying nothing of it.
    fn fail_the_commit_after_this(&self) {
        self.fail_after_this
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fail the next commit that keeps no payee app's records seen, applying nothing of it.
    fn fail_the_next_commit_of_other_state(&self) {
        self.fail_next_other
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fail the next commit that journals `Paying`, applying nothing of it.
    fn fail_the_paying_journal_once(&self) {
        self.fail_paying_journal
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The `read_limits` of the journal entry last written, `null` when it holds none;
    /// `None` before any.
    fn journaled_read_limits(&self) -> Option<serde_json::Value> {
        fn find(value: &serde_json::Value) -> Option<&serde_json::Value> {
            match value {
                serde_json::Value::Object(members) => members
                    .get("read_limits")
                    .or_else(|| members.values().find_map(find)),
                serde_json::Value::Array(items) => items.iter().find_map(find),
                _ => None,
            }
        }
        let bytes = self.last_journal.lock().unwrap().clone()?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        Some(find(&value).cloned().unwrap_or(serde_json::Value::Null))
    }

    /// Whether the journal entry last written holds read limits; `None` before any.
    fn journal_limits(&self) -> Option<bool> {
        *self.journal_limits.lock().unwrap()
    }

    /// Fail the next commit that journals an entry holding read limits, applying nothing.
    fn fail_read_limits_once(&self) {
        self.fail_read_limits
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// From now on, note the first applied commit that keeps a payee app's records seen
    /// and the first that journals read limits.
    fn watch_history(&self) {
        *self.first_history.lock().unwrap() = None;
        *self.first_limits.lock().unwrap() = None;
        self.watching
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether, since [`HookedStore::watch_history`], the first records seen kept and the
    /// first read limits journaled applied in one commit.
    fn kept_together(&self) -> bool {
        let history = *self.first_history.lock().unwrap();
        history.is_some() && history == *self.first_limits.lock().unwrap()
    }

    fn fail_commit_after_acceptance(&self) {
        self.fail_queueing
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl StateStore for HookedStore {
    fn get(&self, ns: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let value = self.inner.get(ns, key)?;
        if key.starts_with(b"p/paykit/ar/") {
            if let Some(hook) = self.seen_read_hook.lock().unwrap().take() {
                hook();
            }
        }
        if key == b"p/paykit/dl" {
            if let Some(hook) = self.deny_hook.lock().unwrap().take() {
                hook();
            }
        }
        Ok(value)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<KeyValue>, StoreError> {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        self.commit_with(batch, |batch| {
            self.inner
                .commit(batch)
                .map(|()| pubky_dispatch_client::store::CommitOutcome::Applied)
        })
        .map(|_| ())
    }

    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<
        pubky_dispatch_client::store::AcquireOutcome,
        pubky_dispatch_client::error::StoreError,
    > {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        self.commit_with(batch, |batch| self.inner.commit_if(ns, owner, batch))
    }
}
impl HookedStore {
    fn commit_with(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
        apply: impl FnOnce(
            pubky_dispatch_client::store::WriteBatch,
        ) -> Result<
            pubky_dispatch_client::store::CommitOutcome,
            pubky_dispatch_client::error::StoreError,
        >,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        if self
            .fail_next
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::Unavailable);
        }
        let keeps_seen = batch.writes().iter().any(
            |write| matches!(write, Write::Put { key, .. } if key.starts_with(b"p/paykit/ar/")),
        );
        if !keeps_seen
            && self
                .fail_next_other
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::Unavailable);
        }
        const SIGNED: &[u8] = b"\"acceptance_msg_id\":\"";
        const PAYING: &[u8] = b"\"stage\":\"paying\"";
        let journals = |marker: &[u8]| {
            batch.writes().iter().any(|write| match write {
                Write::Put { key, value, .. } => {
                    key.starts_with(b"p/paykit/j/")
                        && value.windows(marker.len()).any(|w| w == marker)
                }
                _ => false,
            })
        };
        let signed = journals(SIGNED);
        let paying = journals(PAYING);
        if paying
            && self
                .fail_paying_journal
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::Unavailable);
        }
        let attempted = journals(b"\"stage\":\"attempted\"");
        let asked = journals(b"\"ask_method\":true");
        const FACTS_ASK: &[u8] = b"\"ask_again\":true";
        const PROOF: &[u8] = b"\"proof\":{";
        let proof_learned = batch.writes().iter().any(|write| {
            matches!(write, Write::Put { key, value, .. }
                if key.starts_with(b"p/paykit/jf/")
                    && value.windows(PROOF.len()).any(|w| w == PROOF))
        });
        let facts_asked = batch.writes().iter().any(|write| {
            matches!(write, Write::Put { key, value, .. }
                if key.starts_with(b"p/paykit/jf/")
                    && value.windows(FACTS_ASK.len()).any(|w| w == FACTS_ASK))
        });
        for write in batch.writes() {
            if let Write::Put { key, value, .. } = write {
                if !key.starts_with(b"p/paykit/j/") {
                    continue;
                }
                if let Some(at) = value.windows(SIGNED.len()).position(|w| w == SIGNED) {
                    let rest = &value[at + SIGNED.len()..];
                    let end = rest.iter().position(|b| *b == b'"').unwrap_or(rest.len());
                    let id = String::from_utf8_lossy(&rest[..end]).into_owned();
                    let mut seen = self.acceptances.lock().unwrap();
                    if !seen.contains(&id) {
                        seen.push(id);
                    }
                }
            }
        }
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(StoreError::Unavailable);
        }
        const ACCEPTANCE: &[u8] = b"paykit.payment_request_acceptance";
        let queues_acceptance = batch.writes().iter().any(|write| {
            matches!(write, Write::Put { key, value, .. }
                if key.starts_with(b"out/")
                    && value.windows(ACCEPTANCE.len()).any(|w| w == ACCEPTANCE))
        });
        if queues_acceptance
            && self
                .refuse_acceptances
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::Unavailable);
        }
        let queues = batch
            .writes()
            .iter()
            .any(|write| matches!(write, Write::Put { key, .. } if key.starts_with(b"out/")));
        let keeps_outcome = batch.writes().iter().all(
            |write| matches!(write, Write::Put { key, .. } if key.starts_with(b"p/paykit/po/")),
        );
        if keeps_outcome
            && self
                .fail_kept_outcome
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::Unavailable);
        }
        let finished = journals(b"\"stage\":\"finished\"");
        let failed = journals(b"\"stage\":\"rail_failed\"");
        let stops = (proof_learned
            && self
                .stop_at_proof
                .swap(false, std::sync::atomic::Ordering::SeqCst))
            || (failed
                && self
                    .stop_at_failure
                    .swap(false, std::sync::atomic::Ordering::SeqCst));
        if stops {
            self.stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return Err(StoreError::Unavailable);
        }
        if queues
            && self
                .stop_at_outbox
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return Err(StoreError::Unavailable);
        }
        if self
            .queueing_next
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::Unavailable);
        }
        let keeps_history = batch.writes().iter().any(
            |write| matches!(write, Write::Put { key, .. } if key.starts_with(b"p/paykit/ar/")),
        );
        let keeps_limits = journals(b"\"read_limits\"");
        if keeps_history || keeps_limits {
            if let Some(hook) = self.pass_write_hook.lock().unwrap().take() {
                hook();
            }
        }
        if keeps_history {
            if let Some(hook) = self.history_hook.lock().unwrap().take() {
                hook();
            }
        }
        if keeps_limits
            && self
                .fail_read_limits
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::Unavailable);
        }
        let mut lookup = self.lookup_hook.lock().unwrap();
        let confirmed = lookup.as_ref().is_some_and(|(seller, _)| {
            batch
                .writes()
                .iter()
                .any(|write| matches!(write, Write::Put { key, .. } if key == seller))
        });
        let journaled = batch.writes().iter().any(
            |write| matches!(write, Write::Put { key, .. } if key.starts_with(b"p/paykit/j/")),
        );
        let journal = batch.writes().iter().rev().find_map(|write| match write {
            Write::Put { key, value, .. } if key.starts_with(b"p/paykit/j/") => Some(value.clone()),
            _ => None,
        });
        let applied = apply(batch)?;
        if applied != pubky_dispatch_client::store::CommitOutcome::Applied {
            return Ok(applied);
        }
        if journaled {
            *self.journal_limits.lock().unwrap() = Some(keeps_limits);
            *self.last_journal.lock().unwrap() = journal;
        }
        if self
            .fail_after_this
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.fail_next
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if self.watching.load(std::sync::atomic::Ordering::SeqCst) {
            let at = self
                .applied
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            for (kept, first) in [
                (keeps_history, &self.first_history),
                (keeps_limits, &self.first_limits),
            ] {
                let mut first = first.lock().unwrap();
                if kept && first.is_none() {
                    *first = Some(at);
                }
            }
        }
        if confirmed {
            let (_, hook) = lookup.take().unwrap();
            hook();
        }
        drop(lookup);
        if signed
            && self
                .fail_queueing
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.queueing_next
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if signed {
            if let Some(hook) = self.hook.lock().unwrap().take() {
                hook();
            }
        }
        if attempted {
            if let Some(hook) = self.attempted_hook.lock().unwrap().take() {
                hook();
            }
        }
        if paying {
            if let Some(hook) = self.paying_hook.lock().unwrap().take() {
                hook();
            }
            if self
                .stop_after_paying
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.stopped
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        if asked
            && self
                .stop_after_asked
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if facts_asked
            && self
                .stop_after_facts_asked
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if (proof_learned
            && self
                .stop_after_proof_learned
                .swap(false, std::sync::atomic::Ordering::SeqCst))
            || (finished
                && self
                    .stop_after_finished
                    .swap(false, std::sync::atomic::Ordering::SeqCst))
            || (failed
                && self
                    .stop_after_failure
                    .swap(false, std::sync::atomic::Ordering::SeqCst))
        {
            self.stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(pubky_dispatch_client::store::CommitOutcome::Applied)
    }
}

/// A Homeserver whose reads of `identity.json` follow a script: each step names an
/// identity, how long its next read takes on the clock, and a hook run during it.
struct HookedReads {
    inner: Arc<pubky_dispatch_client::testing::TestHomeserver>,
    clock: Arc<pubky_dispatch_client::clock::TestClock>,
    steps: Mutex<std::collections::VecDeque<Step>>,
}

impl HookedReads {
    fn new(w: &World) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::clone(&w.homeserver),
            clock: Arc::clone(&w.clock),
            steps: Mutex::new(std::collections::VecDeque::new()),
        })
    }

    fn then(&self, identity: [u8; 32], delay_ms: u64, hook: Option<Hook>) {
        self.steps
            .lock()
            .unwrap()
            .push_back((identity, delay_ms, hook));
    }
}

impl HomeserverReader for HookedReads {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        let step = {
            let mut steps = self.steps.lock().unwrap();
            let due =
                path == IDENTITY_PATH && steps.front().is_some_and(|(who, _, _)| *who == identity);
            if due {
                steps.pop_front()
            } else {
                None
            }
        };
        if let Some((_, delay_ms, hook)) = step {
            self.clock.advance_ms(delay_ms);
            if let Some(hook) = hook {
                hook();
            }
        }
        self.inner.get(identity, path, limit_ms)
    }
}

/// The wallet on `store`, its Homeserver reads through `reads` and its requests to bob's
/// Dispatch through `slow`.
async fn wallet(
    w: &World,
    store: Arc<dyn StateStore>,
    app_id: [u8; 16],
    reads: &Arc<HookedReads>,
    slow: &Arc<SlowDispatch>,
) -> Paykit {
    let mut env = w.env(&w.alice, store);
    env.homeserver = Arc::clone(reads) as Arc<dyn HomeserverReader>;
    env.transport = Arc::clone(slow) as Arc<dyn Transport>;
    Paykit::load(
        env,
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

/// A slow Dispatch that answers nothing until released, for bob's public reads only.
pub(crate) fn held_dispatch(w: &World) -> Arc<SlowDispatch> {
    Arc::new(SlowDispatch::new(Arc::clone(&w.router), BOB_ORIGIN))
}

/// Bob's signer publishes a newer identity.json, `change` applied, to his Homeserver and
/// his Dispatch.
pub(crate) fn publish_newer(w: &World, change: impl FnOnce(&mut IdentityBody)) {
    let doc = w.bob.sign_next(change).unwrap();
    w.bob.dispatch().deliver_identity(&doc).unwrap();
}

/// Only bob's Dispatch sees the new identity document; the Homeserver still serves its predecessor.
pub(crate) fn change_shop_on_the_dispatch_only(w: &World, change: impl FnOnce(&mut IdentityBody)) {
    let older = w.homeserver.file(w.bob_id(), IDENTITY_PATH).unwrap();
    publish_newer(w, change);
    w.homeserver.put(w.bob_id(), IDENTITY_PATH, older);
}

/// The change to bob's identity.json that removes his shop app, distrusted from now.
pub(crate) fn shop_removed(w: &World) -> impl FnOnce(&mut IdentityBody) {
    let shop = w.bob.identity().app_keys("shop").app_id_bytes();
    let now = w.clock.now_ms();
    move |body| {
        body.apps.retain(|a| a.app_id != shop);
        body.removed.push(RemovedApp {
            app_id: shop,
            distrust_from: now,
        });
    }
}

fn revoke_shop_on_the_dispatch_only(w: &World) {
    change_shop_on_the_dispatch_only(w, shop_removed(w));
}

/// An idempotent rail without a history: a resume repeats the handoff, through the checks.
fn repeatable(w: &World) {
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
}

/// Alice's wallet on a hooked store, and bob's request it holds.
async fn with_a_request(w: &World) -> (Arc<HookedStore>, [u8; 16], RequestRef) {
    with_a_request_of(w, draft("1", w.clock.now_ms())).await
}

/// As [`with_a_request`], for a request of `draft`.
async fn with_a_request_of(
    w: &World,
    draft: paykit_sdk::RequestDraft,
) -> (Arc<HookedStore>, [u8; 16], RequestRef) {
    let store = Arc::new(HookedStore::default());
    let mut wallet = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    (store, app_id, request)
}

/// A payment of the request left in flight, its handoff made once.
async fn in_flight(w: &World) -> (Arc<HookedStore>, [u8; 16], paykit_lib::AttemptId) {
    repeatable(w);
    let (store, app_id, request) = with_a_request(w).await;
    let mut wallet = w
        .load_with(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
            crate::common::day_window(),
        )
        .await;
    let attempt_id = pay_hanging(w, &mut wallet, &request).await;
    (store, app_id, attempt_id)
}

/// A payment whose app stopped right after journaling `Paying`, before any call of the
/// payment method: the commit that journals it applied, then failed, as a process that
/// died at once. A fresh world for each commit tried, until one is found.
async fn stopped_before_the_rail() -> (World, Arc<HookedStore>, [u8; 16], paykit_lib::AttemptId) {
    stopped_before_the_rail_with(None).await
}

/// As [`stopped_before_the_rail`], for a request whose payment deadline is `deadline_in_ms`
/// after its world's start, if any.
async fn stopped_before_the_rail_with(
    deadline_in_ms: Option<u64>,
) -> (World, Arc<HookedStore>, [u8; 16], paykit_lib::AttemptId) {
    use pubky_dispatch_client::store::{Fault, FaultStore};
    for n in 1..64 {
        let w = World::new();
        repeatable(&w);
        let now = w.clock.now_ms();
        let mut terms = draft("1", now);
        if let Some(after) = deadline_in_ms {
            terms = terms.with_payment_deadline_ms(now + after);
        }
        let (store, app_id, request) = with_a_request_of(&w, terms).await;
        let faulty: Arc<dyn StateStore> = Arc::new(FaultStore::new(
            Arc::clone(&store) as Arc<dyn StateStore>,
            Fault::FailAfter(n),
        ));
        let mut crashing = w
            .load_with(
                &w.alice,
                faulty,
                app_id,
                Arc::clone(&w.clock),
                crate::common::day_window(),
            )
            .await;
        let _ = crashing
            .pay_request(&request, PayOptions::default())
            .await
            .outcome;
        drop(crashing);
        assert!(
            w.rail.all_executions().is_empty(),
            "the rail was reached at {n}"
        );
        let mut loaded = w
            .load_on_clock(
                &w.alice,
                Arc::clone(&store) as Arc<dyn StateStore>,
                app_id,
                Arc::clone(&w.clock),
            )
            .await;
        let payments = loaded.payments().await.unwrap();
        if let [payment] = payments.as_slice() {
            if payment.stage == paykit_sdk::Stage::Paying {
                let attempt_id = payment.attempt_id;
                // Whatever the outbox holds goes out meanwhile, so the recovery's reads are
                // its checks' alone.
                loaded.flush().await.unwrap();
                drop(loaded);
                return (w, store, app_id, attempt_id);
            }
        }
    }
    panic!("no commit journals Paying");
}

// ---------------------------------------------------------------------------------------
// The payer's own Homeserver confirmation at handoff.

#[tokio::test]
async fn test_final_check_own_observation_rollback_during_read_requires_a_new_read() {
    use pubky_dispatch_client::clock::TestClock;
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let now = w.clock.now_ms() + 10_000;
    let device = Arc::new(TestClock::new(now));
    let reads = HookedReads::new(&w);
    let changed = Arc::clone(&device);
    reads.then(
        w.alice_id(),
        0,
        Some(Box::new(move || changed.set_ms(now - 1))),
    );
    let mut env = w.env(&w.alice, store);
    env.clock = Arc::clone(&device) as Arc<dyn Clock>;
    env.homeserver = reads;
    let mut wallet = Paykit::load(
        env,
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::IdentityUnavailable(_))
        ),
        "{refused:?}"
    );
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(w.rail.all_executions().is_empty());
    // Catching up cannot restore the discarded confirmation. A new actual read can.
    device.set_ms(now);
    assert_eq!(wallet.app().identity_confirmed_at(), None);
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_final_check_raw_host_takes_a_newer_own_version_across_a_clock_adjustment() {
    use pubky_dispatch_client::app::IdentityRefresh;
    use pubky_dispatch_client::clock::TestClock;
    let w = World::new();
    let (saved, app_id, _) = with_a_request(&w).await;
    let now = w.clock.now_ms() + 100;
    let device = Arc::new(TestClock::new(now));
    let reads = HookedReads::new(&w);
    let mut env = w.env(&w.alice, saved);
    env.clock = Arc::clone(&device) as Arc<dyn Clock>;
    env.homeserver = reads.clone();
    let mut wallet = Paykit::load(
        env,
        PaykitConfig::default(),
        app_id,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    let higher = w
        .alice
        .sign_next(|body| body.record_max_age = Some(86_400))
        .unwrap();
    let changed = Arc::clone(&device);
    reads.then(
        w.alice_id(),
        0,
        Some(Box::new(move || changed.set_ms(now - 1))),
    );
    assert_eq!(
        wallet.app_mut().refresh_identity().await.unwrap(),
        IdentityRefresh::ClockMovedBack { newer: true }
    );
    assert_eq!(wallet.app().own_identity().hash(), higher.hash());
    device.set_ms(now);
    assert_eq!(wallet.app().identity_confirmation_age_ms(), None);
    assert_eq!(
        wallet.app_mut().refresh_identity().await.unwrap(),
        IdentityRefresh::Current { confirmed_at: now }
    );
    assert_eq!(wallet.app().identity_confirmation_age_ms(), Some(0));
}

/// The device returns one earlier observation after its paying journal commit,
/// then reads its previous time again before the method is called.
struct BackwardsOnce {
    now: u64,
    back: std::sync::atomic::AtomicBool,
}

impl Clock for BackwardsOnce {
    fn now_ms(&self) -> u64 {
        self.now - u64::from(self.back.swap(false, std::sync::atomic::Ordering::SeqCst))
    }
}

#[tokio::test]
async fn test_final_check_own_observation_rollback_after_read_stays_invalid_at_handoff() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let clock = Arc::new(BackwardsOnce {
        now: w.clock.now_ms() + 10_000,
        back: false.into(),
    });
    let changed = Arc::clone(&clock);
    store.on_paying(Box::new(move || {
        changed
            .back
            .store(true, std::sync::atomic::Ordering::SeqCst)
    }));
    let mut env = w.env(&w.alice, store);
    env.clock = clock;
    let mut wallet = Paykit::load(
        env,
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    assert!(w.rail.all_executions().is_empty());
    assert_eq!(wallet.app().identity_confirmed_at(), None);
}

/// Observe the device reads between the paying commit and the actual rail call.
struct FenceClock {
    rail: Arc<paykit_sdk::rail::FakeRail>,
    now: u64,
    changed_at: Option<(usize, u64)>,
    samples: Mutex<Option<usize>>,
}

impl Clock for FenceClock {
    fn now_ms(&self) -> u64 {
        let mut samples = self.samples.lock().unwrap();
        if let Some(count) = samples.as_mut() {
            if self.rail.all_executions().is_empty() {
                *count += 1;
                if let Some((at, value)) = self.changed_at {
                    if *count == at {
                        return value;
                    }
                }
            }
        }
        self.now
    }
}

async fn at_last_fence_sample(change: Option<(usize, i64)>) -> (PayOutcome, usize, bool) {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let now = w.clock.now_ms();
    let clock = Arc::new(FenceClock {
        rail: w.rail.clone(),
        now,
        changed_at: change.map(|(at, delta)| (at, now.checked_add_signed(delta).unwrap())),
        samples: Mutex::new(None),
    });
    let armed = clock.clone();
    store.on_paying(Box::new(move || *armed.samples.lock().unwrap() = Some(0)));
    let mut env = w.env(&w.alice, store);
    env.clock = clock.clone();
    let mut wallet = Paykit::load(
        env,
        PaykitConfig::default(),
        app_id,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let reads = clock.samples.lock().unwrap().unwrap();
    (outcome, reads, !w.rail.all_executions().is_empty())
}

#[tokio::test]
async fn test_final_check_own_observation_at_the_last_clock_sample_before_the_rail() {
    let (ordinary, last, paid) = at_last_fence_sample(None).await;
    assert!(matches!(ordinary, PayOutcome::Paid { .. }) && paid && last > 0);
    let mut outcomes = Vec::new();
    for delta in [-1, 59_999, 60_000] {
        let (outcome, _, paid) = at_last_fence_sample(Some((last, delta))).await;
        outcomes.push((delta, matches!(outcome, PayOutcome::Paid { .. }), paid));
    }
    assert_eq!(
        outcomes,
        [
            (-1, false, false),
            (59_999, true, true),
            (60_000, false, false)
        ]
    );
}

// A late Dispatch answer that removes the destination's app

#[tokio::test]
async fn test_final_check_current_public_read_remains_usable_without_a_second_get() {
    let w = Arc::new(World::new());
    let saved = Arc::new(HookedStore::default());
    let mut payer = w
        .wallet_on("wallet", saved.clone() as Arc<dyn StateStore>)
        .await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    crate::public::publish(
        &w,
        crate::public::one_endpoint("btc-lightning-bolt12", "lno1shop"),
        Some(w.clock.now_ms() + 86_400_000),
    );
    let owner = w.bob_id();
    let path = pubky_dispatch_core::records::app_record_path(&shop.app_id());
    let changed = Arc::clone(&w);
    saved.on_attempted(Box::new(move || changed.homeserver.remove(owner, &path)));
    let paid = payer
        .pay_without_request(crate::public::public_to_bob(&w))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_final_check_late_public_lookup_rechecks_the_selected_endpoint() {
    // Once the acceptance is journaled, bob may also republish the same payload with a
    // deadline that passes at the `Paying` commit: the final payment check reads it, the
    // journal keeps it, and the fence refuses the handoff. The process dies right after that
    // commit and bob republishes with a day's deadline: the resume still judges the kept
    // deadline, and the repeat isn't made (Paykit spec 4, 7.2).
    let cases = [
        (false, "keep"),
        (false, "replace"),
        (true, "keep"),
        (true, "replace"),
        (true, "shorter"),
    ];
    for (on_acceptance, change) in cases {
        let replace = change == "replace";
        let shorter = change == "shorter";
        let w = Arc::new(World::new());
        if shorter {
            repeatable(&w);
        }
        let store = Arc::new(HookedStore::default());
        let mut original = w
            .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
            .await;
        let app_id = original.app_id();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let mut invoice = draft("1", w.clock.now_ms());
        invoice.destination = paykit_lib::bodies::RequestDestination::Any;
        let request = request_from(&mut shop, w.alice_id(), invoice).await;
        original.receive(None).await.unwrap();
        drop(original);
        w.clock.advance_ms(11 * 60_000);
        let endpoint = |payload| crate::public::one_endpoint("btc-lightning-bolt12", payload);
        let expires = Some(w.clock.now_ms() + 86_400_000);
        crate::public::publish(&w, endpoint("lno1first"), expires);
        // Only the Dispatch knows this newer document. It still admits the same app and certificate.
        let older = w.homeserver.file(w.bob_id(), IDENTITY_PATH).unwrap();
        let higher = w
            .bob
            .sign_next(|body| body.record_max_age = Some(86_400))
            .unwrap();
        w.bob.dispatch().deliver_identity(&higher).unwrap();
        w.homeserver.put(w.bob_id(), IDENTITY_PATH, older);
        w.clock.advance_ms(1);
        let slow = held_dispatch(&w);
        let release = Arc::clone(&slow);
        let changed = Arc::clone(&w);
        let near = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let set_near = Arc::clone(&near);
        let hook: Hook = Box::new(move || {
            if replace {
                crate::public::publish(&changed, endpoint("lno1next"), expires);
            }
            if shorter {
                let sooner = changed.clock.now_ms() + 30_000;
                set_near.store(sooner, std::sync::atomic::Ordering::SeqCst);
                crate::public::publish(&changed, endpoint("lno1first"), Some(sooner));
            }
            release.release();
        });
        if shorter {
            let clock = Arc::clone(&w.clock);
            let at = Arc::clone(&near);
            store.on_paying(Box::new(move || {
                clock.set_ms(at.load(std::sync::atomic::Ordering::SeqCst));
            }));
            store.stop_after_paying();
        }
        if on_acceptance {
            store.on_acceptance_journaled(hook);
        } else {
            store.on_attempted(hook);
        }
        let mut payer = self::wallet(
            &w,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            &HookedReads::new(&w),
            &slow,
        )
        .await;
        let mut payment = crate::public::public_to_bob(&w);
        payment.options.unconfirmed_identity_confirmed =
            Some(pubky_dispatch_client::app::UserConfirmed::new());
        let result = if on_acceptance {
            payer.pay_request(&request, payment.options).await.outcome
        } else {
            payer.pay_without_request(payment).await.outcome
        };
        if shorter {
            assert!(result.is_err(), "{result:?}");
            let sooner = near.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(w.clock.now_ms(), sooner, "the Paying commit ran");
            assert!(w.rail.all_executions().is_empty());
            drop(payer);
            store.restart();
            w.clock.advance_ms(1_000);
            crate::public::publish(&w, endpoint("lno1first"), expires);
            let mut payer = w
                .load_on_clock(
                    &w.alice,
                    Arc::clone(&store) as Arc<dyn StateStore>,
                    app_id,
                    Arc::clone(&w.clock),
                )
                .await;
            payer.take_feed_as_read();
            let resumed = payer.resume_payments().await.unwrap();
            assert!(w.rail.all_executions().is_empty(), "{resumed:?}");
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
                "{resumed:?}"
            );
        } else if replace {
            // Replaced once the attempt is recorded, the selected endpoint is refused at the
            // pay gate; replaced once the acceptance is journaled, after the pay gate, at the
            // final payment check. Either way the first handoff submitted nothing, so its
            // attempt is written `failed`, never left open (Paykit spec 7.2, 8.4).
            let refused = result.unwrap_err();
            assert!(
                matches!(refused.refusal(), Some(paykit_sdk::Refusal::AttemptFailed(reason)) if matches!(reason.as_ref(), paykit_sdk::Refusal::Destination(_))),
                "{refused:?}"
            );
            assert!(w.rail.all_executions().is_empty());
            let attempt = payer.payments().await.unwrap().remove(0);
            assert_eq!(attempt.stage, paykit_sdk::Stage::Finished);
        } else {
            assert!(matches!(result, Ok(PayOutcome::Paid { .. })), "{result:?}");
            assert_eq!(w.rail.all_executions().len(), 1);
        }
    }
}

#[tokio::test]
async fn test_final_check_first_handoff_late_answer_removing_the_app_not_paid() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    revoke_shop_on_the_dispatch_only(&w);
    // The wallet's copy of bob's identity.json is old: paying looks it up, and his Dispatch
    // answers only after the last journal write before the final payment check.
    w.clock.advance_ms(11 * 60_000);
    let slow = held_dispatch(&w);
    let reads = HookedReads::new(&w);
    let release = Arc::clone(&slow);
    store.on_acceptance_journaled(Box::new(move || release.release()));
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_final_check_resume_late_answer_removing_the_app_not_paid() {
    let w = World::new();
    let (store, app_id, attempt_id) = in_flight(&w).await;
    revoke_shop_on_the_dispatch_only(&w);
    w.clock.advance_ms(11 * 60_000);
    // Bob's Dispatch answers while the own identity.json is read, after the destination's
    // check: the answer is taken just before the repeat.
    let slow = held_dispatch(&w);
    let reads = HookedReads::new(&w);
    let release = Arc::clone(&slow);
    reads.then(w.alice_id(), 0, Some(Box::new(move || release.release())));
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Pending { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_final_check_recovery_late_answer_removing_the_app_not_paid() {
    let (w, store, app_id, attempt_id) = stopped_before_the_rail().await;
    revoke_shop_on_the_dispatch_only(&w);
    w.clock.advance_ms(11 * 60_000);
    let slow = held_dispatch(&w);
    let reads = HookedReads::new(&w);
    let release = Arc::clone(&slow);
    reads.then(w.alice_id(), 0, Some(Box::new(move || release.release())));
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Pending { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

// ---------------------------------------------------------------------------------------
// The payee identity reaches its ten-minute limit during a current own identity read

/// Read Bob's signed document now so its ten-minute boundary is known.
async fn observe_payee(w: &World, wallet: &mut Paykit) -> u64 {
    let at = w.clock.now_ms();
    let identity = wallet
        .app_mut()
        .identity_of(&w.bob_id(), true)
        .await
        .unwrap();
    assert_eq!(identity.read_at_ms, Some(at));
    at
}

#[tokio::test]
async fn test_final_check_first_handoff_payee_copy_aged_during_the_own_read_not_paid() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let reads = HookedReads::new(&w);
    reads.then(w.alice_id(), 0, None);
    reads.then(w.alice_id(), 1_000, None);
    let clock = Arc::clone(&w.clock);
    store.on_attempted(Box::new(move || clock.advance_ms(5 * 60_000 - 1_000)));
    let slow = held_dispatch(&w);
    slow.release();
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    // The attempt starts five minutes after the payee observation. Its journal commit
    // takes just under five minutes. The final one-second own read takes the payee to
    // ten minutes and, with the five-minute clock tolerance, exhausts the attempt budget.
    let observed = observe_payee(&w, &mut wallet).await;
    w.clock.set_ms(observed + 5 * 60_000);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::AttemptFailed(inner))
                if matches!(&**inner, paykit_sdk::Refusal::HeldForUser(paykit_sdk::HeldForUserReason::AttemptCheck(why)) if why.contains("budget"))
        ),
        "{refused:?}"
    );
    assert_eq!(w.clock.now_ms(), observed + 10 * 60_000);
    assert!(w.rail.all_executions().is_empty());
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(w.rail.pay_calls(&payment.attempt_id), 0);
}

#[tokio::test]
async fn test_final_check_resume_payee_copy_aged_during_the_own_read_not_paid() {
    let w = World::new();
    let (store, app_id, attempt_id) = in_flight(&w).await;
    let reads = HookedReads::new(&w);
    reads.then(w.alice_id(), 1_000, None);
    let slow = held_dispatch(&w);
    slow.release();
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    let observed = observe_payee(&w, &mut wallet).await;
    w.clock.set_ms(observed + 10 * 60_000 - 1_000);
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Pending { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.clock.now_ms(), observed + 10 * 60_000);
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_final_check_recovery_payee_copy_aged_during_the_own_read_not_paid() {
    let (w, store, app_id, attempt_id) = stopped_before_the_rail().await;
    let reads = HookedReads::new(&w);
    reads.then(w.alice_id(), 1_000, None);
    let slow = held_dispatch(&w);
    slow.release();
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    let observed = observe_payee(&w, &mut wallet).await;
    w.clock.set_ms(observed + 10 * 60_000 - 1_000);
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Pending { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.clock.now_ms(), observed + 10 * 60_000);
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

// ---------------------------------------------------------------------------------------
// A repeat's idempotency retention ending during the final check's await

#[tokio::test]
async fn test_final_check_repeat_retention_ending_during_the_lookup_not_paid() {
    let w = World::new();
    const RETENTION_MS: u64 = 60 * 60_000;
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true)
        .with_idempotency_retention_ms(RETENTION_MS),
    );
    let (store, app_id, request) = with_a_request(&w).await;
    let journaled = w.clock.now_ms();
    let mut first = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let attempt_id = pay_hanging(&w, &mut first, &request).await;
    drop(first);
    // Resumed 30 s before the retention ends: every check passes, and the kept lookup of
    // bob's Dispatch answers in the final check, 31 s later, past the retention's end. The
    // method may have forgotten the key: no repeat (Paykit spec 7.2).
    w.clock.set_ms(journaled + RETENTION_MS - 30_000);
    let slow = held_dispatch(&w);
    slow.delay_answer(Arc::clone(&w.clock), 31_000);
    let reads = HookedReads::new(&w);
    let release = Arc::clone(&slow);
    reads.then(w.alice_id(), 0, Some(Box::new(move || release.release())));
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

// ---------------------------------------------------------------------------------------
// Conflicting identity documents arriving with the late answer

/// Bob's signer equivocates: his Dispatch holds one document at the next version, his
/// Homeserver another body at that same version.
pub(crate) fn equivocate(w: &World) {
    let dispatch_copy = w
        .bob
        .sign_next(|body| body.record_max_age = Some(30 * 86_400))
        .unwrap();
    w.bob.dispatch().deliver_identity(&dispatch_copy).unwrap();
    let mut other = dispatch_copy.body().clone();
    other.record_max_age = Some(60 * 86_400);
    let homeserver_copy =
        pubky_dispatch_core::records::IdentityDoc::sign(w.bob.identity().key(), other).unwrap();
    w.homeserver.publish(&homeserver_copy).unwrap();
}

#[tokio::test]
async fn test_final_check_first_handoff_late_equivocation_refused() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    equivocate(&w);
    w.clock.advance_ms(11 * 60_000);
    let slow = held_dispatch(&w);
    let reads = HookedReads::new(&w);
    let release = Arc::clone(&slow);
    store.on_acceptance_journaled(Box::new(move || release.release()));
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    // The Dispatch's copy arrives before the final payment check, another body at the version
    // the Homeserver's has: equivocation. Nothing is paid, `failed` is written, and the
    // payment is refused (Dispatch wire 3.3).
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::AttemptFailed(inner))
                if matches!(**inner, paykit_sdk::Refusal::IdentityUnavailable(_))
        ),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Finished);
    assert_eq!(w.rail.pay_calls(&payment.attempt_id), 0);
}

#[tokio::test]
async fn test_final_check_resume_late_equivocation_not_paid() {
    let w = World::new();
    let (store, app_id, attempt_id) = in_flight(&w).await;
    equivocate(&w);
    w.clock.advance_ms(11 * 60_000);
    let slow = held_dispatch(&w);
    let reads = HookedReads::new(&w);
    let release = Arc::clone(&slow);
    reads.then(w.alice_id(), 0, Some(Box::new(move || release.release())));
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    // A repeat may follow a handoff that paid: it stays "may be paid".
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_final_check_recovery_late_equivocation_not_paid() {
    let (w, store, app_id, attempt_id) = stopped_before_the_rail().await;
    equivocate(&w);
    w.clock.advance_ms(11 * 60_000);
    let slow = held_dispatch(&w);
    let reads = HookedReads::new(&w);
    let release = Arc::clone(&slow);
    reads.then(w.alice_id(), 0, Some(Box::new(move || release.release())));
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_final_check_repeat_on_an_own_identity_read_that_errs_refused() {
    let w = World::new();
    let (store, app_id, attempt_id) = in_flight(&w).await;
    let slow = held_dispatch(&w);
    slow.release();
    let reads = HookedReads::new(&w);
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    assert!(wallet
        .app_mut()
        .refresh_identity()
        .await
        .unwrap()
        .confirmed_at()
        .is_some());
    // Within the 60 s of that confirmation, the repeat's read of the own identity.json
    // finds a copy that doesn't verify: an error, not "unavailable", and it stops the
    // payment rather than leaving the earlier confirmation to stand.
    w.homeserver.put(
        w.alice_id(),
        IDENTITY_PATH,
        b"{\"body\":\"x\",\"sig\":\"y\"}".to_vec(),
    );
    // The repeat is refused for that entry alone, which is left pending for the next resume.
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [paykit_sdk::PayOutcome::Pending { attempt_id: left, .. }] if *left == attempt_id
        ),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

// ---------------------------------------------------------------------------------------
// A first handoff stopped before the payment method's call, on a rail that can't tell

/// A rail neither idempotent nor with a history: a handoff it may have made can't be
/// resolved, so only a journal that shows none started lets a resume write `failed`.
fn blind(w: &World) {
    w.rail.set_declaration(RailDeclaration::new(
        paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
        paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
    ));
}

/// The rail of `w` keeps its history again, for good and across a restore.
fn sighted(w: &World) {
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(true),
    );
}

/// After an explicit flush, no acceptance `store` journaled is known to the wallet's
/// outbox: none was ever queued, so none could reach the payee (Paykit spec 7.2 step 2).
async fn no_acceptance_queued(store: &HookedStore, wallet: &mut Paykit) {
    wallet.flush().await.unwrap();
    let journaled = store.acceptances();
    assert!(!journaled.is_empty(), "no acceptance was journaled");
    for msg_id in journaled {
        assert!(
            wallet.app().delivery(&msg_id).await.unwrap().is_none(),
            "the acceptance {msg_id} was queued"
        );
    }
}

/// A resume of the wallet on `store`: the payment stopped before the rail is written
/// `failed`, as known unsubmitted, and a replacement goes ahead.
async fn resumed_failed(
    w: &World,
    store: Arc<HookedStore>,
    app_id: [u8; 16],
    request: &RequestRef,
) {
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { .. }]),
        "{resumed:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    let again = wallet
        .pay_request(request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(again, PayOutcome::Paid { .. }), "{again:?}");
}

#[tokio::test]
async fn test_final_check_commit_after_the_acceptance_failing_leaves_the_payment_unsubmitted() {
    let w = World::new();
    blind(&w);
    let (store, app_id, request) = with_a_request(&w).await;
    store.fail_commit_after_acceptance();
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Attempted);
    drop(wallet);
    resumed_failed(&w, store, app_id, &request).await;
}

#[tokio::test]
async fn test_final_check_held_first_handoff_leaves_the_payment_unsubmitted() {
    let w = World::new();
    blind(&w);
    let (store, app_id, request) = with_a_request(&w).await;
    revoke_shop_on_the_dispatch_only(&w);
    // Bob's Dispatch answers after the acceptance is journaled: the final payment check holds
    // the payment back.
    w.clock.advance_ms(11 * 60_000);
    let slow = held_dispatch(&w);
    let reads = HookedReads::new(&w);
    let release = Arc::clone(&slow);
    store.on_acceptance_journaled(Box::new(move || release.release()));
    let mut wallet = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Attempted);
    // Held before the call: an explicit flush sends no acceptance.
    no_acceptance_queued(&store, &mut wallet).await;
    drop(wallet);
    // Bob's shop is removed: the replacement can't pay it, but the held payment is still
    // written `failed` rather than left "may be paid".
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { .. }]),
        "{resumed:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    // Nor after the restart and the resume.
    no_acceptance_queued(&store, &mut wallet).await;
}

// ---------------------------------------------------------------------------------------
// The fence after the journal write of `Paying`: an answer that comes during that commit

/// Alice's wallet on a hooked store, with bob's request, a rail neither idempotent nor with
/// a history, and bob's identity.json past its 10 minutes, so paying looks it up; his
/// Dispatch answers only during the commit that journals `Paying`, after the final payment
/// check took the Homeserver's copy.
async fn answered_during_paying(
    w: &World,
    change: impl FnOnce(&World),
) -> (Arc<HookedStore>, [u8; 16], RequestRef, Paykit) {
    blind(w);
    let (store, app_id, request) = with_a_request(w).await;
    change(w);
    w.clock.advance_ms(11 * 60_000);
    let slow = held_dispatch(w);
    let reads = HookedReads::new(w);
    let release = Arc::clone(&slow);
    store.on_paying(Box::new(move || release.release()));
    let wallet = wallet(
        w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    (store, app_id, request, wallet)
}

#[tokio::test]
async fn test_fence_seller_dispatch_failing_during_paying_pays_the_unchanged_document() {
    // The seller's Dispatch can't be read when the lookup that the final payment check left
    // running ends, during the commit that journals `Paying`: the Homeserver still serves
    // the document the payment was checked against, so nothing changed, and the payment of
    // the signed request goes ahead as it would have one check earlier (Paykit spec 7.2).
    let w = World::new();
    let (_, _, request, mut wallet) = answered_during_paying(&w, |w| {
        w.router.remove(BOB_ORIGIN);
    })
    .await;
    w.rail.next(Behaviour::InSettlement([17; 32]));
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_fence_unchanged_seller_during_paying_completes_the_original_attempt() {
    use paykit_sdk::rail::{Rail, RailOutcome, FAKE_LONGEST_COMPLETION_MS};

    let w = World::new();
    let (_, _, request, mut wallet) = answered_during_paying(&w, |_| {}).await;
    w.rail.set_declaration(
        RailDeclaration::new(
            FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true),
    );
    w.rail.next(Behaviour::InSettlement([17; 32]));
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Paid {
        attempt_id,
        proof_msg_id: Some(_),
        ..
    } = paid
    else {
        panic!("{paid:?}");
    };
    let attempts = wallet.payments().await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].attempt_id, attempt_id);
    assert_eq!(attempts[0].stage, paykit_sdk::Stage::Finished);
    assert_eq!(w.rail.all_pay_calls(), [(attempt_id, 1)].into());
    assert_eq!(w.rail.all_executions(), [(attempt_id, 1)].into());
    assert!(matches!(
        w.rail.payment(attempt_id).await.unwrap(),
        Some(RailOutcome::Paid(_))
    ));
}

#[tokio::test]
async fn test_fence_unchanged_seller_cannot_authorize_a_changed_transfer() {
    let w = World::new();
    let (store, _, request, mut wallet) = answered_during_paying(&w, |_| {}).await;
    let rail = Arc::clone(&w.rail);
    // As the wallet records the seller's Dispatch confirmation, the method changes
    // what it would actually transfer for the selected endpoint.
    let key = format!(
        "ident/{}/dispatch_read",
        pubky_dispatch_core::enc::pubky_id(&request.payee)
    );
    *store.lookup_hook.lock().unwrap() = Some((
        key.into_bytes(),
        Box::new(move || {
            rail.set_transfer_amount(Some(crate::common::btc("2")));
        }),
    ));
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    // The hook runs once, as the wallet records the confirmation: a hook that never fires
    // would leave the transfer unchanged and this test proving nothing.
    assert!(
        store.lookup_hook.lock().unwrap().is_none(),
        "the seller-confirmation hook never fired"
    );
    let refusal = outcome.unwrap_err();
    assert!(
        matches!(
            refusal.refusal(),
            Some(paykit_sdk::Refusal::AttemptFailed(reason))
                if matches!(**reason, paykit_sdk::Refusal::Transfer { .. })
        ),
        "{refusal:?}"
    );
    assert!(w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_fence_new_seller_document_during_paying_holds_even_when_the_shop_remains() {
    let w = World::new();
    let (_, _, request, mut wallet) = answered_during_paying(&w, |w| {
        change_shop_on_the_dispatch_only(w, |body| body.record_max_age = Some(86_400));
    })
    .await;
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Attempted
    );
    assert!(w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_fence_older_dispatch_answer_with_a_newer_homeserver_copy_holds_the_payment() {
    let w = World::new();
    let (_, _, request, mut wallet) = answered_during_paying(&w, |w| {
        // The seller publishes a new signed document that still lists the shop. The
        // Dispatch answers the ongoing lookup with its previous signed version.
        w.bob
            .sign_next(|body| body.record_max_age = Some(86_400))
            .unwrap();
    })
    .await;
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    let attempts = wallet.payments().await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].stage, paykit_sdk::Stage::Attempted);
    assert!(w.rail.all_pay_calls().is_empty());
    let held = wallet
        .app_mut()
        .identity_of(&request.payee, false)
        .await
        .unwrap();
    assert_eq!(held.doc.version(), w.bob.body().version);
    assert!(held.homeserver_read_ms.is_some());
    assert!(held.dispatch_read_ms.is_none());
}

#[tokio::test]
async fn test_fence_unchanged_seller_then_unanswered_handoff_stays_uncertain_on_reopen() {
    let w = World::new();
    let (store, app_id, request, mut wallet) = answered_during_paying(&w, |_| {}).await;
    w.rail.next(Behaviour::LoseAnswer);
    let pending = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = pending else {
        panic!("{pending:?}")
    };
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Paying
    );
    drop(wallet);
    let mut reopened = w
        .load_on_clock(&w.alice, store, app_id, Arc::clone(&w.clock))
        .await;
    let outcomes = reopened.resume_payments().await.unwrap();
    assert!(
        matches!(outcomes.as_slice(), [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id)
    );
    assert_eq!(w.rail.all_pay_calls(), [(attempt_id, 1)].into());
    assert_eq!(w.rail.all_executions(), [(attempt_id, 1)].into());
}

#[tokio::test]
async fn test_fence_removal_answered_during_paying_not_paid() {
    let w = World::new();
    let (store, app_id, request, mut wallet) =
        answered_during_paying(&w, revoke_shop_on_the_dispatch_only).await;
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    // Nothing was submitted: the entry is written back to `Attempted`, and a resume writes
    // the attempt `failed` rather than "may be paid".
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Attempted);
    // `Paying` was journaled, and the fence stopped the call: no acceptance was queued.
    no_acceptance_queued(&store, &mut wallet).await;
    drop(wallet);
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    no_acceptance_queued(&store, &mut wallet).await;
}

#[tokio::test]
async fn test_fence_equivocation_answered_during_paying_refused() {
    let w = World::new();
    let (store, _app_id, request, mut wallet) = answered_during_paying(&w, equivocate).await;
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::AttemptFailed(inner))
                if matches!(**inner, paykit_sdk::Refusal::IdentityUnavailable(_))
        ),
        "{refused:?}"
    );
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Finished);
    assert_eq!(w.rail.pay_calls(&payment.attempt_id), 0);
    no_acceptance_queued(&store, &mut wallet).await;
}

#[tokio::test]
async fn test_fence_stop_lost_to_a_crash_stays_paying_and_uncertain() {
    let w = World::new();
    let (store, app_id, request, mut wallet) =
        answered_during_paying(&w, revoke_shop_on_the_dispatch_only).await;
    // The process dies after the fence stops the payment, before the write-back.
    store.stop_after_paying();
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    drop(wallet);
    assert!(w.rail.all_executions().is_empty());
    store.restart();
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Paying);
    // Read as possibly handed off, the safe direction: on a rail that can't tell, it stays
    // "may be paid", and nothing is paid.
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), payment.attempt_id);
    assert_eq!(w.rail.pay_calls(&payment.attempt_id), 0);
    // "May be paid" isn't a payment the method's history shows: no acceptance goes out.
    no_acceptance_queued(&store, &mut wallet).await;
}

#[tokio::test]
async fn test_acceptance_queued_once_the_call_is_made() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    // The control for `no_acceptance_queued`: the call was made, and the outbox holds the
    // one acceptance journaled.
    let journaled = store.acceptances();
    assert_eq!(journaled.len(), 1);
    assert!(wallet
        .app()
        .delivery(&journaled[0])
        .await
        .unwrap()
        .is_some());
}

/// Alice's wallet on `store`, holding bob's one-time request, its copy of the deny list 1 ms
/// short of its ten minutes.
async fn deny_copy_ending(w: &World, store: Arc<dyn StateStore>) -> (Paykit, RequestRef) {
    let mut wallet = w.wallet_on("wallet", store).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.allow_list().await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS - 1);
    (wallet, request)
}

#[tokio::test]
async fn test_final_check_deny_read_failing_before_paying_leaves_the_attempt_for_a_resume() {
    // The deny copy turns too old once the attempt is made, and the read of the list before
    // `Paying` can't reach the Dispatch: its error is the call's, nothing is paid, and the
    // attempt stays open, known unsubmitted. A new payment is refused as in progress until a
    // resume writes the attempt failed; then it pays once (Paykit spec 7.2, 8.1).
    let w = World::new();
    let store = Arc::new(HookedStore::default());
    let (mut wallet, request) = deny_copy_ending(&w, store.clone()).await;
    let (clock, dispatch) = (Arc::clone(&w.clock), w.alice.dispatch().clone());
    store.on_acceptance_journaled(Box::new(move || {
        clock.advance_ms(1);
        dispatch.fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/allow".into(),
            after: 0,
        });
    }));
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::DispatchUnavailable(_))
        ),
        "{refused:?}"
    );
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Attempted);
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            again.refusal(),
            Some(paykit_sdk::Refusal::PaymentInProgress)
        ),
        "{again:?}"
    );
    wallet.resume_payments().await.unwrap();
    assert!(w.rail.all_pay_calls().is_empty());
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    paid_once(&w, &paid);
}

#[tokio::test]
async fn test_final_check_manual_handoff_asks_nothing_once_paying_is_journaled() {
    // By hand the deny copy is judged after `Paying` with no request. A copy that turns ten
    // minutes old as `Paying` is journaled is read again from `Attempted`, before a second
    // `Paying` (Paykit spec 8.1; 14, "Payment checks"). The payment stays on its way, so no
    // write of its outcome follows the call.
    for ages in [false, true] {
        let w = World::new();
        let store = Arc::new(crate::period_payments::StageStore::default());
        let (mut wallet, request) = deny_copy_ending(&w, store.clone()).await;
        w.rail.next(paykit_sdk::rail::Behaviour::Hang);
        // At each `Paying`: the requests made and the calls of the method so far.
        let (marks, seen) = std::sync::mpsc::channel();
        let (router, rail) = (Arc::clone(&w.router), Arc::clone(&w.rail));
        let mark = move || {
            let calls: u64 = rail.all_pay_calls().values().sum();
            marks.send((router.log().len(), calls)).unwrap();
        };
        let (clock, stages) = (Arc::clone(&w.clock), store.clone());
        store.on_stage("paying", move || {
            mark();
            if ages {
                clock.advance_ms(1);
                stages.on_stage("paying", mark);
            }
        });
        let outcome = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert_eq!(w.rail.pay_calls(&outcome.attempt_id()), 1, "{outcome:?}");
        assert!(store.fired());
        let marks: Vec<_> = seen.try_iter().collect();
        assert!(marks.iter().all(|(_, calls)| *calls == 0), "{marks:?}");
        let (first, last) = (marks[0].0, marks[marks.len() - 1].0);
        let log = w.router.log();
        let reads: Vec<_> = log[first..last]
            .iter()
            .filter(|line| line.starts_with("GET") && line.contains("/allow"))
            .collect();
        assert_eq!(reads.len(), usize::from(ages), "{reads:?}");
        // The acceptance alone, which goes to bob once the method is called.
        let to_bob = |line: &String| line.contains(" https://bob-dispatch.");
        assert!(log[last..].iter().all(to_bob), "{:?}", &log[last..]);
    }
}

#[tokio::test]
async fn test_final_check_deny_copy_aging_at_a_staged_fence_keeps_the_attempt_waiting() {
    // The host's commit is made, and the deny copy turns ten minutes old as `Paying` is
    // journaled: the attempt goes on waiting, its commit kept, whether or not the phone
    // blocked bob meanwhile. The next funding reads the list first (Paykit spec 7.2 step 1).
    for blocked in [false, true] {
        let w = World::new();
        let store = Arc::new(HookedStore::default());
        let (mut wallet, request) = deny_copy_ending(&w, store.clone()).await;
        if blocked {
            let scopes = paykit_sdk::AppScopes::new().pay().manage_contacts();
            let mut phone = w.join(&w.alice, "phone", scopes.build().unwrap()).await;
            phone.block(&w.bob_id()).await.unwrap();
        }
        let clock = Arc::clone(&w.clock);
        store.on_paying(Box::new(move || clock.advance_ms(1)));
        let outcome = wallet
            .pay_request_staged(&request, PayOptions::default(), |_staged| async {
                paykit_sdk::CommitOutcome::Proceed
            })
            .await
            .outcome;
        let attempt_id = left_pending(&w, &mut wallet, outcome, true).await;
        let funded = wallet.fund_staged_attempt(attempt_id).await;
        if blocked {
            assert_eq!(
                left_pending(&w, &mut wallet, funded, true).await,
                attempt_id
            );
        } else {
            paid_once(&w, &funded);
        }
    }
}

// ---------------------------------------------------------------------------------------
// The pre-handoff budget and the floor of `orphan_after`

#[tokio::test]
async fn test_fence_attempt_past_its_pre_handoff_budget_not_paid() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    // The journal write of `Paying` takes the attempt past its budget.
    let clock = Arc::clone(&w.clock);
    store.on_paying(Box::new(move || {
        clock.advance_ms(paykit_sdk::PRE_HANDOFF_BUDGET_MS);
    }));
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::AttemptFailed(inner))
                if matches!(&**inner, paykit_sdk::Refusal::HeldForUser(paykit_sdk::HeldForUserReason::AttemptCheck(why)) if why.contains("budget"))
        ),
        "{refused:?}"
    );
    // Nothing was submitted, and the attempt is written `failed`: a new payment is a new
    // decision.
    assert!(w.rail.all_executions().is_empty());
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Finished);
    assert_eq!(w.rail.pay_calls(&payment.attempt_id), 0);
}

#[tokio::test]
async fn test_orphan_after_below_the_floor_refused() {
    let w = World::new();
    let floor = paykit_sdk::orphan_floor_s(&paykit_sdk::Rail::declaration(&*w.rail));
    assert_eq!(
        floor,
        (paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS + paykit_sdk::PRE_HANDOFF_BUDGET_MS) / 1000
    );
    let scopes = paykit_sdk::AppScopes::new().pay().build().unwrap();
    let config = PaykitConfig::default().with_orphan_after_s(floor - 1);
    let refused = Paykit::join(
        w.env(&w.alice, crate::common::store()),
        config,
        w.approve(&w.alice, "wallet", &scopes),
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(
            refused,
            paykit_sdk::PaykitError::Lib(paykit_lib::Error::Validation(_))
        ),
        "{refused:?}"
    );
    // At the floor, another app joins.
    let config = PaykitConfig::default().with_orphan_after_s(floor);
    w.join_with(&w.alice, "phone", scopes, config, crate::common::store())
        .await;
}

#[tokio::test]
async fn test_repeat_too_close_to_the_orphan_age_not_made() {
    // A resume's repeat completes, at the method's longest, only after the attempt is
    // orphaned, on the service clock taken late (the device clock plus the tolerance): it
    // isn't made, and the attempt stays "may be paid".
    let w = World::new();
    let (store, app_id, attempt_id) = in_flight(&w).await;
    w.clock.advance_ms(
        crate::common::day_window().orphan_after_s_for(&paykit_sdk::Rail::declaration(&*w.rail))
            * 1000
            - paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS
            - pubky_dispatch_core::records::CLOCK_TOLERANCE_MS,
    );
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_default_config_takes_a_one_day_rail() {
    // A rail that may take a day: the default config's `orphan_after` is that day plus the
    // pre-handoff budget, so join, load and paying all take it.
    let w = World::new();
    let mut declaration = paykit_sdk::Rail::declaration(&*w.rail);
    declaration.longest_completion_ms = 86_400_000;
    w.rail.set_declaration(declaration);
    assert_eq!(
        PaykitConfig::default().orphan_after_s_for(&declaration),
        86_400 + paykit_sdk::PRE_HANDOFF_BUDGET_MS / 1000
    );
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
}

#[tokio::test]
async fn test_fence_answer_committed_past_the_budget_not_paid() {
    // The attempt's answer is committed locally only once the pre-handoff budget and the
    // attempt's orphan age have passed, so another own app could have resolved it
    // meanwhile: the age counts from before the attempt was sent, and nothing is paid.
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let clock = Arc::clone(&w.clock);
    let past = paykit_sdk::orphan_floor_s(&paykit_sdk::Rail::declaration(&*w.rail)) * 1000;
    store.on_attempted(Box::new(move || clock.advance_ms(past + 60_000)));
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::AttemptFailed(inner))
                if matches!(**inner, paykit_sdk::Refusal::HeldForUser(
                    paykit_sdk::HeldForUserReason::AttemptCheck(_)
                ))
        ),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
}

#[tokio::test]
async fn test_acceptance_after_a_paid_outcome_goes_only_once_its_proof_is_journaled() {
    // The method reports the payment made; the process dies as the acceptance is queued.
    // On a rail with no history, only the journal can tell it paid: the proof is there, and
    // the resume reports the payment, sending its proof.
    let w = World::new();
    blind(&w);
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    store.stop_at_outbox();
    let _ = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    drop(wallet);
    let attempt_id = {
        store.restart();
        let wallet = w
            .load_on_clock(
                &w.alice,
                Arc::clone(&store) as Arc<dyn StateStore>,
                app_id,
                Arc::clone(&w.clock),
            )
            .await;
        let payment = wallet.payments().await.unwrap().remove(0);
        assert_eq!(payment.stage, paykit_sdk::Stage::RailPaid);
        payment.attempt_id
    };
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_acceptance_store_failure_leaves_the_made_payment_for_the_resume() {
    // The method makes the payment, and the store fails the commit that queues its
    // acceptance: the call tells it paid and unreported. The payment is neither lost nor
    // failed: the journal shows it paid by the method. Once the store is sound, after a
    // restart, the resume reports it paid, queues the acceptance exactly once and finishes,
    // and a second resume queues nothing more. The method was called once.
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let attempt_id = paid_while_acceptances_fail(&store, &mut wallet, &request).await;
    let listed = wallet.payments().await.unwrap().remove(0);
    assert_eq!(listed.stage, paykit_sdk::Stage::RailPaid);
    assert!(listed.paid_by_method);
    assert_eq!(queued_acceptances(&store, &wallet).await, 0);
    drop(wallet);
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { attempt_id: paid, .. }] if *paid == attempt_id),
        "{resumed:?}"
    );
    let finished = wallet.payments().await.unwrap().remove(0);
    assert_eq!(finished.stage, paykit_sdk::Stage::Finished);
    assert!(finished.paid_by_method);
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    wallet.resume_payments().await.unwrap();
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

/// Pay `request` while `store` fails every commit that queues an acceptance. That store
/// failure stops the wallet as a whole after the method's call, so the call tells the payment
/// by what the journal holds: `Paying` while the method's call runs, told pending, and
/// `RailPaid` once the method reports it paid, told paid and unreported. The store is sound
/// again afterwards. Returns the payment's attempt.
async fn paid_while_acceptances_fail(
    store: &HookedStore,
    wallet: &mut Paykit,
    request: &RequestRef,
) -> paykit_lib::AttemptId {
    store.refuse_acceptances(true);
    let outcome = wallet
        .pay_request(request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    store.refuse_acceptances(false);
    let payment = wallet.payments().await.unwrap().remove(0);
    let told = if payment.paid_by_method {
        PayOutcome::paid_unreported(payment.attempt_id)
    } else {
        PayOutcome::pending(payment.attempt_id)
    };
    assert_eq!(outcome, told);
    payment.attempt_id
}

/// How many of the acceptances `store` journaled the wallet's outbox holds.
async fn queued_acceptances(store: &HookedStore, wallet: &Paykit) -> usize {
    let mut n = 0;
    for id in store.acceptances() {
        if wallet.app().delivery(&id).await.unwrap().is_some() {
            n += 1;
        }
    }
    n
}

#[tokio::test]
async fn test_acceptance_owed_sent_with_a_users_done_on_a_pending_payment() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    w.rail.next(Behaviour::Hang);
    let attempt_id = paid_while_acceptances_fail(&store, &mut wallet, &request).await;
    assert_eq!(queued_acceptances(&store, &wallet).await, 0);
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Done,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    // The user's `done` queues the acceptance it still owed, once.
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    wallet.resume_payments().await.unwrap();
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
}

#[tokio::test]
async fn test_acceptance_of_a_pending_payment_retried_at_resume() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    w.rail.next(Behaviour::Hang);
    paid_while_acceptances_fail(&store, &mut wallet, &request).await;
    assert_eq!(queued_acceptances(&store, &wallet).await, 0);
    wallet.resume_payments().await.unwrap();
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    wallet.resume_payments().await.unwrap();
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

/// The method's own `Pending` beside a history lookup that was asked and failed is no answer:
/// the acceptance owed isn't released on it, and goes once the lookup answers (Paykit spec
/// 7.2 step 2).
#[tokio::test]
async fn test_acceptance_of_a_pending_payment_held_while_its_lookup_fails() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    w.rail.next(Behaviour::Hang);
    let attempt_id = paid_while_acceptances_fail(&store, &mut wallet, &request).await;
    assert_eq!(queued_acceptances(&store, &wallet).await, 0);
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Pending);
    w.rail.set_lookup_unavailable(&attempt_id, true);
    let _ = wallet.resume_payments().await;
    assert_eq!(queued_acceptances(&store, &wallet).await, 0);
    w.rail.set_lookup_unavailable(&attempt_id, false);
    wallet.resume_payments().await.unwrap();
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

/// While the handoff's own call still runs, its history isn't asked: beside the method's own
/// `Pending` the payment is running, so the acceptance owed goes, as for a history showing it
/// running (Paykit spec 7.2 step 2).
#[tokio::test]
async fn test_acceptance_of_a_pending_payment_sent_while_its_call_runs() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    w.rail.next(Behaviour::Hang);
    let attempt_id = paid_while_acceptances_fail(&store, &mut wallet, &request).await;
    w.rail
        .keep_handoff_answer(&attempt_id, paykit_sdk::rail::RailOutcome::Pending);
    w.rail.set_handoff_running(&attempt_id, true);
    w.rail.set_lookup_unavailable(&attempt_id, true);
    // Every lookup of the history, counted apart from the reads of the method's own answer.
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    fn count(rail: Arc<paykit_sdk::rail::FakeRail>, asked: Arc<std::sync::atomic::AtomicUsize>) {
        let again = Arc::clone(&rail);
        rail.during_next_lookup(move || {
            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            count(again, asked);
        });
    }
    count(Arc::clone(&w.rail), Arc::clone(&asked));
    wallet.resume_payments().await.unwrap();
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_acceptance_owed_sent_when_another_app_resolves_the_payment_done() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    w.rail.next(Behaviour::Hang);
    let attempt_id = paid_while_acceptances_fail(&store, &mut wallet, &request).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    // The method keeps no history of it, and the user marks it paid from the phone.
    w.rail.forget_history(&attempt_id);
    let mut declaration = paykit_sdk::Rail::declaration(&*w.rail);
    declaration.history = false;
    declaration.idempotent = true;
    declaration.idempotency_retention_ms = Some(7 * 24 * crate::common::HOUR_MS);
    w.rail.set_declaration(declaration);
    // Past the attempt's orphan window, another own app may resolve it (Dispatch wire 6.8).
    w.clock.advance_ms(4201 * 1000);
    let mut phone = w.wallet("phone").await;
    phone
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Done,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    // The wallet finds its attempt `done`: the payment was made, so its acceptance goes.
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    wallet.resume_payments().await.unwrap();
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

/// Alice's wallet, its payment of `request` stopped at `Attempted`, known unsubmitted, with
/// its acceptance signed and journaled: the commit after it failed.
async fn stopped_unsubmitted(w: &World) -> (Arc<HookedStore>, Paykit, paykit_lib::AttemptId) {
    blind(w);
    let (store, app_id, request) = with_a_request(w).await;
    store.fail_commit_after_acceptance();
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Attempted);
    assert_eq!(store.acceptances().len(), 1);
    (store, wallet, payment.attempt_id)
}

#[tokio::test]
async fn test_acceptance_never_sent_for_an_unsubmitted_payment_another_app_resolves_done() {
    let w = World::new();
    let (store, mut wallet, attempt_id) = stopped_unsubmitted(&w).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    // Past the attempt's orphan window, the user marks it paid from the phone.
    w.clock.advance_ms(4201 * 1000);
    let mut phone = w.wallet("phone").await;
    phone
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Done,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    // This app never called the method: its entry finishes, and the payee never sees an
    // acceptance of a payment that never ran (Paykit spec 7.2 step 2).
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    assert_eq!(queued_acceptances(&store, &wallet).await, 0);
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_acceptance_never_sent_for_an_unsubmitted_payment_its_user_marks_paid() {
    // This app never called the method, so its user can't mark the payment paid here (Paykit
    // spec 7.2). A resume ends it, with nothing paid and no acceptance sent.
    let w = World::new();
    let (store, mut wallet, attempt_id) = stopped_unsubmitted(&w).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let refused = wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Done,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(paykit_sdk::Refusal::Usage(_))),
        "{refused:?}"
    );
    wallet.resume_payments().await.unwrap();
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    assert_eq!(queued_acceptances(&store, &wallet).await, 0);
    wallet.resume_payments().await.unwrap();
    assert_eq!(queued_acceptances(&store, &wallet).await, 0);
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_acceptance_sent_earlier_is_placed_when_another_app_resolves_the_payment_done() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    // In flight: the call is made and the acceptance is queued.
    let attempt_id = pay_hanging(&w, &mut wallet, &request).await;
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    w.rail.forget_history(&attempt_id);
    let mut declaration = paykit_sdk::Rail::declaration(&*w.rail);
    declaration.history = false;
    declaration.idempotent = true;
    declaration.idempotency_retention_ms = Some(7 * 24 * crate::common::HOUR_MS);
    w.rail.set_declaration(declaration);
    w.clock.advance_ms(4201 * 1000);
    let mut phone = w.wallet("phone").await;
    phone
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Done,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    // The wallet's write placing the acceptance meets a conflict: the entry waits.
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::Conflict,
            current: serde_json::Value::Null,
        });
    wallet.resume_payments().await.unwrap();
    // The next resume places the acceptance queued before, and finishes.
    wallet.resume_payments().await.unwrap();
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["response"].is_null(), "{value}");
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_acceptance_of_a_made_payment_sent_once_confirmed_over_a_divergent_view() {
    // The method made the payment, and the store failed the commit that queues its
    // acceptance. The request record then shows divergent: the resume holds the outcome and
    // its acceptance while the record is paused, and sends it once the user confirms, the
    // view still divergent, as the outcome's own gate does: it records the payment made.
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = reload(&w, &store, app_id).await;
    paid_while_acceptances_fail(&store, &mut wallet, &request).await;
    let record = wallet.request(&request).await.unwrap().record;
    let base = Arc::clone(&store) as Arc<dyn StateStore>;
    crate::divergent::set_divergent(&base, &wallet, &record, true);
    wallet.resume_payments().await.unwrap();
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::RailPaid
    );
    assert_eq!(queued_acceptances(&store, &wallet).await, 0);
    crate::divergent::confirm(&mut wallet, &record)
        .await
        .unwrap();
    assert!(wallet.divergent_records().await.unwrap()[0].divergent);
    wallet.resume_payments().await.unwrap();
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
}

#[tokio::test]
async fn test_acceptance_queued_then_unplaced_finishes_after_a_restart() {
    // The method made the payment, and the store failed the commit that queues its
    // acceptance. A resume then queues it and saves the entry released, and the outcome's
    // batch fails at every try, as a crash there would leave it. After a restart the journal
    // still reads, and a resume places the acceptance without queueing it again, and
    // finishes.
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = reload(&w, &store, app_id).await;
    let attempt_id = paid_while_acceptances_fail(&store, &mut wallet, &request).await;
    // The outcome is written in three tries.
    for _ in 0..3 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
    }
    wallet.resume_payments().await.unwrap();
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::RailPaid);
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    drop(wallet);
    let mut wallet = reload(&w, &store, app_id).await;
    wallet.resume_payments().await.unwrap();
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    assert_eq!(queued_acceptances(&store, &wallet).await, 1);
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["response"].is_null(), "{value}");
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

/// Alice's wallet `app_id` loaded again on `store`, as after a restart.
async fn reload(w: &World, store: &Arc<HookedStore>, app_id: [u8; 16]) -> Paykit {
    w.load_on_clock(
        &w.alice,
        Arc::clone(store) as Arc<dyn StateStore>,
        app_id,
        Arc::clone(&w.clock),
    )
    .await
}

/// After a crash at `fault` in `act`, the wallet reloads from what was committed: its journal
/// reads, a resume (and, for a user's `done` cut short, the user asking again) finishes the
/// payment, and its acceptance was queued exactly once and placed. Returns whether the fault
/// was hit.
async fn crash_owed_acceptance_path(
    fault: pubky_dispatch_client::store::Fault,
    users_done: bool,
) -> bool {
    use pubky_dispatch_client::store::FaultStore;
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = reload(&w, &store, app_id).await;
    // The acceptance can't be queued: a paid payment owes it, or a pending one does.
    if users_done {
        w.rail.next(Behaviour::Hang);
    }
    let attempt_id = paid_while_acceptances_fail(&store, &mut wallet, &request).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    drop(wallet);
    let done = || paykit_sdk::Resolution::Done;
    let faulty = Arc::new(FaultStore::new(
        Arc::clone(&store) as Arc<dyn StateStore>,
        fault,
    ));
    let mut crashing = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&faulty) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let _ = if users_done {
        crashing
            .resolve_attempt(
                &obligation,
                attempt_id,
                done(),
                pubky_dispatch_client::app::UserConfirmed::new(),
            )
            .await
    } else {
        crashing.resume_payments().await.map(|_| ())
    };
    let hit = faulty.stopped();
    drop(crashing);
    let mut wallet = reload(&w, &store, app_id).await;
    wallet.resume_payments().await.unwrap();
    if users_done && wallet.payments().await.unwrap()[0].stage != paykit_sdk::Stage::Finished {
        let _ = wallet
            .resolve_attempt(
                &obligation,
                attempt_id,
                done(),
                pubky_dispatch_client::app::UserConfirmed::new(),
            )
            .await;
        wallet.resume_payments().await.unwrap();
    }
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished,
        "{fault:?}"
    );
    assert_eq!(queued_acceptances(&store, &wallet).await, 1, "{fault:?}");
    let value = crate::outcome_record::record_value(&mut wallet, &request)
        .await
        .unwrap();
    assert!(!value["response"].is_null(), "{fault:?}: {value}");
    assert_eq!(w.rail.executions(&attempt_id), 1, "{fault:?}");
    hit
}

/// Every commit point of `users_done`'s path, stopping after and before each.
async fn crash_at_every_commit(users_done: bool) {
    use pubky_dispatch_client::store::Fault;
    for stop in [Fault::StopAfter as fn(u64) -> Fault, Fault::StopBefore] {
        let mut n = 1;
        while crash_owed_acceptance_path(stop(n), users_done).await {
            n += 1;
            assert!(n < 64, "the path never finished");
        }
        assert!(n > 1, "the path commits");
    }
}

#[tokio::test]
async fn test_crash_finishing_a_made_payments_acceptance_queues_it_once() {
    crash_at_every_commit(false).await;
}

#[tokio::test]
async fn test_crash_in_a_users_done_on_a_pending_payment_queues_its_acceptance_once() {
    crash_at_every_commit(true).await;
}

#[tokio::test]
async fn test_acceptance_of_a_made_payment_restored_bare_is_placed_at_the_first_resume() {
    // Paid by the method, its acceptance not queued as the store failed, then backed up; a
    // bare restore resumes first. The records are listed before the acceptance is placed:
    // it goes into the record the Dispatch holds, and only then does the entry finish.
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = reload(&w, &store, app_id).await;
    paid_while_acceptances_fail(&store, &mut wallet, &request).await;
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::RailPaid
    );
    let backup = wallet
        .backup()
        .await
        .expect("a backup with a payment the method made");
    let backup = paykit_sdk::PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    drop(wallet);
    let mut app = Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .expect("restore of a payment the method made");
    app.resume_payments().await.unwrap();
    assert_eq!(app.payments().await.unwrap().len(), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
    assert_eq!(
        app.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::Finished
    );
    let value = crate::outcome_record::record_value(&mut app, &request)
        .await
        .unwrap();
    assert!(!value["response"].is_null(), "{value}");
    assert!(!value["proof"].is_null(), "{value}");
}

#[derive(Clone, Copy)]
enum DenyBoundary {
    Commit,
    LocalRead,
    Unavailable,
}

/// A user payment whose deny copy expires immediately before handoff.
async fn manual_deny_boundary(
    change: Option<fn(&mut paykit_sdk::BlockedPayment)>,
    boundary: DenyBoundary,
) -> (World, PayOutcome) {
    let (w, outcome) = manual_deny_boundary_result(change, boundary).await;
    (w, outcome.unwrap())
}

/// [`manual_deny_boundary`], with the call's result as it is.
async fn manual_deny_boundary_result(
    change: Option<fn(&mut paykit_sdk::BlockedPayment)>,
    boundary: DenyBoundary,
) -> (World, paykit_sdk::Result<PayOutcome>) {
    let w = World::new();
    let store = Arc::new(HookedStore::default());
    let scopes = paykit_sdk::AppScopes::new()
        .pay()
        .manage_contacts()
        .build()
        .unwrap();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            scopes.clone(),
            crate::common::day_window(),
            Arc::clone(&store) as Arc<dyn StateStore>,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut phone = w
        .join_with(
            &w.alice,
            "phone",
            scopes,
            PaykitConfig::default(),
            crate::common::store(),
        )
        .await;
    let mut shop = w.shop().await;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("0.000000001", w.clock.now_ms()),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(paykit_sdk::Refusal::Blocked { payment }) = refused.refusal() else {
        panic!("{refused:?}")
    };
    let mut payment = (**payment).clone();
    assert_eq!(payment.amount, crate::common::btc("0.00000001"));
    let options = if let Some(change) = change {
        change(&mut payment);
        PayOptions::default().with_blocked_confirmed(payment)
    } else {
        PayOptions::default()
    };
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    phone.block(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS - 1);
    let clock = Arc::clone(&w.clock);
    let dispatch = w.alice.dispatch().clone();
    let local = Arc::clone(&store);
    store.on_paying(Box::new(move || {
        if matches!(boundary, DenyBoundary::LocalRead) {
            *local.deny_hook.lock().unwrap() = Some(Box::new(move || clock.advance_ms(1)));
        } else {
            clock.advance_ms(1);
        }
        if matches!(boundary, DenyBoundary::Unavailable) {
            dispatch.fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/allow".into(),
                code: pubky_dispatch_core::http::ErrorCode::Unavailable,
                current: serde_json::Value::Null,
            });
        }
    }));
    let outcome = wallet.pay_request(&request, options).await.outcome;
    (w, outcome)
}

#[tokio::test]
async fn test_final_check_manual_handoff_refreshes_the_deny_copy_at_ten_minutes() {
    let (w, outcome) = manual_deny_boundary(None, DenyBoundary::Commit).await;
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_final_check_manual_handoff_binds_every_confirmed_payment_field() {
    let changes: [fn(&mut paykit_sdk::BlockedPayment); 5] = [
        |_| {},
        |p| p.amount = crate::common::btc("0.000000001"),
        |p| p.payee = [71; 32],
        |p| p.request.as_mut().unwrap().request_hash = [71; 32],
        |p| {
            p.period = Some(paykit_lib::periods::PeriodRef {
                starts_at: 1,
                ends_at: 2,
            })
        },
    ];
    for (i, change) in changes.into_iter().enumerate() {
        let (w, outcome) = manual_deny_boundary(Some(change), DenyBoundary::Commit).await;
        assert_eq!(
            matches!(outcome, PayOutcome::Paid { .. }),
            i == 0,
            "{i}: {outcome:?}"
        );
        assert_eq!(w.rail.all_executions().is_empty(), i != 0, "{i}");
    }
}

#[tokio::test]
async fn test_final_check_manual_confirmation_cannot_replace_a_due_deny_read() {
    // The deny list due again as `Paying` is journaled can't be read before the second
    // `Paying`: the user's confirmation of the blocked payee doesn't stand in for it. The
    // read's failure is the call's, and nothing is paid.
    let (w, outcome) = manual_deny_boundary_result(Some(|_| {}), DenyBoundary::Unavailable).await;
    let refused = outcome.unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::DispatchUnavailable(_))
        ),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_final_check_manual_deny_age_is_judged_after_the_local_read() {
    let (w, outcome) = manual_deny_boundary(None, DenyBoundary::LocalRead).await;
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_final_check_manual_override_keeps_its_selected_transfer_amount() {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    w.rail.set_transfer_amount(Some(crate::common::btc("3")));
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(paykit_sdk::Refusal::Transfer { quote, .. }) = refused.refusal() else {
        panic!("{refused:?}")
    };
    let rail = Arc::clone(&w.rail);
    store.on_paying(Box::new(move || {
        rail.set_transfer_amount(Some(crate::common::btc("1")))
    }));
    let refused = wallet
        .pay_request(
            &request,
            PayOptions::default().with_transfer_confirmed((**quote).clone()),
        )
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(paykit_sdk::Refusal::AttemptFailed(inner))
        if matches!(**inner, paykit_sdk::Refusal::Transfer { .. })),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

/// Alice's wallet on a hooked store with two of bob's requests paid: the first made by the
/// method while the store failed the commit queueing its acceptance, so it is journaled
/// `RailPaid` with its outcome unwritten, and the second in flight. Worlds are made until the
/// first comes first in the journal, which is in attempt-ID order, so a resume meets it
/// before the other. Returns the wallet, its world and the second's attempt.
async fn made_then_in_flight() -> (World, Paykit, paykit_sdk::AttemptId) {
    for _ in 0..40 {
        let w = World::new();
        let store = Arc::new(HookedStore::default());
        let mut wallet = w
            .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
            .await;
        let mut shop = w.shop().await;
        let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        paid_while_acceptances_fail(&store, &mut wallet, &first).await;
        w.rail.next(Behaviour::Hang);
        let PayOutcome::Pending { attempt_id, .. } = wallet
            .pay_request(&second, PayOptions::default())
            .await
            .outcome
            .unwrap()
        else {
            panic!("the second payment is in flight");
        };
        let order = wallet.payments().await.unwrap();
        if order[0].attempt_id == attempt_id {
            continue;
        }
        assert_eq!(order[0].stage, paykit_sdk::Stage::RailPaid);
        drop(shop);
        return (w, wallet, attempt_id);
    }
    panic!("no world put the made payment first");
}

#[tokio::test]
async fn test_resume_ends_at_the_dispatchs_answer_that_the_wallet_must_stop() {
    // The made payment's outcome write is answered that the app is no longer current, that
    // its certificate expired, or that the account awaits a recovery: a stop of the wallet
    // as a whole, which the resume returns. The second, which the method shows paid, was
    // journaled with its proof before the stop was met, from the method's history alone:
    // nothing of it goes to the Dispatch, and it stays `RailPaid`.
    use pubky_dispatch_core::http::ErrorCode as E;
    for code in [E::NotCurrent, E::CertExpired, E::RecoveryRequired] {
        let (w, mut wallet, attempt_id) = made_then_in_flight().await;
        w.rail.settle(&attempt_id, true);
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code,
                current: serde_json::Value::Null,
            });
        let resumed = wallet.resume_payments().await;
        assert_eq!(
            resumed
                .as_ref()
                .err()
                .and_then(paykit_sdk::PaykitError::code),
            Some(code),
            "{resumed:?}"
        );
        let second = wallet
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.attempt_id == attempt_id)
            .unwrap();
        assert_eq!(second.stage, paykit_sdk::Stage::RailPaid, "{code:?}");
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    }
}

#[tokio::test]
async fn test_resume_ends_when_its_first_claim_read_installs_a_recovery_notice() {
    // The first entry's payment stopped before its handoff, so the resume reads its claim
    // first. The Dispatch answers that read that the account awaits a recovery, with the
    // notice, which the client keeps. The wallet is stopped from then on: the resume returns
    // the stop. The later payment, which the method shows paid, was journaled with its proof
    // before, from the method's history alone, and nothing of it is written to the dispatch.
    for _ in 0..40 {
        let w = World::new();
        blind(&w);
        let store = Arc::new(HookedStore::default());
        let mut wallet = w
            .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
            .await;
        let mut shop = w.shop().await;
        let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        store.fail_commit_after_acceptance();
        assert!(wallet
            .pay_request(&first, PayOptions::default())
            .await
            .outcome
            .is_err());
        w.rail.next(Behaviour::Hang);
        let PayOutcome::Pending { attempt_id, .. } = wallet
            .pay_request(&second, PayOptions::default())
            .await
            .outcome
            .unwrap()
        else {
            panic!("the second payment is in flight");
        };
        let order = wallet.payments().await.unwrap();
        if order[0].attempt_id == attempt_id {
            continue;
        }
        assert_eq!(order[0].stage, paykit_sdk::Stage::Attempted);
        assert_eq!(order[1].stage, paykit_sdk::Stage::Paying);
        sighted(&w);
        w.rail.settle(&attempt_id, true);
        let generation = wallet.app().own_identity().generation();
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/claims".into(),
                code: pubky_dispatch_core::http::ErrorCode::RecoveryRequired,
                current: serde_json::json!({
                    "generation": generation,
                    "reason": "behind",
                    "permanent": false,
                }),
            });
        let resumed = wallet.resume_payments().await;
        assert!(resumed.is_err(), "{resumed:?}");
        assert!(wallet.app().recovery_required().is_some());
        let later = wallet
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.attempt_id == attempt_id)
            .unwrap();
        assert_eq!(later.stage, paykit_sdk::Stage::RailPaid);
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
        return;
    }
    panic!("no world put the stopped payment first");
}

#[tokio::test]
async fn test_resume_ends_at_a_store_failure_a_step_below_it_meets() {
    // The store fails every commit that queues an acceptance. The first payment's acceptance
    // can't be queued when it is handed off: the payment may be running, so the call tells it
    // pending, and the journal keeps it in flight. The second is handed off
    // with the store sound. Both are then shown paid. Resuming the first meets the store
    // failure again while releasing its acceptance: it ends the resume, so the second payment
    // is neither looked up nor written.
    for _ in 0..40 {
        let w = World::new();
        let store = Arc::new(HookedStore::default());
        let mut wallet = w
            .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
            .await;
        let mut shop = w.shop().await;
        let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        store.refuse_acceptances(true);
        w.rail.next(Behaviour::Hang);
        let told = wallet
            .pay_request(&first, PayOptions::default())
            .await
            .outcome;
        assert!(matches!(&told, Ok(PayOutcome::Pending { .. })), "{told:?}");
        store.refuse_acceptances(false);
        w.rail.next(Behaviour::Hang);
        let PayOutcome::Pending { attempt_id, .. } = wallet
            .pay_request(&second, PayOptions::default())
            .await
            .outcome
            .unwrap()
        else {
            panic!("the second payment is in flight");
        };
        let order = wallet.payments().await.unwrap();
        if order[0].attempt_id == attempt_id {
            continue;
        }
        assert!(order.iter().all(|p| p.stage == paykit_sdk::Stage::Paying));
        for payment in &order {
            w.rail.settle(&payment.attempt_id, true);
        }
        store.refuse_acceptances(true);
        let resumed = wallet.resume_payments().await;
        assert!(
            matches!(
                &resumed,
                Err(paykit_sdk::PaykitError::Client(
                    pubky_dispatch_client::app::AppError::Store(_)
                ))
            ),
            "{resumed:?}"
        );
        let later = wallet
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.attempt_id == attempt_id)
            .unwrap();
        assert_eq!(later.stage, paykit_sdk::Stage::Paying);
        assert_eq!(w.rail.executions(&attempt_id), 1);
        return;
    }
    panic!("no world put the first payment first");
}

/// What alice pays with one payment call.
#[derive(Clone, Copy, Debug)]
enum Payable {
    /// A one-time request, by hand.
    Request(RequestRef),
    /// Bob's public endpoint, without a request.
    Unrequested,
    /// A Billing Period, by hand.
    Period(RequestRef, PeriodRef),
    /// A Billing Period, by her policy.
    AutomaticPeriod(RequestRef, PeriodRef),
    /// Bob's public endpoint, while her Dispatch doesn't answer.
    Offline,
}

const REQUEST: usize = 0;
const UNREQUESTED: usize = 1;
const OFFLINE: usize = 4;

/// Alice's wallet on a hooked store, ready to pay: `REQUEST`, `UNREQUESTED`, a Billing Period
/// by hand, one by her policy, or `OFFLINE`.
async fn ready_to_pay(w: &World, which: usize) -> (Arc<HookedStore>, Paykit, Payable) {
    let store = Arc::new(HookedStore::default());
    let mut wallet = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await;
    let now = w.clock.now_ms();
    if which == OFFLINE {
        crate::offline_public::shop_with_endpoint(w).await;
        wallet.receive(None).await.unwrap();
        w.router.remove(w.alice.origin());
        return (store, wallet, Payable::Offline);
    }
    let mut shop = w.shop().await;
    if which == UNREQUESTED {
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let endpoint = crate::public::one_endpoint("btc-lightning-bolt12", "lno1shop");
        crate::public::publish(w, endpoint, Some(now + 86_400_000));
        return (store, wallet, Payable::Unrequested);
    }
    if which == REQUEST {
        let request = request_from(&mut shop, w.alice_id(), draft("1", now)).await;
        wallet.receive(None).await.unwrap();
        return (store, wallet, Payable::Request(request));
    }
    let recurrence =
        Recurrence::new(AnchoredRule::new(now, 1, Unit::Month).unwrap(), now, None).unwrap();
    let period = PeriodRef::from(recurrence.periods(1).unwrap().remove(0));
    let monthly = draft("1", now).with_recurrence(recurrence);
    let request = request_from(&mut shop, w.alice_id(), monthly).await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    let payable = if which == 2 {
        Payable::Period(request, period)
    } else {
        Payable::AutomaticPeriod(request, period)
    };
    (store, wallet, payable)
}

async fn pay(w: &World, wallet: &mut Paykit, payable: Payable) -> paykit_sdk::Result<PayOutcome> {
    let options = PayOptions::default;
    match payable {
        Payable::Request(request) => wallet.pay_request(&request, options()).await.outcome,
        Payable::Unrequested => {
            let payment = crate::public::public_to_bob(w);
            wallet.pay_without_request(payment).await.outcome
        }
        Payable::Period(request, period) => {
            let paying = Box::pin(wallet.pay_period(&request, &period, options()));
            paying.await.outcome
        }
        Payable::AutomaticPeriod(request, period) => by_policy(wallet, &request, &period).await,
        Payable::Offline => {
            let payment = crate::offline_public::payment(w);
            wallet.pay_without_request(payment).await.outcome
        }
    }
}

/// The one payment `wallet` keeps is open, and nothing pays it again: neither the same call
/// nor the resume once the wallet is sound, which reports it paid once and finishes it.
async fn still_open_then_paid_once(w: &World, wallet: &mut Paykit, payable: Payable) {
    let attempt_id = wallet.payments().await.unwrap()[0].attempt_id;
    if !matches!(payable, Payable::Unrequested | Payable::Offline) {
        let again = pay(w, wallet, payable).await.unwrap_err();
        assert!(
            matches!(
                again.refusal(),
                Some(paykit_sdk::Refusal::PaymentInProgress)
            ),
            "{payable:?}: {again:?}"
        );
    }
    if matches!(payable, Payable::Offline) {
        w.router.add_dispatch(w.alice.origin(), w.alice.dispatch());
        // The first resume records the attempt, as an offline payment's first one does.
        wallet.resume_payments().await.unwrap();
    }
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { attempt_id: paid, .. }] if *paid == attempt_id),
        "{payable:?}: {resumed:?}"
    );
    let finished = wallet.payments().await.unwrap();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].stage, paykit_sdk::Stage::Finished);
    let calls: Vec<_> = w.rail.all_pay_calls().into_iter().collect();
    assert_eq!(calls, [(attempt_id, 1)], "{payable:?}");
}

#[tokio::test]
async fn test_pay_whose_outcome_write_is_answered_with_a_stop_is_paid_and_unreported() {
    // The method makes the payment, and the Dispatch answers the write that follows that the
    // app is no longer current, that its certificate expired, or that the account awaits a
    // recovery: a stop of the wallet as a whole. The call never tells that as an error, which
    // would read as "not paid": the payment is paid, its outcome unwritten (`RailPaid`), and
    // kept so for the host.
    use pubky_dispatch_core::http::ErrorCode as E;
    for which in REQUEST..OFFLINE {
        for code in [E::NotCurrent, E::CertExpired, E::RecoveryRequired] {
            let w = World::new();
            let (store, mut wallet, payable) = ready_to_pay(&w, which).await;
            let dispatch = Arc::clone(w.alice.dispatch());
            store.on_paying(Box::new(move || {
                dispatch.fail_next(pubky_dispatch_client::testing::Fault::Error {
                    path: "/ops".into(),
                    code,
                    current: serde_json::Value::Null,
                })
            }));
            let outcome = pay(&w, &mut wallet, payable).await.unwrap();
            let payment = wallet.payments().await.unwrap().remove(0);
            let told = PayOutcome::paid_unreported(payment.attempt_id);
            assert_eq!(outcome, told, "{payable:?} {code:?}");
            assert_eq!(payment.stage, paykit_sdk::Stage::RailPaid);
            assert!(payment.paid_by_method);
            assert_eq!(wallet.payment_outcomes().await.unwrap(), [told]);
            if code == E::RecoveryRequired {
                // Every call meets the recovery until it is done, and nothing pays again.
                let stop = pay(&w, &mut wallet, payable).await.unwrap_err();
                assert!(
                    matches!(
                        &stop,
                        paykit_sdk::PaykitError::Client(error) if matches!(
                            error.unkept(),
                            pubky_dispatch_client::app::AppError::Refused(
                                pubky_dispatch_client::app::Refusal::RecoveryRequired { .. }
                            )
                        )
                    ),
                    "{payable:?}: {stop:?}"
                );
                assert_eq!(w.rail.pay_calls(&payment.attempt_id), 1);
                continue;
            }
            still_open_then_paid_once(&w, &mut wallet, payable).await;
        }
    }
}

#[tokio::test]
async fn test_pay_whose_store_fails_once_paid_is_paid_and_unreported() {
    // The method makes the payment and its proof is journaled; from then on every commit
    // fails. The call tells the payment paid and unreported, though that can't be kept
    // either, and the next receive returns the store failure, which is how the host learns
    // of the stop.
    for which in REQUEST..=OFFLINE {
        let w = World::new();
        let (store, mut wallet, payable) = ready_to_pay(&w, which).await;
        store.stop_after_proof_learned();
        let outcome = pay(&w, &mut wallet, payable).await.unwrap();
        let payment = wallet.payments().await.unwrap().remove(0);
        assert_eq!(
            outcome,
            PayOutcome::paid_unreported(payment.attempt_id),
            "{payable:?}"
        );
        assert_eq!(payment.stage, paykit_sdk::Stage::RailPaid);
        if which != OFFLINE {
            let stop = wallet.receive(None).await;
            assert!(
                matches!(
                    &stop,
                    Err(paykit_sdk::PaykitError::Client(
                        pubky_dispatch_client::app::AppError::Store(_)
                    ))
                ),
                "{payable:?}: {stop:?}"
            );
        }
        store.restart();
        // Her policy waits for a read that gets to the end of the feed (Paykit spec 8.1). By
        // hand the call meets the open payment.
        let payable = match payable {
            Payable::AutomaticPeriod(request, period) => {
                let held = pay(&w, &mut wallet, payable).await.unwrap_err();
                assert!(
                    matches!(
                        held.refusal(),
                        Some(paykit_sdk::Refusal::NotNow(
                            paykit_sdk::NotNowReason::ReadAgain(_)
                        ))
                    ),
                    "{held:?}"
                );
                Payable::Period(request, period)
            }
            other => other,
        };
        still_open_then_paid_once(&w, &mut wallet, payable).await;
    }
}

#[tokio::test]
async fn test_pay_whose_paid_answer_cant_be_journaled_is_pending() {
    // The method makes the payment, and the commit that journals its answer fails, as every
    // later one does. The journal shows only that the payment may have been handed off, so
    // the call tells it pending, never an error. The resume takes the payment from the
    // method's history.
    for which in REQUEST..=OFFLINE {
        let w = World::new();
        let (store, mut wallet, payable) = ready_to_pay(&w, which).await;
        store.stop_at_proof();
        let outcome = pay(&w, &mut wallet, payable).await.unwrap();
        let payment = wallet.payments().await.unwrap().remove(0);
        assert_eq!(
            outcome,
            PayOutcome::pending(payment.attempt_id),
            "{payable:?}"
        );
        assert_eq!(payment.stage, paykit_sdk::Stage::Paying);
        store.restart();
        still_open_then_paid_once(&w, &mut wallet, payable).await;
    }
}

#[tokio::test]
async fn test_pay_whose_store_fails_after_the_outcome_is_recorded_is_paid() {
    // The outcome, the record and the proof are written in one batch, and every commit after
    // it fails. The payment is recorded paid, so the call says so.
    let w = World::new();
    let (store, mut wallet, payable) = ready_to_pay(&w, REQUEST).await;
    store.stop_after_finished();
    let outcome = pay(&w, &mut wallet, payable).await.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(wallet.payment_outcomes().await.unwrap(), [outcome]);
    let payments = wallet.payments().await.unwrap();
    assert_eq!(payments[0].stage, paykit_sdk::Stage::Finished);
}

#[tokio::test]
async fn test_pay_outcome_the_call_couldnt_keep_is_told_once() {
    // The payment is running, and the commit that keeps its outcome for the host fails: the
    // call still tells it. Once the host acknowledges it, nothing tells it again (Paykit spec
    // 7.2, "Installed wallet bindings").
    let w = World::new();
    let (store, mut wallet, payable) = ready_to_pay(&w, REQUEST).await;
    w.rail.next(Behaviour::Hang);
    store.fail_kept_outcome();
    let outcome = pay(&w, &mut wallet, payable).await.unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    assert!(wallet.payment_outcomes().await.unwrap().is_empty());
    wallet.acknowledge_payment_outcome(&outcome).await.unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(!resumed.contains(&outcome), "{resumed:?}");
    assert!(wallet.payment_outcomes().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_pay_whose_failed_answer_cant_be_journaled_is_pending() {
    // The method refuses the call or reports it failed, and the commit that journals that
    // fails, as every later one does. The journal shows the payment as handed off, and a
    // resume goes by it: a method that can't tell is asked to pay again. So the call tells the
    // payment pending. An error would read as "not paid", and paying anew beside the resume's
    // call would pay twice.
    for behaviour in [Behaviour::Fail, Behaviour::Refuse] {
        for which in [REQUEST, UNREQUESTED, OFFLINE] {
            let w = World::new();
            let (store, mut wallet, payable) = ready_to_pay(&w, which).await;
            w.rail.next(behaviour);
            store.stop_at_failure();
            let outcome = pay(&w, &mut wallet, payable).await.unwrap();
            let payment = wallet.payments().await.unwrap().remove(0);
            let told = PayOutcome::pending(payment.attempt_id);
            assert_eq!(outcome, told, "{payable:?} {behaviour:?}");
            assert_eq!(payment.stage, paykit_sdk::Stage::Paying);
            store.restart();
            if which == OFFLINE {
                w.router.add_dispatch(w.alice.origin(), w.alice.dispatch());
                wallet.resume_payments().await.unwrap();
            }
            wallet.resume_payments().await.unwrap();
            let payments = wallet.payments().await.unwrap();
            assert_eq!(payments.len(), 1);
            assert_eq!(payments[0].stage, paykit_sdk::Stage::Finished);
            assert!(w.rail.all_executions().len() <= 1, "{payable:?}");
        }
    }
}

#[tokio::test]
async fn test_pay_whose_store_fails_once_the_failure_is_journaled_is_pending() {
    // The method's failure is journaled, and then the store fails. A step after it may have
    // asked the method again and seen the payment made or running, with nowhere to note it, so
    // the call doesn't tell "not paid". The resume settles the failure.
    let w = World::new();
    let (store, mut wallet, payable) = ready_to_pay(&w, REQUEST).await;
    w.rail.next(Behaviour::Fail);
    store.stop_after_failure();
    let outcome = pay(&w, &mut wallet, payable).await.unwrap();
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(outcome, PayOutcome::pending(payment.attempt_id));
    assert_eq!(payment.stage, paykit_sdk::Stage::RailFailed);
    store.restart();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id, .. }]
            if *attempt_id == payment.attempt_id),
        "{resumed:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_pay_the_method_failed_or_refused_returns_the_stop_of_its_outcome_write() {
    // Nothing was paid, on the method's own word, so an error misleads no one: the stop met
    // while writing that is returned, and the entry keeps the failure for a resume.
    use pubky_dispatch_core::http::ErrorCode as E;
    for behaviour in [Behaviour::Fail, Behaviour::Refuse] {
        let w = World::new();
        let (store, mut wallet, payable) = ready_to_pay(&w, REQUEST).await;
        w.rail.next(behaviour);
        let dispatch = Arc::clone(w.alice.dispatch());
        store.on_paying(Box::new(move || {
            dispatch.fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: E::NotCurrent,
                current: serde_json::Value::Null,
            })
        }));
        let stop = pay(&w, &mut wallet, payable).await.unwrap_err();
        assert_eq!(stop.code(), Some(E::NotCurrent), "{behaviour:?}: {stop:?}");
        let payment = wallet.payments().await.unwrap().remove(0);
        assert_eq!(payment.stage, paykit_sdk::Stage::RailFailed);
        assert!(!payment.paid_by_method);
        assert!(w.rail.all_executions().is_empty());
    }
}

/// Two of bob's requests paid by alice's wallet, both left in flight: the wallet, its world,
/// and their attempts in journal order.
async fn two_in_flight() -> (World, Paykit, [paykit_sdk::AttemptId; 2]) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let requests = [
        request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await,
        request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await,
    ];
    wallet.receive(None).await.unwrap();
    for request in &requests {
        w.rail.next(Behaviour::Hang);
        let outcome = wallet
            .pay_request(request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    }
    let order = wallet.payments().await.unwrap();
    assert!(order.iter().all(|p| p.stage == paykit_sdk::Stage::Paying));
    let attempts = [order[0].attempt_id, order[1].attempt_id];
    drop(shop);
    (w, wallet, attempts)
}

#[tokio::test]
async fn test_resume_visits_the_later_payment_past_a_lookup_that_fails() {
    // Two payments in flight, both shown paid by the method. Its history can't be read for
    // the first: a wait, so the first is left for the next resume, reported pending, and the
    // later payment is still resolved behind it, its outcome written.
    let (w, mut wallet, [first, later]) = two_in_flight().await;
    for attempt in wallet.payments().await.unwrap() {
        w.rail.settle(&attempt.attempt_id, true);
    }
    w.rail.set_lookup_unavailable(&first, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed
            .iter()
            .any(|o| matches!(o, PayOutcome::Pending { attempt_id, .. } if *attempt_id == first)),
        "{resumed:?}"
    );
    let stage = |payments: &[paykit_sdk::PaymentView], attempt| {
        payments
            .iter()
            .find(|p| p.attempt_id == attempt)
            .unwrap()
            .stage
    };
    let payments = wallet.payments().await.unwrap();
    assert_eq!(stage(&payments, first), paykit_sdk::Stage::Paying);
    assert!(
        matches!(
            stage(&payments, later),
            paykit_sdk::Stage::Finished | paykit_sdk::Stage::AcceptanceOwed
        ),
        "{payments:?}"
    );
    // The method answers again: the first is resolved too, neither paid twice.
    w.rail.set_lookup_unavailable(&first, false);
    wallet.resume_payments().await.unwrap();
    let payments = wallet.payments().await.unwrap();
    assert_ne!(stage(&payments, first), paykit_sdk::Stage::Paying);
    assert_eq!(w.rail.pay_calls(&first), 1);
    assert_eq!(w.rail.pay_calls(&later), 1);
}

#[tokio::test]
async fn test_resume_returns_a_service_answer_no_retry_passes_after_the_later_payment() {
    // The first payment stopped before its handoff, so the resume reads its claim first, and
    // the Dispatch answers that read with an error that is no stop and that no retry passes
    // (Dispatch spec 6.4). The later payment, which the method shows paid, is still resolved
    // behind it, its outcome written, and the call then returns the answer as it is, so the
    // caller learns why the first is left rather than seeing it pending at every resume.
    for _ in 0..40 {
        let w = World::new();
        blind(&w);
        let store = Arc::new(HookedStore::default());
        let mut wallet = w
            .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
            .await;
        let mut shop = w.shop().await;
        let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        store.fail_commit_after_acceptance();
        assert!(wallet
            .pay_request(&first, PayOptions::default())
            .await
            .outcome
            .is_err());
        w.rail.next(Behaviour::Hang);
        let PayOutcome::Pending { attempt_id, .. } = wallet
            .pay_request(&second, PayOptions::default())
            .await
            .outcome
            .unwrap()
        else {
            panic!("the second payment is in flight");
        };
        let order = wallet.payments().await.unwrap();
        if order[0].attempt_id == attempt_id {
            continue;
        }
        sighted(&w);
        w.rail.settle(&attempt_id, true);
        let code = pubky_dispatch_core::http::ErrorCode::PermissionMissing;
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/claims".into(),
                code,
                current: serde_json::Value::Null,
            });
        let resumed = wallet.resume_payments().await;
        assert_eq!(
            resumed
                .as_ref()
                .err()
                .and_then(paykit_sdk::PaykitError::code),
            Some(code),
            "{resumed:?}"
        );
        let later = wallet
            .payments()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.attempt_id == attempt_id)
            .unwrap();
        assert!(
            matches!(
                later.stage,
                paykit_sdk::Stage::Finished | paykit_sdk::Stage::AcceptanceOwed
            ),
            "{later:?}"
        );
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
        return;
    }
    panic!("no world put the stopped payment first");
}

#[tokio::test]
async fn test_pay_reports_paid_when_a_stop_follows_its_written_outcome() {
    // The store stops after some commit of the payment. Wherever that falls after the outcome
    // batch committed, which finishes the entry, the payment is told as paid: as `Paid`, or
    // as `PaidUnreported` where the stopped store can't be read for the outcome either.
    // Nothing later reports a finished entry, and the proof's delivery is the outbox's.
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let mut told_paid = 0;
    for after in 1..64 {
        let w = World::new();
        let (store, app_id, request) = with_a_request(&w).await;
        let faulty = Arc::new(FaultStore::new(
            Arc::clone(&store) as Arc<dyn StateStore>,
            Fault::StopAfter(after),
        ));
        let mut wallet = w
            .load_on_clock(
                &w.alice,
                Arc::clone(&faulty) as Arc<dyn StateStore>,
                app_id,
                Arc::clone(&w.clock),
            )
            .await;
        let outcome = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome;
        if !faulty.stopped() {
            assert!(
                matches!(outcome, Ok(PayOutcome::Paid { .. })),
                "{outcome:?}"
            );
            assert!(told_paid > 0, "no stop fell after the written outcome");
            return;
        }
        let journal = reload(&w, &store, app_id).await.payments().await.unwrap();
        let written = journal.first().is_some_and(|payment| {
            payment.stage == paykit_sdk::Stage::Finished && payment.paid_by_method
        });
        if matches!(outcome, Ok(PayOutcome::Paid { .. })) {
            assert!(written, "after {after} commits: {journal:?}");
        }
        if written {
            assert!(
                matches!(
                    outcome,
                    Ok(PayOutcome::Paid { .. } | PayOutcome::PaidUnreported { .. })
                ),
                "after {after} commits: {outcome:?}"
            );
            told_paid += usize::from(matches!(outcome, Ok(PayOutcome::Paid { .. })));
        }
    }
    panic!("the payment never finished without meeting the stop");
}

#[tokio::test]
async fn test_resume_releases_no_new_acceptance_while_the_payer_side_awaits_keys() {
    // The payment's acceptance couldn't be queued at its handoff, and the method then shows
    // it paid. The wallet is renewed to read more with no bundle, so the payer's side waits
    // for its keys: the resume journals the proof and signs or sends no acceptance, nor
    // anything else. Once the keys come and the records are listed, the acceptance goes.
    let w = World::new();
    let store = Arc::new(HookedStore::default());
    let mut wallet = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    store.refuse_acceptances(true);
    w.rail.next(Behaviour::Hang);
    let told = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    assert!(matches!(&told, Ok(PayOutcome::Pending { .. })), "{told:?}");
    store.refuse_acceptances(false);
    let attempt_id = wallet.payments().await.unwrap()[0].attempt_id;
    let old = wallet.app().cert().clone();
    let wider = crate::certificate::renew(
        &w,
        me,
        &paykit_sdk::AppScopes::new()
            .pay()
            .request()
            .build()
            .unwrap(),
        1_000,
    );
    wallet.receive(None).await.unwrap();
    crate::certificate::list(&w, me, &old, &wider);
    wallet.receive(None).await.unwrap();
    let summary = wallet.receive(None).await.unwrap();
    assert!(summary.scope_keys_awaited, "{summary:?}");
    w.rail.settle(&attempt_id, true);
    let journaled = store.acceptances().len();
    let before = w.router.log().len();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::PaidOutcomeUnwritten { .. }]
        ),
        "{resumed:?}"
    );
    assert_eq!(
        wallet.payments().await.unwrap()[0].stage,
        paykit_sdk::Stage::RailPaid
    );
    // No acceptance signed, queued or sent, and nothing written.
    assert_eq!(store.acceptances().len(), journaled);
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), 0);
    let writes: Vec<String> = w.router.log()[before..]
        .iter()
        .filter(|line| line.contains("/ops"))
        .cloned()
        .collect();
    assert!(writes.is_empty(), "{writes:?}");
    crate::certificate::store_bundle(&w, me, &wider);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    // The acceptance and the proof, each once.
    assert_eq!(w.bob.dispatch().entries_from(&w.alice_id()), 2);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_resume_waits_past_an_unverifiable_gateway_error_on_one_claim_read() {
    // The first payment stopped before its handoff, so the resume reads its claim first, and
    // that read is answered `503` under a key that isn't the service's, as from a proxy in
    // front of it: nothing of it is used, and it is a wait (Dispatch wire 7.1). The first is
    // reported pending, and the later payment, which the method shows paid, is resolved
    // behind it; the call returns both outcomes.
    for _ in 0..40 {
        let w = World::new();
        blind(&w);
        let store = Arc::new(HookedStore::default());
        let mut wallet = w
            .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
            .await;
        let mut shop = w.shop().await;
        let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let second = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        store.fail_commit_after_acceptance();
        assert!(wallet
            .pay_request(&first, PayOptions::default())
            .await
            .outcome
            .is_err());
        w.rail.next(Behaviour::Hang);
        let PayOutcome::Pending { attempt_id, .. } = wallet
            .pay_request(&second, PayOptions::default())
            .await
            .outcome
            .unwrap()
        else {
            panic!("the second payment is in flight");
        };
        let order = wallet.payments().await.unwrap();
        if order[0].attempt_id == attempt_id {
            continue;
        }
        let stopped = order[0].attempt_id;
        sighted(&w);
        w.rail.settle(&attempt_id, true);
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::ErrorSignedWith {
                path: "claims".into(),
                code: pubky_dispatch_core::http::ErrorCode::Unavailable,
                secret: [9; 32],
            });
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            resumed.iter().any(
                |o| matches!(o, PayOutcome::Pending { attempt_id, .. } if *attempt_id == stopped)
            ),
            "{resumed:?}"
        );
        assert!(
            resumed.iter().any(
                |o| matches!(o, PayOutcome::Paid { attempt_id: paid, .. } if *paid == attempt_id)
            ),
            "{resumed:?}"
        );
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
        return;
    }
    panic!("no world put the stopped payment first");
}

/// Where the user's resolution of a handed-off payment is cut off ([`resolved_then_stopped`]).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Interrupt {
    /// The process dies right after the batch that journals the entry finished applies.
    AfterBatch,
    /// The process dies right after the facts ask, before that batch.
    AfterFacts,
    /// That batch meets a conflict, which the user is told; the user's resolution again, on
    /// what the client read back, finishes the entry, and the process dies right after its
    /// batch applies.
    Conflict,
}

/// The user resolves a handed-off payment the method has given no word on, with `resolution`;
/// where `acceptance_owed`, its acceptance couldn't be queued when it was paid, so the
/// user's `done` places it in the same batch. The installation already keeps facts for the
/// attempt that hold no word of the method, as an Allowance ledger read can leave them. The
/// process dies where `interrupt` says. After the restart the entry reads, finished only
/// where its batch applied, and the payment the method then shows made is reported once,
/// with its proof (Paykit spec 7.2, "What a payment method declares").
async fn resolved_then_stopped(
    resolution: paykit_sdk::Resolution,
    acceptance_owed: bool,
    interrupt: Interrupt,
) {
    let w = World::new();
    let (store, app_id, request) = with_a_request(&w).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    w.rail.next(Behaviour::Hang);
    let attempt_id = if acceptance_owed {
        paid_while_acceptances_fail(&store, &mut wallet, &request).await
    } else {
        let PayOutcome::Pending { attempt_id, .. } = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap()
        else {
            panic!("the payment is in flight");
        };
        attempt_id
    };
    let facts = serde_json::json!({
        "v": 11,
        "d": {
            "attempt_id": attempt_id.to_text(),
            "proof": null,
            "paid_at_ms": null,
            "proof_msg_id": null,
            "method_failed": false,
            "failed_on_claim": false,
            "ask_again": false,
            "paid_seen": null,
            "ledger_dropped": false,
        },
    });
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("jf/{}", attempt_id.to_text()).into_bytes(),
                value: serde_json::to_vec(&facts).unwrap(),
            }],
        )
        .await
        .unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let conflict = || {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
    };
    match interrupt {
        Interrupt::AfterBatch => store.stop_after_asked(),
        Interrupt::AfterFacts => store.stop_after_facts_asked(),
        Interrupt::Conflict => conflict(),
    }
    let resolved = wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            resolution,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await;
    if interrupt == Interrupt::Conflict {
        assert_eq!(
            resolved
                .as_ref()
                .err()
                .and_then(paykit_sdk::PaykitError::code),
            Some(pubky_dispatch_core::http::ErrorCode::Conflict),
            "{resolved:?}"
        );
        assert_ne!(
            wallet.payments().await.unwrap()[0].stage,
            paykit_sdk::Stage::Finished,
            "{resolved:?}"
        );
        store.stop_after_asked();
        let _ = wallet
            .resolve_attempt(
                &obligation,
                attempt_id,
                resolution,
                pubky_dispatch_client::app::UserConfirmed::new(),
            )
            .await;
    }
    drop(wallet);
    store.restart();
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let stage = wallet.payments().await.unwrap()[0].stage;
    assert_eq!(
        stage == paykit_sdk::Stage::Finished,
        interrupt != Interrupt::AfterFacts,
        "{interrupt:?}: {stage:?}"
    );
    w.rail.settle(&attempt_id, true);
    let outcomes = wallet.resume_payments().await.unwrap();
    let paid = outcomes
        .iter()
        .filter(|o| {
            matches!(o, PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. }
                if *paid == attempt_id)
        })
        .count();
    assert_eq!(
        paid, 1,
        "{resolution:?}, acceptance owed {acceptance_owed}, {interrupt:?}: {outcomes:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_user_resolution_keeps_the_method_asked_across_a_stop_after_its_batch() {
    resolved_then_stopped(paykit_sdk::Resolution::Failed, false, Interrupt::AfterBatch).await;
    resolved_then_stopped(paykit_sdk::Resolution::Done, false, Interrupt::AfterBatch).await;
}

#[tokio::test]
async fn test_owed_acceptance_with_a_users_done_keeps_the_method_asked_across_a_stop() {
    resolved_then_stopped(paykit_sdk::Resolution::Done, true, Interrupt::AfterBatch).await;
}

#[tokio::test]
async fn test_user_resolution_stopped_after_its_facts_ask_leaves_the_payment_open() {
    // The facts ask, then the process dies before the batch: the entry still reads, open,
    // and the payment the method then shows made is reported once.
    resolved_then_stopped(paykit_sdk::Resolution::Failed, false, Interrupt::AfterFacts).await;
    resolved_then_stopped(paykit_sdk::Resolution::Done, false, Interrupt::AfterFacts).await;
    resolved_then_stopped(paykit_sdk::Resolution::Done, true, Interrupt::AfterFacts).await;
}

#[tokio::test]
async fn test_user_resolution_after_a_conflict_keeps_the_method_asked_across_a_stop() {
    // The resolution's batch meets a conflict, its owed acceptance's included; the user's
    // resolution again finishes the entry, and the method stays asked across a stop right
    // after that batch.
    resolved_then_stopped(paykit_sdk::Resolution::Failed, false, Interrupt::Conflict).await;
    resolved_then_stopped(paykit_sdk::Resolution::Done, false, Interrupt::Conflict).await;
    resolved_then_stopped(paykit_sdk::Resolution::Done, true, Interrupt::Conflict).await;
}

/// A handoff the method gives no word on, which the user resolves `unknown`, then `failed`,
/// changing only the claim. The method's history then shows the payment made, and the
/// resume that learns it is cut off right after the proof is kept: where `stopped`, the
/// process dies there; otherwise the claim can't be read once. The next resume writes the
/// outcome on the claim it reads: the payment is kept as made after `failed`, and its late
/// receipt raises the notice once (Paykit spec 7.2, 7.3).
async fn paid_after_unknown_then_failed_cut_off(stopped: bool) {
    use paykit_sdk::{NoticeKind, Resolution};
    let w = World::new();
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true),
    );
    let store = Arc::new(HookedStore::default());
    let mut wallet = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let attempt_id = pay_hanging(&w, &mut wallet, &request).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    // `unknown` is for an attempt orphaned on its claim.
    orphan(&w, &mut wallet, &obligation, attempt_id).await;
    for resolution in [Resolution::Unknown, Resolution::Failed] {
        wallet
            .resolve_attempt(
                &obligation,
                attempt_id,
                resolution,
                pubky_dispatch_client::app::UserConfirmed::new(),
            )
            .await
            .unwrap();
    }
    w.rail.settle(&attempt_id, true);
    if stopped {
        store.stop_after_proof_learned();
        let _ = wallet.resume_payments().await;
        drop(wallet);
        store.restart();
        wallet = w
            .load_on_clock(
                &w.alice,
                Arc::clone(&store) as Arc<dyn StateStore>,
                app_id,
                Arc::clone(&w.clock),
            )
            .await;
    } else {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "claims".into(),
                after: 0,
            });
        let resumed = wallet.resume_payments().await;
        assert!(
            !matches!(&resumed, Ok(outcomes) if outcomes.iter().any(
                |o| matches!(o, PayOutcome::Paid { proof_msg_id: Some(_), .. })
            )),
            "{resumed:?}"
        );
    }
    let resumed = wallet.resume_payments().await.unwrap();
    let sent = resumed
        .iter()
        .filter(|o| {
            matches!(o, PayOutcome::Paid { attempt_id: paid, proof_msg_id: Some(_), .. }
                if *paid == attempt_id)
        })
        .count();
    assert_eq!(sent, 1, "stopped {stopped}: {resumed:?}");
    let entry: serde_json::Value = serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", format!("j/{}", attempt_id.to_text()).as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(entry["d"]["failed_on_claim"], true, "stopped {stopped}");
    shop.receive(None).await.unwrap();
    w.clock
        .advance_ms(32 * pubky_dispatch_core::records::DAY_MS);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    wallet.receive(None).await.unwrap();
    let notices = wallet.notices().await.unwrap();
    assert_eq!(notices.len(), 1, "stopped {stopped}: {notices:?}");
    assert_eq!(notices[0].kind, NoticeKind::PaidAfterFailed);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_late_paid_after_unknown_then_failed_kept_as_after_failed_across_a_stop() {
    paid_after_unknown_then_failed_cut_off(true).await;
}

#[tokio::test]
async fn test_late_paid_after_unknown_then_failed_kept_as_after_failed_after_a_failed_read() {
    paid_after_unknown_then_failed_cut_off(false).await;
}

// ---------------------------------------------------------------------------------------
// The payee's copy turning ten minutes old during a first handoff

/// Alice's wallet on a store of its own, bob's request received, and her copy of his
/// identity.json read, and kept in the store, then `observed_then` run on the wallet that
/// read it, all before his Dispatch may be held; the clock is then 20 ms short of that
/// copy's ten minutes. With `held`, bob's Dispatch answers only once it is released.
async fn aging_wallet(
    w: &Arc<World>,
    held: Option<Arc<SlowDispatch>>,
    observed_then: impl AsyncFnOnce(&mut Paykit),
) -> (
    Arc<HookedStore>,
    Arc<ScriptedIdentityReads>,
    Paykit,
    RequestRef,
) {
    let (store, app_id, request) = with_a_request(w).await;
    let (reads, wallet) = aging_wallet_on(w, &store, app_id, held, observed_then).await;
    (store, reads, wallet, request)
}

/// As [`aging_wallet`], for the wallet `app_id` on `store`, whatever it holds.
async fn aging_wallet_on(
    w: &Arc<World>,
    store: &Arc<HookedStore>,
    app_id: [u8; 16],
    held: Option<Arc<SlowDispatch>>,
    observed_then: impl AsyncFnOnce(&mut Paykit),
) -> (Arc<ScriptedIdentityReads>, Paykit) {
    let mut observing = w
        .load_with(
            &w.alice,
            Arc::clone(store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
            day_window(),
        )
        .await;
    let observed = observe_payee(w, &mut observing).await;
    observed_then(&mut observing).await;
    drop(observing);
    let reads = Arc::new(ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut env = w.env(&w.alice, Arc::clone(store) as Arc<dyn StateStore>);
    env.clock = Arc::clone(&w.clock) as Arc<dyn Clock>;
    env.homeserver = Arc::clone(&reads) as Arc<dyn HomeserverReader>;
    if let Some(held) = held {
        env.transport = held as Arc<dyn Transport>;
    }
    let wallet = Paykit::load(
        env,
        day_window(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    w.clock.set_ms(observed + 10 * 60_000 - 20);
    (reads, wallet)
}

/// A commit that takes 25 ms, ageing the copy past its ten minutes, then runs `during`.
/// With `unreadable`, the next read of bob's Homeserver's identity.json fails.
fn aging_commit(
    w: &Arc<World>,
    store: &Arc<HookedStore>,
    reads: Arc<ScriptedIdentityReads>,
    unreadable: bool,
    during: impl FnOnce(&World, &HookedStore) + Send + 'static,
) -> Hook {
    let world = Arc::clone(w);
    let store = Arc::clone(store);
    Box::new(move || {
        world.clock.advance_ms(25);
        if unreadable {
            // A payment by hand asks for the copy once.
            reads.then(world.bob_id(), 0, true);
        }
        during(&world, &store);
    })
}

/// Alice pays bob's request, carried in a message, with her copy of his identity.json read
/// 20 ms short of its ten minutes when the pay gate takes it. A commit after the gate takes
/// 25 ms, then runs `during`: the one that journals the acceptance, before the final payment
/// check, or with `at_paying` the one that journals `Paying`, before the fence. With
/// `unreadable`, bob's Dispatch answers nothing, and the first read of his Homeserver's
/// identity.json after that commit fails; the payment is shown to have made that read alone.
async fn copy_aging_mid_pay(
    w: &Arc<World>,
    at_paying: bool,
    unreadable: bool,
    during: impl FnOnce(&World, &HookedStore) + Send + 'static,
) -> (paykit_sdk::Result<PayOutcome>, Paykit) {
    let held = unreadable.then(|| held_dispatch(w));
    let (store, reads, mut wallet, request) = aging_wallet(w, held, async |_| {}).await;
    let hook = aging_commit(w, &store, Arc::clone(&reads), unreadable, during);
    if at_paying {
        store.on_paying(hook);
    } else {
        store.on_acceptance_journaled(hook);
    }
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    if unreadable {
        // The failing read was taken by the payment: a read of bob's identity.json now finds no
        // failing step left in the script, and goes through.
        let after = reads.get(w.bob_id(), IDENTITY_PATH.to_string(), None).await;
        assert!(matches!(after, Ok(Some(_))), "{after:?}");
    }
    (outcome, wallet)
}

/// The payment was made with one call of the payment method.
pub(crate) fn paid_once(w: &World, outcome: &paykit_sdk::Result<PayOutcome>) {
    let Ok(PayOutcome::Paid { attempt_id, .. }) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.pay_calls(attempt_id), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

/// The attempt was written `failed` for `refusal` and the payment method never called.
async fn failed_unpaid(
    w: &World,
    wallet: &mut Paykit,
    outcome: paykit_sdk::Result<PayOutcome>,
    refusal: impl FnOnce(&paykit_sdk::Refusal) -> bool,
) {
    let refused = outcome.unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::AttemptFailed(inner)) if refusal(inner)
        ),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Finished);
    assert_eq!(w.rail.pay_calls(&payment.attempt_id), 0);
}

#[tokio::test]
async fn test_final_check_payee_copy_aging_before_the_final_check_is_paid() {
    let w = Arc::new(World::new());
    let (outcome, _) = copy_aging_mid_pay(&w, false, false, |_, _| {}).await;
    paid_once(&w, &outcome);
}

#[tokio::test]
async fn test_final_check_payee_copy_aging_at_the_fence_is_paid() {
    let w = Arc::new(World::new());
    // The stop at the fence writes the entry back to `Attempted` before the copy is read
    // again: that write is the one commit journaling `Attempted` after `Paying`.
    let written_back = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = Arc::clone(&written_back);
    let (outcome, _) = copy_aging_mid_pay(&w, true, false, move |_, store| {
        store.on_attempted(Box::new(move || {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
    })
    .await;
    paid_once(&w, &outcome);
    assert!(written_back.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_and_unreadable_writes_the_attempt_failed() {
    let w = Arc::new(World::new());
    let (outcome, mut wallet) = copy_aging_mid_pay(&w, false, true, |_, _| {}).await;
    failed_unpaid(&w, &mut wallet, outcome, |inner| {
        matches!(inner, paykit_sdk::Refusal::IdentityUnavailable(_))
    })
    .await;
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_at_the_fence_and_unreadable_writes_the_attempt_failed() {
    let w = Arc::new(World::new());
    let (outcome, mut wallet) = copy_aging_mid_pay(&w, true, true, |_, _| {}).await;
    failed_unpaid(&w, &mut wallet, outcome, |inner| {
        matches!(inner, paykit_sdk::Refusal::IdentityUnavailable(_))
    })
    .await;
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_read_again_without_the_app_refused() {
    let w = Arc::new(World::new());
    let (outcome, mut wallet) =
        copy_aging_mid_pay(&w, false, false, |w, _| publish_newer(w, shop_removed(w))).await;
    failed_unpaid(&w, &mut wallet, outcome, |inner| {
        matches!(inner, paykit_sdk::Refusal::Destination(_))
    })
    .await;
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_at_the_fence_read_again_without_the_app_refused() {
    let w = Arc::new(World::new());
    let (outcome, mut wallet) =
        copy_aging_mid_pay(&w, true, false, |w, _| publish_newer(w, shop_removed(w))).await;
    failed_unpaid(&w, &mut wallet, outcome, |inner| {
        matches!(inner, paykit_sdk::Refusal::Destination(_))
    })
    .await;
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_read_again_still_listing_the_app_is_paid() {
    let w = Arc::new(World::new());
    let (outcome, _) = copy_aging_mid_pay(&w, false, false, |w, _| {
        publish_newer(w, |body| body.record_max_age = Some(86_400));
    })
    .await;
    paid_once(&w, &outcome);
}

/// From its attempt's first write on, a payment run in turns goes on to its end in that turn,
/// whatever it reads again: one that stopped would be run anew beside its own attempt (Paykit
/// spec 7.2).
#[tokio::test]
async fn test_final_check_payee_copy_aged_after_the_first_write_ends_no_turn() {
    for at_paying in [false, true] {
        let w = Arc::new(World::new());
        let (store, reads, mut wallet, request) = aging_wallet(&w, None, async |_| {}).await;
        let hook = aging_commit(&w, &store, reads, false, |_, _| {});
        if at_paying {
            store.on_paying(hook);
        } else {
            store.on_acceptance_journaled(hook);
        }
        let paying = wallet.payee_turn(paykit_sdk::PayeeLookUp::default(), move |app| {
            Box::pin(async move { app.pay_request(&request, PayOptions::default()).await })
        });
        let paykit_sdk::PayeeTurn::Done(paid) = paying.await else {
            panic!("the payment stopped after its first write");
        };
        paid_once(&w, &paid.outcome);
    }
}

/// As [`copy_aging_mid_pay`], the read again of bob's identity.json taking the attempt past
/// its pre-handoff budget: the second pass's checks refuse it, and nothing is paid (Dispatch
/// spec 10.2).
async fn read_again_past_the_budget(at_paying: bool) {
    let w = Arc::new(World::new());
    let (store, reads, mut wallet, request) = aging_wallet(&w, None, async |_| {}).await;
    let slow = Arc::clone(&reads);
    let bob = w.bob_id();
    let hook = aging_commit(&w, &store, reads, false, move |_, _| {
        slow.then(
            bob,
            paykit_sdk::PRE_HANDOFF_BUDGET_MS - pubky_dispatch_core::records::CLOCK_TOLERANCE_MS,
            false,
        );
    });
    if at_paying {
        store.on_paying(hook);
    } else {
        store.on_acceptance_journaled(hook);
    }
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    failed_unpaid(&w, &mut wallet, outcome, |inner| {
        matches!(
            inner,
            paykit_sdk::Refusal::HeldForUser(paykit_sdk::HeldForUserReason::AttemptCheck(why))
                if why.contains("budget")
        )
    })
    .await;
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_read_again_past_the_budget_writes_the_attempt_failed() {
    read_again_past_the_budget(false).await;
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_at_the_fence_read_again_past_the_budget_writes_the_attempt_failed(
) {
    read_again_past_the_budget(true).await;
}

/// The attempt is left pending, `Attempted` and unpaid, with `commit_pending` as given.
async fn left_pending(
    w: &World,
    wallet: &mut Paykit,
    outcome: paykit_sdk::Result<PayOutcome>,
    commit_pending: bool,
) -> paykit_lib::AttemptId {
    let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
        panic!("{outcome:?}");
    };
    assert!(w.rail.all_executions().is_empty());
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.attempt_id, attempt_id);
    assert_eq!(payment.stage, paykit_sdk::Stage::Attempted);
    assert_eq!(payment.commit_pending, commit_pending);
    attempt_id
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_with_another_hold_is_not_read_again() {
    let w = Arc::new(World::new());
    // The own identity.json also passes its 60 s unconfirmed: the copy's age isn't the
    // only hold, so nothing reads it again and the attempt stays for a resume.
    let (outcome, mut wallet) =
        copy_aging_mid_pay(&w, false, false, |w, _| w.clock.advance_ms(61_000)).await;
    left_pending(&w, &mut wallet, outcome, false).await;
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_with_the_destination_expired_is_not_read_again() {
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let mut receiving = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await;
    let app_id = receiving.app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    // Bob's list, the destination of his request, expires 10 ms short of the copy's ten
    // minutes: within the commit that ages the copy (Paykit spec 5).
    let expires_at = w.clock.now_ms() + 10 * 60_000 - 10;
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        crate::common::endpoint("btc-lightning-bolt12"),
        paykit_lib::bodies::ListEndpoint {
            payload: paykit_lib::PaymentEndpointPayload::new("lno1reusable").unwrap(),
            single_use: false,
        },
    );
    let list = paykit_lib::bodies::PrivatePaymentList {
        version: crate::common::list_version(1, 1),
        payment_endpoints: endpoints,
        expires_at,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[app_id],
        "paykit.private_payment_list",
        Vec::new(),
        list,
    );
    let mut by_list = draft("1", w.clock.now_ms());
    by_list.destination = paykit_lib::bodies::RequestDestination::Any;
    by_list.accepted_endpoint_identifiers =
        Some(vec![crate::common::endpoint("btc-lightning-bolt12")]);
    let request = request_from(&mut shop, w.alice_id(), by_list).await;
    receiving.receive(None).await.unwrap();
    drop(receiving);
    let (reads, mut wallet) = aging_wallet_on(&w, &store, app_id, None, async |_| {}).await;
    let now = w.clock.now_ms();
    assert!(now < expires_at && expires_at <= now + 25);
    // The list expires with the copy's age: the destination holds the payment too, so
    // nothing reads the copy again, and the attempt stays for a resume. A read of bob's
    // identity.json would take the failing step queued here.
    let queued = Arc::clone(&reads);
    let bob = w.bob_id();
    store.on_acceptance_journaled(aging_commit(
        &w,
        &store,
        Arc::clone(&reads),
        false,
        move |_, _| queued.then(bob, 0, true),
    ));
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    left_pending(&w, &mut wallet, outcome, false).await;
    let unread = reads.get(bob, IDENTITY_PATH.to_string(), None).await;
    assert!(unread.is_err(), "{unread:?}");
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_at_the_fence_with_an_equivocating_answer_refused() {
    let w = Arc::new(World::new());
    // Bob equivocates, and alice's wallet takes only his Homeserver's copy, at a version her
    // last lookup of his Dispatch didn't see: the pay gate looks his Dispatch up, his
    // Homeserver unreadable then, and the lookup runs on, held.
    let slow = held_dispatch(&w);
    let bob = w.bob_id();
    let equivocating = Arc::clone(&w);
    let (store, reads, mut wallet, request) = aging_wallet(
        &w,
        Some(Arc::clone(&slow)),
        async move |observing: &mut Paykit| {
            equivocate(&equivocating);
            homeserver_copy(observing, &bob, true).await;
        },
    )
    .await;
    reads.then(bob, 0, true);
    // The Dispatch answers while the stop at the fence writes the entry back to
    // `Attempted`: the client refuses that answer, and the attempt is written `failed` for
    // that refusal rather than read again (Dispatch wire 3.3).
    store.on_paying(aging_commit(&w, &store, reads, false, move |_, store| {
        store.on_attempted(Box::new(move || slow.release()));
    }));
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    failed_unpaid(&w, &mut wallet, outcome, |inner| {
        matches!(inner, paykit_sdk::Refusal::IdentityUnavailable(why) if why.contains("can't be taken"))
    })
    .await;
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_at_the_fence_with_a_late_answer_removing_the_app_refused()
{
    let w = Arc::new(World::new());
    // Bob publishes a newer identity.json, and alice's wallet takes only his Homeserver's
    // copy of it, at a version her last lookup of his Dispatch didn't see. Then his shop
    // app is removed on his Dispatch only: his Homeserver still serves the copy listing it.
    // The pay gate looks his Dispatch up, his Homeserver unreadable then, and the lookup
    // runs on, held.
    let slow = held_dispatch(&w);
    let bob = w.bob_id();
    let changing = Arc::clone(&w);
    let (store, reads, mut wallet, request) = aging_wallet(
        &w,
        Some(Arc::clone(&slow)),
        async move |observing: &mut Paykit| {
            publish_newer(&changing, |body| body.record_max_age = Some(86_400));
            homeserver_copy(observing, &bob, true).await;
            revoke_shop_on_the_dispatch_only(&changing);
        },
    )
    .await;
    reads.then(bob, 0, true);
    // The Dispatch answers while the stop at the fence writes the entry back to
    // `Attempted`: the client takes that answer, under its version floor, and the retry's
    // gate judges the copy without the shop app, not the Homeserver's older one (Dispatch
    // spec 4.3; Paykit spec 4, 7.2).
    store.on_paying(aging_commit(&w, &store, reads, false, move |_, store| {
        store.on_attempted(Box::new(move || slow.release()));
    }));
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    failed_unpaid(&w, &mut wallet, outcome, |inner| {
        matches!(inner, paykit_sdk::Refusal::Destination(_))
    })
    .await;
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_at_the_fence_read_again_with_the_own_app_removed() {
    let w = Arc::new(World::new());
    let removing = Arc::clone(&w);
    let (outcome, wallet) = copy_aging_mid_pay(&w, true, false, move |_, store| {
        // While the stop at the fence writes the entry back to `Attempted`, a minute passes
        // and alice's signer removes the wallet: the retry's gate reads her identity.json
        // again and finds it no longer lists the app (Paykit spec 4).
        store.on_attempted(Box::new(move || {
            removing.clock.advance_ms(60_000);
            let app = removing.alice.identity().app_keys("wallet").app_id_bytes();
            let now = removing.clock.now_ms();
            removing
                .alice
                .next_doc(|body| {
                    body.apps.retain(|a| a.app_id != app);
                    body.removed.push(RemovedApp {
                        app_id: app,
                        distrust_from: now,
                    });
                })
                .unwrap();
        }));
    })
    .await;
    let refused = outcome.unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&paykit_sdk::Refusal::AppRemoved),
        "{refused:?}"
    );
    // The removal is told: nothing was submitted, and the entry stays `Attempted`.
    assert!(w.rail.all_executions().is_empty());
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Attempted);
    assert_eq!(w.rail.pay_calls(&payment.attempt_id), 0);
}

#[tokio::test]
async fn test_final_check_public_copy_aging_at_the_fence_is_not_read_again() {
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let mut observing = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await;
    let app_id = observing.app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    crate::public::publish(
        &w,
        crate::public::one_endpoint("btc-lightning-bolt12", "lno1shop"),
        Some(w.clock.now_ms() + 86_400_000),
    );
    let observed = observe_payee(&w, &mut observing).await;
    drop(observing);
    let reads = HookedReads::new(&w);
    let slow = held_dispatch(&w);
    slow.release();
    let mut payer = wallet(
        &w,
        Arc::clone(&store) as Arc<dyn StateStore>,
        app_id,
        &reads,
        &slow,
    )
    .await;
    w.clock.set_ms(observed + 10 * 60_000 - 20);
    // The commit of `Paying` takes the Dispatch's copy past its ten minutes. A public
    // endpoint's copy isn't read again in this call: the attempt stays for a resume
    // (Paykit spec 7.2; Dispatch spec 4.3), and a read of bob's identity.json would take
    // the step queued here.
    let clock = Arc::clone(&w.clock);
    let queued = Arc::clone(&reads);
    let bob = w.bob_id();
    store.on_paying(Box::new(move || {
        clock.advance_ms(25);
        queued.then(bob, 0, None);
    }));
    let outcome = payer
        .pay_without_request(crate::public::public_to_bob(&w))
        .await
        .outcome;
    left_pending(&w, &mut payer, outcome, false).await;
    assert_eq!(reads.steps.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn test_final_check_payee_copy_aging_at_a_staged_fence_keeps_the_commit_pending() {
    let w = Arc::new(World::new());
    let (store, reads, mut wallet, request) = aging_wallet(&w, None, async |_| {}).await;
    store.on_paying(aging_commit(&w, &store, reads, false, |_, _| {}));
    let outcome = wallet
        .pay_request_staged(&request, PayOptions::default(), |_staged| async {
            paykit_sdk::CommitOutcome::Proceed
        })
        .await
        .outcome;
    let attempt_id = left_pending(&w, &mut wallet, outcome, true).await;
    let funded = wallet.fund_staged_attempt(attempt_id).await;
    paid_once(&w, &funded);
}

/// The caller's own deadline for a staged handoff is judged after the last await before the
/// payment method's call, by the time since the last answer of the Dispatch: one that passes
/// while `Paying` is journaled ends the attempt unpaid, and one still ahead then changes
/// nothing (swap spec Section 5, "Funding deadline").
#[tokio::test]
async fn test_final_check_staged_handoff_goes_only_before_the_callers_deadline() {
    for (left_ms, pays) in [(60_000, true), (30_000, false), (0, false)] {
        let w = Arc::new(World::new());
        let (store, app_id, request) = with_a_request(&w).await;
        let mut wallet = w
            .load_with(
                &w.alice,
                Arc::clone(&store) as Arc<dyn StateStore>,
                app_id,
                Arc::clone(&w.clock),
                day_window(),
            )
            .await;
        let staged = wallet
            .pay_request_staged(&request, PayOptions::default(), |_staged| async {
                paykit_sdk::CommitOutcome::Pending
            })
            .await
            .outcome;
        let attempt_id = left_pending(&w, &mut wallet, staged, true).await;
        let clock = Arc::clone(&w.clock);
        store.on_paying(Box::new(move || clock.advance_ms(30_000)));
        let deadline_ms = w.clock.now_ms() + left_ms;
        let funded = wallet
            .fund_staged_attempt_before(attempt_id, deadline_ms)
            .await;
        if pays {
            paid_once(&w, &funded);
            continue;
        }
        let refused = funded.unwrap_err();
        let Some(Refusal::AttemptFailed(why)) = refused.refusal() else {
            panic!("{left_ms}: {refused:?}");
        };
        assert!(matches!(**why, Refusal::DeadlinePassed), "{why:?}");
        assert!(w.rail.all_pay_calls().is_empty());
        let again = wallet.fund_staged_attempt(attempt_id).await.unwrap();
        assert!(matches!(again, PayOutcome::Resolved { .. }), "{again:?}");
    }
}

#[tokio::test]
async fn test_final_check_payee_copy_aging_before_a_staged_final_check_keeps_the_commit_pending() {
    let w = Arc::new(World::new());
    let (store, reads, mut wallet, request) = aging_wallet(&w, None, async |_| {}).await;
    let outcome = wallet
        .pay_request_staged(&request, PayOptions::default(), |_staged| async {
            paykit_sdk::CommitOutcome::Pending
        })
        .await
        .outcome;
    let attempt_id = left_pending(&w, &mut wallet, outcome, true).await;
    store.on_acceptance_journaled(aging_commit(&w, &store, reads, false, |_, _| {}));
    let held = wallet.fund_staged_attempt(attempt_id).await;
    assert_eq!(left_pending(&w, &mut wallet, held, true).await, attempt_id);
    let funded = wallet.fund_staged_attempt(attempt_id).await;
    paid_once(&w, &funded);
}

// ---------------------------------------------------------------------------------------
// The payee's copy turning ten minutes old during an automatic first handoff

/// Alice's wallet subscribed to bob's monthly request, carried in a message, as
/// [`aging_wallet`] has it: her copy of his identity.json is 20 ms short of its ten minutes.
/// Returns the request and its first Billing Period, which her policy pays.
async fn aging_subscriber(
    w: &Arc<World>,
) -> (
    Arc<HookedStore>,
    Arc<ScriptedIdentityReads>,
    Paykit,
    RequestRef,
    PeriodRef,
) {
    let store = Arc::new(HookedStore::default());
    let mut subscriber = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await;
    let app_id = subscriber.app_id();
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let recurrence =
        Recurrence::new(AnchoredRule::new(now, 1, Unit::Month).unwrap(), now, None).unwrap();
    let period = PeriodRef::from(recurrence.periods(1).unwrap().remove(0));
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("1", now).with_recurrence(recurrence),
    )
    .await;
    subscriber.receive(None).await.unwrap();
    subscriber.accept_subscription(&request).await.unwrap();
    shop.receive(None).await.unwrap();
    drop(subscriber);
    let (reads, mut wallet) = aging_wallet_on(w, &store, app_id, None, async |_| {}).await;
    // An automatic payment waits for a read of this load (Paykit spec 8.1).
    wallet.receive(None).await.unwrap();
    (store, reads, wallet, request, period)
}

/// Alice's policy pays `period` of `request`.
async fn by_policy(
    wallet: &mut Paykit,
    request: &RequestRef,
    period: &PeriodRef,
) -> paykit_sdk::Result<PayOutcome> {
    Box::pin(wallet.pay_period_automatically(request, period, PeriodPrice::RequestedAmount))
        .await
        .outcome
}

#[tokio::test]
async fn test_final_check_payee_copy_aging_at_an_automatic_fence_is_paid() {
    let w = Arc::new(World::new());
    let (store, reads, mut wallet, request, period) = aging_subscriber(&w).await;
    // The stop at the fence writes the entry back to `Attempted`, and the retry runs the
    // automatic checks again, the shared reads of the deny list and the records included
    // (Paykit spec 7.2, 8.1): nothing changed, and the period is paid once.
    let written_back = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = Arc::clone(&written_back);
    store.on_paying(aging_commit(&w, &store, reads, false, move |_, store| {
        store.on_attempted(Box::new(move || {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
    }));
    let outcome = by_policy(&mut wallet, &request, &period).await;
    paid_once(&w, &outcome);
    assert!(written_back.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_at_an_automatic_fence_with_the_payee_blocked_not_paid() {
    let w = Arc::new(World::new());
    let mut manager = w
        .join(
            &w.alice,
            "manager",
            paykit_sdk::AppScopes::new()
                .pay()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    let (store, reads, mut wallet, request, period) = aging_subscriber(&w).await;
    // While the stop at the fence writes the entry back to `Attempted`, another own app
    // blocks bob: only the retry's automatic checks read the deny list after that, and
    // nothing is paid (Paykit spec 8.1).
    let bob = w.bob_id();
    store.on_paying(aging_commit(&w, &store, reads, false, move |_, store| {
        store.on_attempted(Box::new(move || {
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap()
                    .block_on(async move { manager.block(&bob).await.unwrap() })
            })
            .join()
            .unwrap();
        }));
    }));
    let outcome = by_policy(&mut wallet, &request, &period).await;
    left_pending(&w, &mut wallet, outcome, false).await;
}

// ---------------------------------------------------------------------------------------
// The payee's copy turning ten minutes old during a first handoff under an Allowance

/// Alice's wallet on `store` and `transport`, the executor of an Allowance her signer granted
/// bob's shop, expiring at `expires_at`, and bob's one-time request received. Returns the
/// Allowance's record key too.
pub(crate) async fn executor_on(
    w: &World,
    store: &Arc<impl StateStore + 'static>,
    transport: Arc<dyn Transport>,
    expires_at: Option<u64>,
) -> (Paykit, RequestRef, [u8; 32]) {
    let mut executor = w
        .join_through(
            &w.alice,
            "wallet",
            paykit_sdk::AppScopes::new()
                .allowance_execute()
                .build()
                .unwrap(),
            day_window(),
            Arc::clone(store) as Arc<dyn StateStore>,
            transport,
        )
        .await;
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new()
                .allowance()
                .request()
                .build()
                .unwrap(),
        )
        .await;
    executor.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let terms = paykit_lib::allowances::AllowanceTerms::from_json(&serde_json::json!({
        "asset": "btc", "lifetime_amount_limit": "100", "period_limits": [],
        "per_payment_amount": null, "active_from": null,
        "expires_at": expires_at.map(pubky_dispatch_core::time::rfc3339),
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    Box::pin(executor.propose_executable_allowance(
        w.bob_id(),
        terms,
        pubky_dispatch_client::app::UserConfirmed::new(),
    ))
    .await
    .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let offer = shop.allowances().await.unwrap().entries.pop().unwrap();
    Box::pin(shop.accept_allowance(&offer.record))
        .await
        .unwrap();
    Box::pin(executor.receive(None)).await.unwrap();
    let key = executor
        .allowances()
        .await
        .unwrap()
        .entries
        .pop()
        .unwrap()
        .record;
    Box::pin(executor.resume_allowance_executor(&key))
        .await
        .unwrap();
    w.rail.set_history_payer(w.alice_id());
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    Box::pin(executor.receive(None)).await.unwrap();
    (executor, request, key)
}

/// [`executor_on`] a store of its own, as [`aging_wallet`] has it: her copy of bob's
/// identity.json is 20 ms short of its ten minutes.
async fn aging_executor(
    w: &Arc<World>,
    expires_at: Option<u64>,
) -> (
    Arc<HookedStore>,
    Arc<ScriptedIdentityReads>,
    Paykit,
    RequestRef,
    [u8; 32],
) {
    let store = Arc::new(HookedStore::default());
    let (executor, request, key) =
        Box::pin(executor_on(w, &store, w.router.clone(), expires_at)).await;
    let app_id = executor.app_id();
    drop(executor);
    let (reads, mut wallet) = aging_wallet_on(w, &store, app_id, None, async |_| {}).await;
    // An automatic payment waits for a read of this load (Paykit spec 8.1).
    wallet.receive(None).await.unwrap();
    (store, reads, wallet, request, key)
}

/// Alice's wallet pays `request` under the Allowance `key`, its executor hook allowing it.
async fn by_allowance(
    wallet: &mut Paykit,
    request: &RequestRef,
    key: &[u8; 32],
) -> paykit_sdk::Result<PayOutcome> {
    Box::pin(wallet.pay_under_allowance_with(request, key, |_ctx| async {
        paykit_sdk::ExecutorDecision::Allow(paykit_sdk::ExecutorPayOptions::default())
    }))
    .await
    .outcome
}

/// The entries of the wallet's one Allowance ledger.
async fn ledger_entries(wallet: &Paykit) -> Vec<paykit_lib::allowances::LedgerEntry> {
    let records = wallet
        .app()
        .records_of("paykit.allowance_ledgers")
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    paykit_lib::allowances::Ledger::from_json(records[0].content.value().unwrap())
        .unwrap()
        .entries
}

/// As [`copy_aging_mid_pay`], the payment made under an Allowance: read again, the copy lets
/// it go, and it is paid once, on the one reservation its attempt holds (Paykit spec 7.2,
/// 8.3).
async fn allowance_copy_aging_mid_pay(at_paying: bool) {
    let w = Arc::new(World::new());
    let (store, reads, mut wallet, request, key) = aging_executor(&w, None).await;
    let hook = aging_commit(&w, &store, reads, false, |_, _| {});
    if at_paying {
        store.on_paying(hook);
    } else {
        store.on_acceptance_journaled(hook);
    }
    let outcome = by_allowance(&mut wallet, &request, &key).await;
    paid_once(&w, &outcome);
    assert_eq!(ledger_entries(&wallet).await.len(), 1);
}

#[tokio::test]
async fn test_final_check_payee_copy_aging_under_an_allowance_is_paid_once() {
    allowance_copy_aging_mid_pay(false).await;
}

#[tokio::test]
async fn test_final_check_payee_copy_aging_at_an_allowance_fence_is_paid_once() {
    allowance_copy_aging_mid_pay(true).await;
}

#[tokio::test]
async fn test_final_check_payee_copy_aged_with_the_allowance_expiring_during_the_read_again_refused(
) {
    let w = Arc::new(World::new());
    // The Allowance expires 5 s after the commit that ages the copy, and the read again of
    // bob's identity.json takes 10 s: the first pass's checks find it current, and the
    // retry's find it expired. Nothing was submitted, so the attempt is written `failed`
    // (Paykit spec 8.3).
    let expires_at = w.clock.now_ms() + 10 * 60_000 + 5_000;
    let (store, reads, mut wallet, request, key) = aging_executor(&w, Some(expires_at)).await;
    let aged = w.clock.now_ms() + 25;
    assert!(aged < expires_at && expires_at <= aged + 10_000);
    let slow = Arc::clone(&reads);
    let bob = w.bob_id();
    store.on_acceptance_journaled(aging_commit(&w, &store, reads, false, move |_, _| {
        slow.then(bob, 10_000, false);
    }));
    let outcome = by_allowance(&mut wallet, &request, &key).await;
    failed_unpaid(&w, &mut wallet, outcome, |inner| {
        matches!(
            inner,
            paykit_sdk::Refusal::NotAutomatic(why) if why.contains("Allowance expired")
        )
    })
    .await;
    let entries = ledger_entries(&wallet).await;
    assert_eq!(entries.len(), 1);
    assert!(
        format!("{:?}", entries[0].outcome).contains("Failed"),
        "{:?}",
        entries[0].outcome
    );
}

// ---------------------------------------------------------------------------------------
// What another own app writes around the one pass of reads before a handoff under an Allowance

/// What another app of alice's writes while her executor pays bob's request.
#[derive(Clone, Copy, Debug)]
enum OtherWrites {
    /// It ends the Allowance.
    End,
    /// It blocks bob.
    Block,
}

/// Another app of alice's that ends her Allowances and blocks.
async fn manager(w: &World) -> Paykit {
    let scopes = paykit_sdk::AppScopes::new().allowance().manage_contacts();
    w.join(&w.alice, "manager", scopes.build().unwrap()).await
}

impl OtherWrites {
    async fn run(self, bob: [u8; 32], manager: &mut Paykit, allowance: &[u8; 32]) {
        Box::pin(manager.receive(None)).await.unwrap();
        match self {
            Self::End => {
                Box::pin(manager.end_allowance(allowance)).await.unwrap();
            }
            Self::Block => manager.block(&bob).await.unwrap(),
        }
    }
}

#[tokio::test]
async fn test_final_check_allowance_ended_or_payee_blocked_around_its_reads() {
    // Another app ends the Allowance or blocks bob once the attempt's batch is in: the pass
    // before `Paying` reads it, and nothing is paid. Written while `Paying` is journaled, after
    // the pass, it is too late for this payment (Paykit spec 8.3; 14, "Payment checks").
    for write in [OtherWrites::End, OtherWrites::Block] {
        for before in [true, false] {
            let w = World::new();
            let store = Arc::new(HookedStore::default());
            let (mut wallet, request, key) =
                Box::pin(executor_on(&w, &store, w.router.clone(), None)).await;
            let (mut manager, bob) = (Box::pin(manager(&w)).await, w.bob_id());
            let hook: Hook = Box::new(move || {
                std::thread::spawn(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .build()
                        .unwrap()
                        .block_on(write.run(bob, &mut manager, &key));
                })
                .join()
                .unwrap();
            });
            if before {
                // Nothing is read between the batch and the pass.
                store.on_attempted(hook);
            } else {
                store.on_paying(hook);
            }
            let outcome = by_allowance(&mut wallet, &request, &key).await;
            if before {
                left_pending(&w, &mut wallet, outcome, false).await;
            } else {
                paid_once(&w, &outcome);
            }
        }
    }
}

#[tokio::test]
async fn test_final_check_reopened_before_paying_reads_everything_again() {
    // The pass is answered and lets the payment go, but the wallet stops before `Paying` is
    // saved. Opened again it goes by nothing that pass read: a block or the Allowance's end
    // that another app writes meanwhile holds the attempt, and with neither it is paid once.
    for write in [None, Some(OtherWrites::Block), Some(OtherWrites::End)] {
        let w = World::new();
        let store = Arc::new(HookedStore::default());
        let (mut wallet, request, key) =
            Box::pin(executor_on(&w, &store, w.router.clone(), None)).await;
        let mut manager = Box::pin(manager(&w)).await;
        let app_id = wallet.app_id();
        let staged = Box::pin(wallet.pay_under_allowance_staged(
            &request,
            &key,
            |_ctx| async {
                paykit_sdk::ExecutorDecision::Allow(paykit_sdk::ExecutorPayOptions::default())
            },
            |_staged| async { paykit_sdk::CommitOutcome::Pending },
        ))
        .await
        .outcome;
        let attempt_id = left_pending(&w, &mut wallet, staged, true).await;
        store.fail_the_paying_journal_once();
        let from = w.router.log().len();
        let stopped = Box::pin(wallet.fund_staged_attempt(attempt_id)).await;
        assert!(stopped.is_err(), "{write:?}: {stopped:?}");
        let list_reads = |from: usize| {
            let read = |line: &&String| line.starts_with("GET") && line.contains("/allow");
            w.router.log()[from..].iter().filter(read).count()
        };
        assert_eq!(list_reads(from), 1, "{write:?}: the pass was answered");
        assert!(w.rail.all_pay_calls().is_empty());
        drop(wallet);
        let mut wallet = w
            .load_with(
                &w.alice,
                Arc::clone(&store) as Arc<dyn StateStore>,
                app_id,
                Arc::clone(&w.clock),
                day_window(),
            )
            .await;
        // An automatic payment waits for a read of this load (Paykit spec 8.1). The other app
        // writes after it, so only the payment's own reads can show it.
        Box::pin(wallet.receive(None)).await.unwrap();
        assert!(w.rail.all_pay_calls().is_empty());
        if let Some(write) = write {
            write.run(w.bob_id(), &mut manager, &key).await;
        }
        let from = w.router.log().len();
        let outcome = Box::pin(wallet.fund_staged_attempt(attempt_id)).await;
        if write.is_some() {
            assert!(
                !matches!(outcome, Ok(PayOutcome::Paid { .. })),
                "{outcome:?}"
            );
            assert!(w.rail.all_pay_calls().is_empty(), "{write:?}");
        } else {
            assert_eq!(list_reads(from), 1);
            paid_once(&w, &outcome);
        }
    }
}

// ---------------------------------------------------------------------------------------
// The payment deadline at every handoff (Paykit spec 7.2 step 1, "Handoff window")

/// A first handoff with no wait whose journal write of `Paying` takes the clock `advance_ms`
/// on, for a request whose payment deadline is 20 seconds after the attempt: less than the
/// own identity's freshness, so only the deadline can stop it.
async fn first_handoff_across(advance_ms: u64) -> (World, paykit_sdk::Result<PayOutcome>) {
    let w = World::new();
    let now = w.clock.now_ms();
    let (store, app_id, request) =
        with_a_request_of(&w, draft("1", now).with_payment_deadline_ms(now + 20_000)).await;
    let clock = Arc::clone(&w.clock);
    store.on_paying(Box::new(move || clock.advance_ms(advance_ms)));
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    (w, outcome)
}

#[tokio::test]
async fn test_handoff_window_deadline_passing_before_the_first_handoff_not_paid() {
    // (k): no wait; the payment deadline passes before the handoff, and before the allowance
    // has: nothing is submitted and the attempt is written `failed`.
    let (w, outcome) = first_handoff_across(20_001).await;
    let refused = outcome.unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::AttemptFailed(inner))
                if **inner == paykit_sdk::Refusal::DeadlinePassed
        ),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_handoff_window_deadline_last_millisecond_first_handoff_paid() {
    // The payment deadline is inclusive: a handoff at its last millisecond goes.
    let (w, outcome) = first_handoff_across(20_000).await;
    let paid = outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_handoff_window_repeat_past_the_payment_deadline_not_made() {
    // (l): on an idempotent method with no history, the wallet stopped after journaling
    // `Paying` and before the call. At its restart the payment deadline has passed before
    // the final check before the repeat: no call, and the attempt stays open as possibly
    // paid.
    let (w, store, app_id, attempt_id) = stopped_before_the_rail_with(Some(60 * 60_000)).await;
    w.clock.advance_ms(61 * 60_000);
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Paying);
}

#[tokio::test]
async fn test_handoff_window_repeat_before_the_payment_deadline_made_once() {
    // (l), the variant: the final check before the repeat comes before the deadline, and the
    // repeat goes under the same attempt ID.
    let (w, store, app_id, attempt_id) = stopped_before_the_rail_with(Some(60 * 60_000)).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&store) as Arc<dyn StateStore>,
            app_id,
            Arc::clone(&w.clock),
        )
        .await;
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_handoff_window_cancellation_before_the_records_read_written_failed() {
    // A waiting attempt goes on. The payee cancels and another own app records it before the
    // final check reads the request: the wait ends `failed`, and nothing is paid (Paykit spec
    // 7.2 step 1, 8.1).
    let (w, attempt_id, outcome) = Box::pin(cancelled_around_the_final_check(true)).await;
    let refused = outcome.unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::AttemptFailed(inner))
                if **inner == paykit_sdk::Refusal::Cancelled
        ),
        "{refused:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_handoff_window_cancellation_after_the_records_read_paid_once() {
    // The same, recorded right after the final check's one read of the request, which showed it
    // open: too late for this payment (Paykit spec 14, "Payment checks").
    let (w, attempt_id, outcome) = Box::pin(cancelled_around_the_final_check(false)).await;
    paid_once(&w, &outcome);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

/// Alice's wallet goes on with a staged attempt that waited. Bob cancels the request and
/// another app of hers records it once the acceptance is journaled, `before` the final check
/// reads the request, or right after that read. Returns the attempt and how it ended.
async fn cancelled_around_the_final_check(
    before: bool,
) -> (World, paykit_sdk::AttemptId, paykit_sdk::Result<PayOutcome>) {
    let w = World::new();
    let store = Arc::new(HookedStore::default());
    let reads = Arc::new(crate::common::ReadHook::new(Arc::clone(&w.router)));
    let mut wallet = w
        .join_through(
            &w.alice,
            "wallet",
            paykit_sdk::AppScopes::new().pay().build().unwrap(),
            paykit_sdk::PaykitConfig::default(),
            Arc::clone(&store) as Arc<dyn StateStore>,
            Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::transport::Transport>,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request_staged(
            &request,
            PayOptions::default().with_orphan_after_s(2 * 86_400),
            |_staged| async { paykit_sdk::CommitOutcome::Pending },
        )
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let mut phone = w.wallet("phone").await;
    let cancel = move || {
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async {
                    let record = shop.payee_activity().await.unwrap()[0].record;
                    shop.cancel_sent_request(&record, None).await.unwrap();
                    phone.receive(None).await.unwrap();
                })
        })
        .join()
        .unwrap();
    };
    let armed = Arc::clone(&reads);
    store.on_acceptance_journaled(Box::new(move || {
        if before {
            cancel();
        } else {
            armed.after_read("/records/", cancel);
        }
    }));
    let outcome = wallet.fund_staged_attempt(attempt_id).await;
    assert_eq!(reads.fired(), !before);
    (w, attempt_id, outcome)
}

#[tokio::test]
async fn test_final_check_public_record_expiring_after_the_pay_gate_fails_the_attempt() {
    // Bob's record expires 30 s after it is published. Alice pays his request to his
    // public endpoint, and the record expires once the acceptance is journaled: after the pay
    // gate, while every copy is still fresh, so only the final payment check sees it. The
    // first handoff submitted nothing, so its attempt is written `failed`, never left open
    // (Paykit spec 4, 7.2).
    let w = World::new();
    let store = Arc::new(HookedStore::default());
    let mut payer = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await;
    payer.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let mut invoice = draft("1", w.clock.now_ms());
    invoice.destination = paykit_lib::bodies::RequestDestination::Any;
    let request = request_from(&mut shop, w.alice_id(), invoice).await;
    payer.receive(None).await.unwrap();
    // Within the own identity.json's 60 s confirmation, so only the record has expired.
    let expires = w.clock.now_ms() + 30_000;
    crate::public::publish(
        &w,
        crate::public::one_endpoint("btc-lightning-bolt12", "lno1shop"),
        Some(expires),
    );
    let clock = Arc::clone(&w.clock);
    store.on_acceptance_journaled(Box::new(move || clock.set_ms(expires + 1_000)));
    let result = payer
        .pay_request(&request, crate::public::public_to_bob(&w).options)
        .await
        .outcome;
    let refused = result.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(paykit_sdk::Refusal::AttemptFailed(reason)) if matches!(reason.as_ref(), paykit_sdk::Refusal::Destination(_))),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    let attempt = payer.payments().await.unwrap().remove(0);
    assert_eq!(attempt.stage, paykit_sdk::Stage::Finished);
}

#[tokio::test]
async fn test_final_check_public_endpoint_changed_before_the_attempt_keeps_its_refusal() {
    // Alice reads bob's public endpoints, and her payment is planned on his record just
    // under 10 minutes later. Her own identity.json is read again before anything is
    // written, and that read takes 5 s: her copy of bob's record ages past its 10 minutes,
    // and bob replaces the endpoint, moves it to another identifier or withdraws every
    // public endpoint meanwhile. The check before the attempt reads the record again and
    // refuses as the planning read would have: a replaced endpoint as changed, a moved or
    // withdrawn one as having no destination, with nothing written (Paykit spec 8.4). A
    // record that keeps the payload but has expired, or one that no longer verifies, shows
    // no change: each keeps the destination's refusal (Paykit spec 4, 7.2). The same holds
    // for a payment bound to the reviewed payload, and with her own Dispatch unreachable,
    // where the offline path makes that check (Paykit spec 8.4, Without the dispatch).
    for offline in [false, true] {
        for bound in [false, true] {
            for change in ["replace", "move", "withdraw", "expire", "unreadable"] {
                pre_write_change(change, bound, offline).await;
            }
        }
    }
}

async fn pre_write_change(change: &'static str, bound: bool, offline: bool) {
    let case = format!("{change}, bound {bound}, offline {offline}");
    let w = Arc::new(World::new());
    let storage = crate::common::store();
    let original = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let app_id = original.app_id();
    drop(original);
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let expires = Some(w.clock.now_ms() + 86_400_000);
    let endpoint = crate::public::one_endpoint;
    crate::public::publish(&w, endpoint("btc-lightning-bolt12", "lno1first"), expires);
    // Another app of bob's fails every read: a payment that names no app reads it too, and
    // a withdrawal's refusal names that failure as the read that planned the payment would.
    let tips = w
        .join(
            &w.bob,
            "tips",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    let broken = tips.app_id();
    crate::public::publish_app_at(
        &w,
        "tips",
        serde_json::json!({ "public_endpoints": { "btc-lightning-bolt12": 7 } }),
        w.clock.now_ms(),
        expires,
    );
    let reads = HookedReads::new(&w);
    let mut env = w.env(&w.alice, storage);
    env.homeserver = Arc::clone(&reads) as Arc<dyn HomeserverReader>;
    let mut payer = Paykit::load(
        env,
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    payer.receive(None).await.unwrap();
    let reviewed = payer
        .public_endpoints(&w.bob_id(), None)
        .await
        .unwrap()
        .endpoints
        .remove(0);
    w.clock.advance_ms(10 * 60_000 - 2_000);
    if offline {
        // The deny list is read fresh before her Dispatch goes away.
        payer.receive(None).await.unwrap();
    }
    let changed = Arc::clone(&w);
    reads.then(
        w.alice_id(),
        5_000,
        Some(Box::new(move || {
            let member = match change {
                "replace" => endpoint("btc-lightning-bolt12", "lno1next"),
                "move" => endpoint("btc-lightning-bolt12-b", "lno1first"),
                "expire" => endpoint("btc-lightning-bolt12", "lno1first"),
                _ => serde_json::json!({ "public_endpoints": {} }),
            };
            let now = changed.clock.now_ms();
            if change == "unreadable" {
                let app_id = changed.bob.identity().app_keys("shop").app_id_bytes();
                let path = pubky_dispatch_core::records::app_record_path(&app_id);
                changed
                    .homeserver
                    .put(changed.bob_id(), &path, b"not a record".to_vec());
                return;
            }
            let expires = if change == "expire" {
                Some(now)
            } else {
                expires
            };
            crate::public::publish_app_at(&changed, "shop", member, now, expires);
        })),
    );
    let mut options = PayOptions::default()
        .with_mode(paykit_sdk::PaymentMode::Public(
            pubky_dispatch_client::app::UserConfirmed::new(),
        ))
        .with_endpoint(reviewed.endpoint_id.clone());
    if bound {
        options = options
            .with_list_app(reviewed.app_id)
            .with_expected_payload_hash(reviewed.payload_hash());
    }
    if offline {
        w.router.remove(w.alice.origin());
    }
    let payment = paykit_sdk::UnrequestedPayment::new(w.bob_id(), crate::common::btc("0.001"))
        .with_options(options);
    let paid = payer.pay_without_request(payment).await;
    let failures = paid.public_failures;
    let refused = paid.outcome.unwrap_err();
    assert!(
        reads.steps.lock().unwrap().is_empty(),
        "{case}: {refused:?}"
    );
    let refusal = refused.refusal().cloned().unwrap();
    match change {
        "replace" => assert_eq!(
            refusal,
            paykit_sdk::Refusal::HeldForUser(paykit_sdk::HeldForUserReason::PublicEndpointChanged),
            "{case}: {refused:?}"
        ),
        "expire" | "unreadable" => assert!(
            matches!(refusal, paykit_sdk::Refusal::Destination(_)),
            "{case}: {refused:?}"
        ),
        _ => {
            let paykit_sdk::Refusal::NoDestination(text) = &refusal else {
                panic!("{case}: {refused:?}");
            };
            let failure = format!("app {}", pubky_dispatch_core::enc::zbase32_encode(&broken));
            assert_eq!(text.contains(&failure), !bound, "{case}: {text}");
            // The result names the same failure, as the read that planned the payment did.
            let told: Vec<_> = failures
                .iter()
                .filter(|failure| failure.app_id == broken)
                .collect();
            assert_eq!(told.len(), usize::from(!bound), "{case}: {failures:?}");
            assert!(
                told.iter().all(|failure| matches!(
                    failure.reason,
                    paykit_sdk::app_records::PublicAppFailureReason::Refused(_)
                )),
                "{case}: {failures:?}"
            );
        }
    }
    assert!(w.rail.all_executions().is_empty(), "{case}");
    assert!(payer.payments().await.unwrap().is_empty(), "{case}");
}

#[tokio::test]
async fn test_final_check_public_record_expiring_at_the_paying_commit_fails_the_attempt() {
    // Bob's record expires at the very moment alice's payment journals `Paying`: after the
    // final payment check and before the method's call. Expired at that time, by the rule
    // that a destination has expired once its expiry is at or before the clock, the fence
    // refuses it, and the first handoff, which submitted nothing, is written `failed`
    // (Paykit spec 4, 7.2).
    let w = World::new();
    let store = Arc::new(HookedStore::default());
    let mut payer = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    // Within the own identity.json's 60 s confirmation, so only the record has expired.
    let expires = w.clock.now_ms() + 30_000;
    crate::public::publish(
        &w,
        crate::public::one_endpoint("btc-lightning-bolt12", "lno1shop"),
        Some(expires),
    );
    let clock = Arc::clone(&w.clock);
    store.on_paying(Box::new(move || clock.set_ms(expires)));
    let refused = payer
        .pay_without_request(crate::public::public_to_bob(&w))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(paykit_sdk::Refusal::AttemptFailed(reason)) if matches!(reason.as_ref(), paykit_sdk::Refusal::Destination(_))),
        "{refused:?}"
    );
    assert_eq!(w.clock.now_ms(), expires, "the Paying commit ran");
    assert!(w.rail.all_executions().is_empty());
    let attempt = payer.payments().await.unwrap().remove(0);
    assert_eq!(attempt.stage, paykit_sdk::Stage::Finished);
}

#[tokio::test]
async fn test_final_check_refreshed_record_shorter_deadline_governs_the_fence() {
    // Alice's payment is planned on bob's record. Once the attempt is recorded, her copy
    // ages and bob republishes the same payload with another deadline: the pay gate reads
    // it again, and it still carries the endpoint. At the `Paying` commit the sooner of the
    // two deadlines passes. A sooner deadline on the newer record governs the fence, and a
    // later one never extends the deadline of the record first kept: either way the first
    // handoff is refused and written `failed`, never paid (Paykit spec 4, 7.2).
    for sooner in [true, false] {
        let w = Arc::new(World::new());
        let store = Arc::new(HookedStore::default());
        let app_id = w
            .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
            .await
            .app_id();
        let reads = GatedOwnRead::new(&w);
        let mut payer = on_reads(&w, &store, app_id, &reads).await;
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let endpoint = || crate::public::one_endpoint("btc-lightning-bolt12", "lno1shop");
        let read = w.clock.now_ms();
        let (near, far) = (read + 10 * 60_000 + 40_000, read + 86_400_000);
        let (first, next) = if sooner { (far, near) } else { (near, far) };
        crate::public::publish(&w, endpoint(), Some(first));
        assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
        w.clock.set_ms(read + 9 * 60_000);
        let changed = Arc::clone(&w);
        let counted = Arc::clone(&reads);
        let published = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
        let reads_then = Arc::clone(&published);
        store.on_attempted(Box::new(move || {
            changed.clock.set_ms(read + 10 * 60_000 + 20_000);
            let now = changed.clock.now_ms();
            crate::public::publish_app_at(&changed, "shop", endpoint(), now, Some(next));
            reads_then.store(counted.record_reads(), std::sync::atomic::Ordering::SeqCst);
        }));
        let clock = Arc::clone(&w.clock);
        store.on_paying(Box::new(move || clock.set_ms(near)));
        let refused = payer
            .pay_without_request(crate::public::public_to_bob(&w))
            .await
            .outcome
            .unwrap_err();
        assert!(
            failed_for_destination(refused.refusal()),
            "sooner {sooner}: {refused:?}"
        );
        // The record republished once the attempt was recorded was read again.
        let published = published.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            published != usize::MAX && reads.record_reads() > published,
            "sooner {sooner}"
        );
        assert_eq!(
            w.clock.now_ms(),
            near,
            "sooner {sooner}: the Paying commit ran"
        );
        assert!(w.rail.all_executions().is_empty(), "sooner {sooner}");
        let attempt = payer.payments().await.unwrap().remove(0);
        assert_eq!(
            attempt.stage,
            paykit_sdk::Stage::Finished,
            "sooner {sooner}"
        );
    }
}

#[tokio::test]
async fn test_final_check_refreshed_record_shorter_deadline_survives_a_restart() {
    // Alice's staged payment is planned on bob's record, which runs for a day. Once the
    // attempt is recorded, her copy ages and bob republishes the same payload with a
    // deadline 20 s away: the pay gate reads it again, and the host's commit stage leaves
    // the attempt pending. Her wallet restarts, bob republishes once more with a deadline a
    // day away, and the host funds the attempt after the sooner deadline. The journal kept
    // the sooner record, so the attempt is refused and written `failed`, never paid
    // (Paykit spec 4, 7.2).
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let payer = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await;
    let app_id = payer.app_id();
    let mut payer = payer;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let endpoint = || crate::public::one_endpoint("btc-lightning-bolt12", "lno1shop");
    let read = w.clock.now_ms();
    crate::public::publish(&w, endpoint(), Some(read + 86_400_000));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(read + 9 * 60_000);
    let near = read + 10 * 60_000 + 40_000;
    let changed = Arc::clone(&w);
    store.on_attempted(Box::new(move || {
        changed.clock.set_ms(read + 10 * 60_000 + 20_000);
        let now = changed.clock.now_ms();
        crate::public::publish_app_at(&changed, "shop", endpoint(), now, Some(near));
    }));
    let outcome = payer
        .pay_without_request_staged(crate::public::public_to_bob(&w), |_staged| async {
            paykit_sdk::CommitOutcome::Pending
        })
        .await
        .outcome;
    let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
        panic!("{outcome:?}");
    };
    drop(payer);
    let mut payer = Paykit::load(
        w.env(&w.alice, Arc::clone(&store) as Arc<dyn StateStore>),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    w.clock.set_ms(near - 5_000);
    let now = w.clock.now_ms();
    crate::public::publish_app_at(&w, "shop", endpoint(), now, Some(read + 86_400_000));
    w.clock.set_ms(near + 1_000);
    let refused = payer.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(paykit_sdk::Refusal::AttemptFailed(reason)) if matches!(reason.as_ref(), paykit_sdk::Refusal::Destination(_))),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_final_check_shorter_deadline_read_before_the_attempt_governs_the_handoff() {
    // Alice reads bob's public endpoints, and her payment is planned on his record, which
    // runs for a day, just under 10 minutes later. Her own identity.json is read again
    // before anything is written and that read takes 5 s: her copy ages, and bob republishes
    // the same payload with a deadline 30 s away. The check before the attempt reads it
    // again and it still carries the endpoint, so the attempt is recorded on it. At the
    // `Paying` commit that deadline passes: the handoff is refused and nothing is paid, with
    // her Dispatch reachable or not (Paykit spec 4, 7.2).
    for offline in [false, true] {
        let w = Arc::new(World::new());
        let store = Arc::new(HookedStore::default());
        let original = w
            .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
            .await;
        let app_id = original.app_id();
        drop(original);
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let endpoint = || crate::public::one_endpoint("btc-lightning-bolt12", "lno1shop");
        crate::public::publish(&w, endpoint(), Some(w.clock.now_ms() + 86_400_000));
        let reads = HookedReads::new(&w);
        let mut env = w.env(&w.alice, Arc::clone(&store) as Arc<dyn StateStore>);
        env.homeserver = Arc::clone(&reads) as Arc<dyn HomeserverReader>;
        let mut payer = Paykit::load(
            env,
            PaykitConfig::default(),
            app_id,
            Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        payer.receive(None).await.unwrap();
        // The deny list is due again at the receive below, bob's copy not yet.
        w.clock.advance_ms(2_000);
        assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
        w.clock.advance_ms(10 * 60_000 - 2_000);
        if offline {
            payer.receive(None).await.unwrap();
        }
        let near = w.clock.now_ms() + 5_000 + 30_000;
        let changed = Arc::clone(&w);
        reads.then(
            w.alice_id(),
            5_000,
            Some(Box::new(move || {
                let now = changed.clock.now_ms();
                crate::public::publish_app_at(&changed, "shop", endpoint(), now, Some(near));
            })),
        );
        let clock = Arc::clone(&w.clock);
        store.on_paying(Box::new(move || clock.set_ms(near)));
        if offline {
            w.router.remove(w.alice.origin());
        }
        // The offline path pays only an endpoint the call names.
        let payment = crate::public::public_to_bob(&w);
        let options = payment
            .options
            .clone()
            .with_endpoint(crate::common::endpoint("btc-lightning-bolt12"));
        let refused = payer
            .pay_without_request(payment.with_options(options))
            .await
            .outcome
            .unwrap_err();
        assert!(
            reads.steps.lock().unwrap().is_empty(),
            "offline {offline}: {refused:?}"
        );
        assert_eq!(
            w.clock.now_ms(),
            near,
            "offline {offline}: the Paying commit ran"
        );
        // Online, the attempt was recorded and is written `failed`; offline, the payment is
        // refused before the method's call (Paykit spec 8.4, Without the dispatch).
        if offline {
            assert!(
                matches!(refused.refusal(), Some(paykit_sdk::Refusal::Destination(_))),
                "offline: {refused:?}"
            );
        } else {
            assert!(failed_for_destination(refused.refusal()), "{refused:?}");
        }
        assert!(w.rail.all_executions().is_empty(), "offline {offline}");
    }
}

// ---------------------------------------------------------------------------------------
// A record read again for a public payment: a sooner deadline it signs stays with that
// payment, beside the limits of the record the payment was planned on

const DAY_MS: u64 = 86_400_000;

/// Reads of the world's Homeserver that count the reads of bob's shop record and, once
/// armed, upset the first read of alice's own identity.json after the next of them: the pay
/// gate's own identity read, which follows its destination check. Armed to stall, that read
/// never answers, for the host to cancel the call there; else it takes 61 s on the clock and
/// fails, so the own identity.json isn't confirmed in the last 60 s.
struct GatedOwnRead {
    inner: Arc<pubky_dispatch_client::testing::TestHomeserver>,
    clock: Arc<pubky_dispatch_client::clock::TestClock>,
    alice: [u8; 32],
    bob: [u8; 32],
    record: String,
    armed: std::sync::atomic::AtomicBool,
    stall: std::sync::atomic::AtomicBool,
    due: std::sync::atomic::AtomicBool,
    upset: std::sync::atomic::AtomicBool,
    record_reads: std::sync::atomic::AtomicUsize,
    on_record: Mutex<Option<Hook>>,
}

impl GatedOwnRead {
    fn new(w: &World) -> Arc<Self> {
        let app_id = w.bob.identity().app_keys("shop").app_id_bytes();
        Arc::new(Self {
            inner: Arc::clone(&w.homeserver),
            clock: Arc::clone(&w.clock),
            alice: w.alice_id(),
            bob: w.bob_id(),
            record: pubky_dispatch_core::records::app_record_path(&app_id),
            armed: false.into(),
            stall: false.into(),
            due: false.into(),
            upset: false.into(),
            record_reads: 0.into(),
            on_record: Mutex::new(None),
        })
    }

    fn arm(&self, stall: bool) {
        use std::sync::atomic::Ordering::SeqCst;
        self.stall.store(stall, SeqCst);
        self.armed.store(true, SeqCst);
    }

    /// Whether an armed read was upset.
    fn upset(&self) -> bool {
        self.upset.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn record_reads(&self) -> usize {
        self.record_reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Run `hook` when bob's shop record is next read.
    fn on_record(&self, hook: Hook) {
        *self.on_record.lock().unwrap() = Some(hook);
    }
}

impl HomeserverReader for GatedOwnRead {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        use std::sync::atomic::Ordering::SeqCst;
        if identity == self.bob && path == self.record {
            self.record_reads.fetch_add(1, SeqCst);
            if let Some(hook) = self.on_record.lock().unwrap().take() {
                hook();
            }
            if self.armed.swap(false, SeqCst) {
                self.due.store(true, SeqCst);
            }
        }
        if identity == self.alice && path == IDENTITY_PATH && self.due.swap(false, SeqCst) {
            self.upset.store(true, SeqCst);
            if self.stall.load(SeqCst) {
                return Box::pin(std::future::pending());
            }
            self.clock.advance_ms(61_000);
            return Box::pin(async { Err(TransportError::Connect("unreachable".into())) });
        }
        self.inner.get(identity, path, limit_ms)
    }
}

/// Alice's wallet `app_id` on `store`, reading the Homeservers through `reads`.
async fn on_reads(
    w: &World,
    store: &Arc<HookedStore>,
    app_id: [u8; 16],
    reads: &Arc<GatedOwnRead>,
) -> Paykit {
    let mut env = w.env(&w.alice, Arc::clone(store) as Arc<dyn StateStore>);
    env.homeserver = Arc::clone(reads) as Arc<dyn HomeserverReader>;
    Paykit::load(
        env,
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

/// Alice's wallet `app_id` on `store`, its attempts orphaned 20 minutes later than its
/// rail needs: a waiting attempt may then be funded once her copies have aged.
async fn with_a_longer_window(w: &World, store: &Arc<HookedStore>, app_id: [u8; 16]) -> Paykit {
    let mut config = PaykitConfig::default();
    let floor = paykit_sdk::orphan_floor_s(&paykit_sdk::Rail::declaration(&*w.rail));
    config.orphan_after_s = Some(floor + 20 * 60);
    Paykit::load(
        w.env(&w.alice, Arc::clone(store) as Arc<dyn StateStore>),
        config,
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

/// A payment from alice to bob's public endpoint, its host's commit stage leaving the
/// attempt waiting before its handoff.
async fn stage_to_bob(payer: &mut Paykit, w: &World) -> paykit_lib::AttemptId {
    let outcome = payer
        .pay_without_request_staged(crate::public::public_to_bob(w), |_staged| async {
            paykit_sdk::CommitOutcome::Pending
        })
        .await
        .outcome;
    let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
        panic!("{outcome:?}");
    };
    attempt_id
}

/// Whether `refusal` writes a first handoff `failed` for its destination.
fn failed_for_destination(refusal: Option<&paykit_sdk::Refusal>) -> bool {
    matches!(refusal, Some(paykit_sdk::Refusal::AttemptFailed(reason))
        if matches!(reason.as_ref(), paykit_sdk::Refusal::Destination(_)))
}

fn shop_endpoint() -> serde_json::Value {
    crate::public::one_endpoint("btc-lightning-bolt12", "lno1shop")
}

#[tokio::test]
async fn test_final_check_conflict_fallback_keeps_the_planned_expiry_when_the_age_limit_rises() {
    // Bob's identity.json sets a record age limit of 22 minutes. Alice reads his shop's
    // record A, signed with a 2 hour deadline, then his record B, made 11 minutes later and
    // signed with a deadline at 23 minutes, and her staged payment is planned on B. Once the
    // attempt is recorded, the shop publishes a second body at B's time: the records
    // conflict, and her pay gate keeps using the earlier record A she holds (Dispatch spec
    // 4.2), whose age limit ends before B's deadline. Bob then raises the age limit to 2
    // hours, and the host funds the attempt after B's deadline, once her copies have aged,
    // within a handoff window her wallet sets longer: B's signed deadline still binds the
    // payment, so nothing is paid (Paykit spec 4, 7.2).
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let mut payer = with_a_longer_window(&w, &store, app_id).await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish_newer(&w, |body| body.record_max_age = Some(22 * 60));
    let t0 = w.clock.now_ms();
    crate::public::publish_app_at(&w, "shop", shop_endpoint(), t0, Some(t0 + 2 * 3_600_000));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    let planned = t0 + 11 * 60_000;
    let signed_until = t0 + 23 * 60_000;
    w.clock.set_ms(planned);
    crate::public::publish_app_at(&w, "shop", shop_endpoint(), planned, Some(signed_until));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(planned + 9 * 60_000 + 30_000);
    let changed = Arc::clone(&w);
    store.on_attempted(Box::new(move || {
        let other = Some(signed_until + 60_000);
        crate::public::publish_app_at(&changed, "shop", shop_endpoint(), planned, other);
        changed.clock.set_ms(planned + 10 * 60_000 + 10_000);
    }));
    let attempt_id = stage_to_bob(&mut payer, &w).await;
    publish_newer(&w, |body| body.record_max_age = Some(2 * 3_600));
    w.clock.set_ms(planned + 20 * 60_000 + 30_000);
    let funded = payer.fund_staged_attempt(attempt_id).await;
    let refused = funded.unwrap_err();
    assert!(failed_for_destination(refused.refusal()), "{refused:?}");
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_final_check_planned_record_age_limit_kept_when_the_age_limit_falls() {
    // Alice's staged payment is planned on bob's record P, signed with a day's deadline,
    // under his default record age limit. Once the attempt is recorded, bob republishes
    // the same payload with a deadline an hour sooner than P's, and her pay gate reads it
    // again. Bob then lowers the age limit to 15 minutes, and the host funds the attempt 21
    // minutes after P was made, once her copies have aged, within a handoff window her
    // wallet sets longer: P is past the age limit now verified, though the newer record
    // isn't, and nothing is paid (Paykit spec 4, 7.2).
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let mut payer = with_a_longer_window(&w, &store, app_id).await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let t0 = w.clock.now_ms();
    crate::public::publish_app_at(&w, "shop", shop_endpoint(), t0, Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    let changed = Arc::clone(&w);
    store.on_attempted(Box::new(move || {
        let now = t0 + 10 * 60_000 + 20_000;
        changed.clock.set_ms(now);
        let sooner = Some(t0 + DAY_MS - 3_600_000);
        crate::public::publish_app_at(&changed, "shop", shop_endpoint(), now, sooner);
    }));
    let attempt_id = stage_to_bob(&mut payer, &w).await;
    publish_newer(&w, |body| body.record_max_age = Some(15 * 60));
    w.clock.set_ms(t0 + 21 * 60_000);
    let funded = payer.fund_staged_attempt(attempt_id).await;
    let refused = funded.unwrap_err();
    assert!(failed_for_destination(refused.refusal()), "{refused:?}");
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_final_check_cancelled_gate_keeps_a_shorter_deadline_across_a_reopen() {
    // Alice's staged payment is planned on bob's record, which runs for a day. Once her
    // copy has aged, bob republishes the same payload with a deadline 60 s away, and the
    // host funds the attempt: the pay gate reads that record, and the host cancels the call
    // while her own identity.json is read. Her wallet is opened again, bob republishes once
    // more with a deadline two days away, and the host funds the attempt after the sooner
    // deadline: it was kept with the attempt before the cancelled read, so nothing is paid
    // (Paykit spec 4, 7.2).
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let reads = GatedOwnRead::new(&w);
    let mut payer = on_reads(&w, &store, app_id, &reads).await;
    let t0 = w.clock.now_ms();
    crate::public::publish(&w, shop_endpoint(), Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    let attempt_id = stage_to_bob(&mut payer, &w).await;
    w.clock.set_ms(t0 + 10 * 60_000 + 20_000);
    let sooner = w.clock.now_ms() + 60_000;
    crate::public::publish(&w, shop_endpoint(), Some(sooner));
    reads.arm(true);
    let cancelled = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        payer.fund_staged_attempt(attempt_id),
    )
    .await;
    assert!(cancelled.is_err(), "{cancelled:?}");
    assert!(reads.upset());
    drop(payer);
    let mut payer = on_reads(&w, &store, app_id, &reads).await;
    w.clock.advance_ms(1_000);
    crate::public::publish(&w, shop_endpoint(), Some(t0 + 2 * DAY_MS));
    w.clock.set_ms(sooner + 1_000);
    let funded = payer.fund_staged_attempt(attempt_id).await;
    let refused = funded.unwrap_err();
    assert!(failed_for_destination(refused.refusal()), "{refused:?}");
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_final_check_repeat_held_on_own_identity_keeps_a_shorter_deadline() {
    // Alice's payment to bob's public endpoint, on a record that runs for a day, was handed
    // off once and its outcome isn't known. Once her copy has aged, bob republishes the
    // same payload with a deadline 2 minutes away, and her resume's repeat reads it again
    // at the pay gate; her own identity.json then can't be read, and the repeat is held.
    // Her wallet is opened again, bob republishes once more with a deadline two days away,
    // and the next resume comes after the sooner deadline: that deadline was kept before
    // the hold, so the repeat isn't made (Paykit spec 4, 7.2).
    let w = Arc::new(World::new());
    repeatable(&w);
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let reads = GatedOwnRead::new(&w);
    let mut payer = on_reads(&w, &store, app_id, &reads).await;
    let t0 = w.clock.now_ms();
    crate::public::publish(&w, shop_endpoint(), Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    w.rail.next(Behaviour::Hang);
    let outcome = payer
        .pay_without_request(crate::public::public_to_bob(&w))
        .await
        .outcome;
    let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    w.clock.set_ms(t0 + 10 * 60_000 + 20_000);
    let sooner = w.clock.now_ms() + 2 * 60_000;
    crate::public::publish(&w, shop_endpoint(), Some(sooner));
    reads.arm(false);
    payer.take_feed_as_read();
    let resumed = payer.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Pending { attempt_id: left, .. }] if *left == attempt_id),
        "{resumed:?}"
    );
    assert!(reads.upset());
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    drop(payer);
    let mut payer = on_reads(&w, &store, app_id, &reads).await;
    w.clock.advance_ms(1_000);
    crate::public::publish(&w, shop_endpoint(), Some(t0 + 2 * DAY_MS));
    w.clock.set_ms(sooner + 1_000);
    payer.take_feed_as_read();
    let resumed = payer.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{resumed:?}");
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id: left, .. }] if *left == attempt_id),
        "{resumed:?}"
    );
}

#[tokio::test]
async fn test_final_check_staged_attempts_sharing_a_record_keep_their_own_deadlines() {
    // Two staged payments of alice's are planned on bob's one record, which runs for a day.
    // Once her copy has aged, bob republishes the same payload with a deadline 60 s away.
    // The host funds the first, and cancels the call while her own identity.json is read,
    // after its pay gate read that record. Bob republishes once more with a deadline two
    // days away, and the host funds both after the sooner deadline: the second, whose gate
    // reads only the record running for two days, is paid; the first, whose own gate read
    // the sooner deadline, kept it and isn't paid (Paykit spec 4, 7.2).
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let reads = GatedOwnRead::new(&w);
    let mut payer = on_reads(&w, &store, app_id, &reads).await;
    let t0 = w.clock.now_ms();
    crate::public::publish(&w, shop_endpoint(), Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    let first = stage_to_bob(&mut payer, &w).await;
    let second = stage_to_bob(&mut payer, &w).await;
    w.clock.set_ms(t0 + 10 * 60_000 + 20_000);
    let sooner = w.clock.now_ms() + 60_000;
    crate::public::publish(&w, shop_endpoint(), Some(sooner));
    reads.arm(true);
    let cancelled = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        payer.fund_staged_attempt(first),
    )
    .await;
    assert!(cancelled.is_err(), "{cancelled:?}");
    assert!(reads.upset());
    w.clock.advance_ms(1_000);
    crate::public::publish(&w, shop_endpoint(), Some(t0 + 2 * DAY_MS));
    w.clock.set_ms(sooner + 1_000);
    let paid = payer.fund_staged_attempt(second).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let funded = payer.fund_staged_attempt(first).await;
    let refused = funded.unwrap_err();
    assert!(failed_for_destination(refused.refusal()), "{refused:?}");
    assert_eq!(w.rail.pay_calls(&first), 0);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_final_check_repeat_keeps_a_deadline_passed_during_the_record_write() {
    repeat_after_a_passed_deadline(true).await;
}

#[tokio::test]
async fn test_final_check_repeat_keeps_a_deadline_passed_before_the_read() {
    repeat_after_a_passed_deadline(false).await;
}

/// Alice's payment to bob's public endpoint, on a record that runs for a day, was handed
/// off once and its outcome isn't known. Once her copy has aged, bob republishes the same
/// payload with a sooner deadline, and her resume's repeat reads it again: that deadline
/// passes `during_the_write` that keeps the record among those seen, or else had passed
/// already, the record signed late. The repeat isn't made. Her wallet is opened again and
/// bob republishes with a deadline two days away: the sooner deadline was verified and kept
/// with the attempt, so the repeat still isn't made (Paykit spec 4, 7.2).
async fn repeat_after_a_passed_deadline(during_the_write: bool) {
    {
        let w = Arc::new(World::new());
        repeatable(&w);
        let store = Arc::new(HookedStore::default());
        let app_id = w
            .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
            .await
            .app_id();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let reads = GatedOwnRead::new(&w);
        let mut payer = on_reads(&w, &store, app_id, &reads).await;
        let t0 = w.clock.now_ms();
        crate::public::publish(&w, shop_endpoint(), Some(t0 + DAY_MS));
        assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
        w.clock.set_ms(t0 + 9 * 60_000);
        w.rail.next(Behaviour::Hang);
        let outcome = payer
            .pay_without_request(crate::public::public_to_bob(&w))
            .await
            .outcome;
        let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
            panic!("{outcome:?}");
        };
        let now = t0 + 10 * 60_000 + 20_000;
        w.clock.set_ms(now);
        let sooner = if during_the_write {
            let sooner = now + 30_000;
            crate::public::publish_app_at(&w, "shop", shop_endpoint(), now, Some(sooner));
            let clock = Arc::clone(&w.clock);
            store.on_history(Box::new(move || clock.set_ms(sooner)));
            sooner
        } else {
            let sooner = now - 1_000;
            crate::public::publish_app_at(&w, "shop", shop_endpoint(), now - 2_000, Some(sooner));
            sooner
        };
        payer.take_feed_as_read();
        let resumed = payer.resume_payments().await.unwrap();
        assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{resumed:?}");
        drop(payer);
        let mut payer = on_reads(&w, &store, app_id, &reads).await;
        w.clock.set_ms(sooner.max(now) + 1_000);
        crate::public::publish(&w, shop_endpoint(), Some(t0 + 2 * DAY_MS));
        payer.take_feed_as_read();
        let resumed = payer.resume_payments().await.unwrap();
        assert_eq!(
            w.rail.pay_calls(&attempt_id),
            1,
            "{during_the_write}: {resumed:?}"
        );
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id: left, .. }] if *left == attempt_id),
            "{resumed:?}"
        );
    }
}

#[tokio::test]
async fn test_final_check_read_limits_kept_no_later_than_the_records_seen() {
    // Alice's staged payment is planned on bob's record, which runs for a day. Once her copy
    // has aged, bob republishes the same payload with a deadline 60 s away, and the host
    // funds the attempt: its pay gate reads that record, and the commit that would keep the
    // deadline with the attempt fails. Nothing of the read is kept. The host funds it again
    // and cancels the call while her own identity.json is read: that gate's read keeps the
    // record among those seen in the same commit as the deadline, never one without the
    // other, and a later funding after the deadline isn't paid (Paykit spec 4, 7.2;
    // Dispatch spec 4.2).
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let reads = GatedOwnRead::new(&w);
    let mut payer = on_reads(&w, &store, app_id, &reads).await;
    let t0 = w.clock.now_ms();
    crate::public::publish(&w, shop_endpoint(), Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    let attempt_id = stage_to_bob(&mut payer, &w).await;
    w.clock.set_ms(t0 + 10 * 60_000 + 20_000);
    let sooner = w.clock.now_ms() + 60_000;
    crate::public::publish(&w, shop_endpoint(), Some(sooner));
    store.watch_history();
    store.fail_read_limits_once();
    let failed = payer.fund_staged_attempt(attempt_id).await;
    assert!(failed.is_err(), "{failed:?}");
    reads.arm(true);
    let cancelled = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        payer.fund_staged_attempt(attempt_id),
    )
    .await;
    assert!(cancelled.is_err(), "{cancelled:?}");
    assert!(reads.upset());
    assert!(store.kept_together());
    w.clock.set_ms(sooner + 1_000);
    let funded = payer.fund_staged_attempt(attempt_id).await;
    let refused = funded.unwrap_err();
    assert!(failed_for_destination(refused.refusal()), "{refused:?}");
    assert!(w.rail.all_executions().is_empty());
}

/// What bob's Homeserver answers a repeat's read with, which leaves the read no record of
/// the shop to use.
#[derive(Clone, Copy, Debug)]
enum UnusableAnswer {
    /// Bytes that don't verify as the shop's record.
    Unreadable,
    /// A record made ahead of the payer's clock.
    Ahead,
    /// A record too large for the history a reader keeps.
    OverBound,
    /// A record that offers the endpoint with the same payload, and the deadline 60 s away,
    /// among more endpoints than one read takes.
    TooManyEndpoints,
}

#[tokio::test]
async fn test_final_check_repeat_not_bound_by_a_held_record_when_the_answer_is_unreadable() {
    repeat_after_an_unusable_answer(UnusableAnswer::Unreadable).await;
}

#[tokio::test]
async fn test_final_check_repeat_not_bound_by_a_held_record_when_the_answer_is_ahead() {
    repeat_after_an_unusable_answer(UnusableAnswer::Ahead).await;
}

#[tokio::test]
async fn test_final_check_repeat_not_bound_by_a_held_record_when_the_answer_is_over_bound() {
    repeat_after_an_unusable_answer(UnusableAnswer::OverBound).await;
}

#[tokio::test]
async fn test_final_check_repeat_not_bound_by_a_record_over_the_endpoint_bound() {
    repeat_after_an_unusable_answer(UnusableAnswer::TooManyEndpoints).await;
}

/// Alice's payment to bob's public endpoint, on a record that runs for a day, was handed
/// off once and its outcome isn't known. Bob then republishes the same payload with a
/// deadline 60 s away, and her wallet's discovery reads it and keeps it among the records
/// seen. Her resume's repeat finds his Homeserver serving `answer`: the app fails that read,
/// which uses no record of it, so neither the record discovery kept nor the one served binds,
/// and the repeat isn't made. After that deadline bob publishes a record running for two days, and her
/// next resume reads it and makes the repeat (Paykit spec 4, 7.2; Dispatch spec 4.2).
async fn repeat_after_an_unusable_answer(answer: UnusableAnswer) {
    let w = Arc::new(World::new());
    repeatable(&w);
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let reads = GatedOwnRead::new(&w);
    let mut payer = on_reads(&w, &store, app_id, &reads).await;
    let t0 = w.clock.now_ms();
    crate::public::publish(&w, shop_endpoint(), Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    w.rail.next(Behaviour::Hang);
    let outcome = payer
        .pay_without_request(crate::public::public_to_bob(&w))
        .await
        .outcome;
    let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
        panic!("{outcome:?}");
    };
    w.clock.advance_ms(10_000);
    let sooner = w.clock.now_ms() + 60_000;
    crate::public::publish(&w, shop_endpoint(), Some(sooner));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.advance_ms(10_000);
    let now = w.clock.now_ms();
    match answer {
        UnusableAnswer::Unreadable => {
            let path = pubky_dispatch_core::records::app_record_path(
                &w.bob.identity().app_keys("shop").app_id_bytes(),
            );
            w.homeserver
                .put(w.bob_id(), &path, b"not a record".to_vec());
        }
        UnusableAnswer::Ahead => {
            let ahead = now + 10 * 60_000;
            let until = Some(t0 + 2 * DAY_MS);
            crate::public::publish_app_at(&w, "shop", shop_endpoint(), ahead, until);
        }
        UnusableAnswer::OverBound => {
            let mut member = shop_endpoint();
            member["description"] = serde_json::Value::String("a".repeat(9 * 1024 * 1024));
            crate::public::publish_app_at(&w, "shop", member, now, Some(t0 + 2 * DAY_MS));
        }
        UnusableAnswer::TooManyEndpoints => {
            let mut member = shop_endpoint();
            for i in 0..paykit_sdk::app_records::MAX_PUBLIC_ENDPOINTS {
                member["public_endpoints"][format!("btc-e{i}")] = "x".into();
            }
            crate::public::publish_app_at(&w, "shop", member, now, Some(sooner));
        }
    }
    payer.take_feed_as_read();
    let resumed = payer.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{answer:?}: {resumed:?}");
    // The read's own failure, not the deadline of the record held.
    let read = payer.public_endpoints(&w.bob_id(), None).await.unwrap();
    let [failure] = &read.failures[..] else {
        panic!("{answer:?}: {read:?}");
    };
    let reason = failure.reason.to_string();
    let own = match answer {
        UnusableAnswer::Unreadable => reason.starts_with("refused:"),
        UnusableAnswer::Ahead => reason.starts_with("expired:") && reason.contains("ahead"),
        UnusableAnswer::OverBound => {
            reason.starts_with("refused:") && reason.contains("a reader keeps")
                || reason.starts_with("over the bound")
        }
        UnusableAnswer::TooManyEndpoints => reason.starts_with("over the bound"),
    };
    assert!(own, "{answer:?}: {reason}");
    w.clock.set_ms(sooner + 1_000);
    crate::public::publish(&w, shop_endpoint(), Some(t0 + 2 * DAY_MS));
    let resumed = payer.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 2, "{answer:?}: {resumed:?}");
}

/// A certificate for bob's shop that can't speak for him in a public record.
#[derive(Clone, Copy, Debug)]
enum Unauthorized {
    /// Issued for the shop's keys and never listed: rotated out.
    Unlisted,
    /// The shop's first certificate, after a renewal that has closed.
    RenewalClosed,
    /// Listed for a minute and then expired, while the shop's earlier certificate is renewed
    /// and open.
    Expired,
    /// Listed without `paykit_request`, with every Dispatch permission, while the shop's
    /// earlier certificate is renewed and open.
    NoRequestScope,
}

/// Bob's shop record under `cert`, offering the shop's endpoint, made at `updated_at` and
/// signed with `expires_at`, as his Homeserver serves it.
fn shop_record_under(
    w: &World,
    cert: &pubky_dispatch_core::records::AppCert,
    updated_at: u64,
    expires_at: Option<u64>,
) -> Vec<u8> {
    use pubky_dispatch_core::records::AppRecord;
    let keys = w.bob.identity().app_keys("shop");
    let held = w.bob.dispatch().app(&keys.app_id_bytes()).record.unwrap();
    let mut body = AppRecord::verify(&held, &w.bob_id())
        .unwrap()
        .body()
        .clone();
    body.cert = cert.signed().clone();
    body.updated_at = updated_at;
    body.expires_at = expires_at;
    let endpoint = shop_endpoint();
    body.protocols
        .insert("paykit".into(), endpoint.as_object().unwrap().clone());
    serde_json::to_vec(AppRecord::sign(&keys, body).unwrap().signed()).unwrap()
}

/// Serve bob's shop record under `cert` on his Homeserver.
pub(crate) fn serve_shop_under(
    w: &World,
    cert: &pubky_dispatch_core::records::AppCert,
    updated_at: u64,
    expires_at: Option<u64>,
) {
    let path = pubky_dispatch_core::records::app_record_path(
        &w.bob.identity().app_keys("shop").app_id_bytes(),
    );
    let bytes = shop_record_under(w, cert, updated_at, expires_at);
    w.homeserver.put(w.bob_id(), &path, bytes);
}

/// The shop's certificate that speaks for bob, and the `case` one. For a closed renewal the
/// shop's certificate is renewed first, and the first one is the unauthorized one; for the
/// expired, missing-permission and request-less ones, that one is listed and the first one
/// is renewed and open (Dispatch spec 3.6).
fn shop_certificates(
    w: &World,
    case: Unauthorized,
) -> (
    pubky_dispatch_core::records::AppCert,
    pubky_dispatch_core::records::AppCert,
) {
    use pubky_dispatch_client::testing::{issue_cert, AppSpec};
    use pubky_dispatch_core::records::{AppCert, AppCertBody, AppRecord};
    let keys = w.bob.identity().app_keys("shop");
    let id = keys.app_id_bytes();
    let held = w.bob.dispatch().app(&id).record.unwrap();
    let listed = AppRecord::verify(&held, &w.bob_id())
        .unwrap()
        .cert()
        .clone();
    let scopes: Vec<_> = listed.scopes().iter().map(String::as_str).collect();
    let spec = AppSpec::new(&scopes).with_permissions(listed.permissions());
    let key = w.bob.identity().key();
    let now = w.clock.now_ms();
    match case {
        Unauthorized::Unlisted => (listed, issue_cert(key, &keys, &spec, now - 1).unwrap()),
        Unauthorized::Expired => {
            // Issued after the listed one, and expired a minute later.
            let body = AppCertBody::new(
                key.public(),
                keys.signing_public(),
                keys.bundle_public(),
                spec.scopes.clone(),
                &spec.permissions,
                now + 1,
                now + 60_000,
            );
            let expiring = AppCert::issue(key, body).unwrap();
            list_instead(w, id, &expiring, &listed, None);
            (listed, expiring)
        }
        Unauthorized::NoRequestScope => {
            let spec = AppSpec::new(&["paykit_contacts"])
                .with_permissions(&pubky_dispatch_core::scopes::Permission::ALL);
            let contacts = issue_cert(key, &keys, &spec, now + 1).unwrap();
            list_instead(w, id, &contacts, &listed, None);
            (listed, contacts)
        }
        Unauthorized::RenewalClosed => {
            // Issued later than the listed one, so it differs from it.
            let renewed = issue_cert(key, &keys, &spec, now + 1).unwrap();
            let closed = Some(now - crate::common::HOUR_MS);
            list_instead(w, id, &renewed, &listed, closed);
            (renewed, listed)
        }
    }
}

/// Bob's identity.json lists the shop with `cert`, and `earlier` as renewed until `until`
/// (Dispatch spec 3.6).
fn list_instead(
    w: &World,
    id: [u8; 16],
    cert: &pubky_dispatch_core::records::AppCert,
    earlier: &pubky_dispatch_core::records::AppCert,
    until: Option<u64>,
) {
    use pubky_dispatch_core::ops::OpKind;
    use pubky_dispatch_core::records::RenewedCert;
    w.bob
        .dispatch()
        .signer_op(OpKind::CertPut {
            target_app_id: id,
            cert: cert.signed().clone(),
        })
        .unwrap();
    w.bob
        .next_doc(|body| {
            body.apps.iter_mut().find(|a| a.app_id == id).unwrap().cert = cert.hash();
            body.renewed.push(RenewedCert {
                app_id: id,
                cert: earlier.hash(),
                until,
            });
        })
        .unwrap();
}

#[tokio::test]
async fn test_final_check_repeat_not_bound_by_a_record_under_an_unlisted_certificate() {
    repeat_after_an_unauthorized_record(Unauthorized::Unlisted).await;
}

#[tokio::test]
async fn test_final_check_repeat_not_bound_by_a_record_under_a_closed_renewal() {
    repeat_after_an_unauthorized_record(Unauthorized::RenewalClosed).await;
}

#[tokio::test]
async fn test_final_check_repeat_not_bound_by_a_record_under_an_expired_certificate() {
    repeat_after_an_unauthorized_record(Unauthorized::Expired).await;
}

#[tokio::test]
async fn test_final_check_repeat_not_bound_by_a_record_without_the_request_scope() {
    repeat_after_an_unauthorized_record(Unauthorized::NoRequestScope).await;
}

/// Alice's payment to bob's public endpoint, on a record of his shop's current certificate
/// that runs for a day, was handed off once and its outcome isn't known. His Homeserver then
/// serves a newer record of the shop with the same payload and a deadline 60 s away, under a
/// certificate that can't speak for him (`case`), and her wallet's discovery reads it. Her
/// resume's repeat reads it too: it is refused for its certificate, binds no deadline, and
/// the repeat isn't made. After that deadline the shop's current certificate publishes a
/// record running for two days, and her next resume makes the repeat (Paykit spec 4, 7.2;
/// Paykit wire 3.1).
async fn repeat_after_an_unauthorized_record(case: Unauthorized) {
    {
        let w = Arc::new(World::new());
        repeatable(&w);
        let store = Arc::new(HookedStore::default());
        let app_id = w
            .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
            .await
            .app_id();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let (current, unauthorized) = shop_certificates(&w, case);
        w.clock.advance_ms(1_000);
        let reads = GatedOwnRead::new(&w);
        let mut payer = on_reads(&w, &store, app_id, &reads).await;
        let t0 = w.clock.now_ms();
        serve_shop_under(&w, &current, t0, Some(t0 + DAY_MS));
        assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
        w.clock.set_ms(t0 + 9 * 60_000);
        w.rail.next(Behaviour::Hang);
        let outcome = payer
            .pay_without_request(crate::public::public_to_bob(&w))
            .await
            .outcome;
        let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
            panic!("{case:?}: {outcome:?}");
        };
        w.clock.advance_ms(10_000);
        let sooner = w.clock.now_ms() + 60_000;
        serve_shop_under(&w, &unauthorized, w.clock.now_ms(), Some(sooner));
        let read = payer.public_endpoints(&w.bob_id(), None).await.unwrap();
        assert!(read.endpoints.is_empty(), "{case:?}: {read:?}");
        let [failure] = &read.failures[..] else {
            panic!("{case:?}: {read:?}");
        };
        let reason = failure.reason.to_string();
        let rule = match case {
            Unauthorized::Unlisted | Unauthorized::RenewalClosed => {
                "the sending app isn't current in the payee's identity.json"
            }
            Unauthorized::Expired => "the certificate the record carries has expired",
            Unauthorized::NoRequestScope => "the certificate doesn't allow this destination",
        };
        assert!(
            reason.starts_with("refused:") && reason.contains(rule),
            "{case:?}: {reason}"
        );
        w.clock.advance_ms(10_000);
        payer.take_feed_as_read();
        let resumed = payer.resume_payments().await.unwrap();
        assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{case:?}: {resumed:?}");
        w.clock.set_ms(sooner + 1_000);
        serve_shop_under(&w, &current, w.clock.now_ms(), Some(t0 + 2 * DAY_MS));
        let resumed = payer.resume_payments().await.unwrap();
        assert_eq!(w.rail.pay_calls(&attempt_id), 2, "{case:?}: {resumed:?}");
    }
}

/// When a change comes in a pass of a payment's read.
#[derive(Clone, Copy, Debug)]
enum During {
    /// While the pass's records are judged, before its last check.
    Judging,
    /// While the pass's records seen or the limits it binds are written, after its last
    /// check before the write.
    Write,
}

/// Run `change` in the next pass, `during` it.
fn arm(store: &HookedStore, during: During, change: Hook) {
    match during {
        During::Judging => store.on_seen_read(change),
        During::Write => store.on_pass_write(change),
    }
}

#[tokio::test]
async fn test_final_check_funding_not_bound_by_a_pass_discarded_after_its_records() {
    funding_after_a_pass_discarded(During::Judging).await;
}

#[tokio::test]
async fn test_final_check_funding_not_bound_by_a_pass_whose_copy_lapses_in_its_write() {
    funding_after_a_pass_discarded(During::Write).await;
}

/// Alice's staged payment is funded after a pass of the check's read is discarded when
/// her copy of bob's identity.json ages past its use, `during` that pass.
async fn funding_after_a_pass_discarded(during: During) {
    // Alice's staged payment is planned on bob's record, which runs for a day, and her
    // wallet waits for the host to fund it, just under 10 minutes after her copy of bob's
    // identity.json was read. Bob republishes the same payload with a deadline 60 s away,
    // her wallet's discovery reads it, and the host funds the attempt: the check reads that record, and while its records are
    // judged a minute passes, her copy ages past its use, and bob publishes a record running
    // for two days. The pass is discarded,
    // and the next pass reads the new record. The discarded pass binds nothing, so the
    // attempt is funded (Paykit spec 4, 7.2; Dispatch spec 4.3).
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let reads = GatedOwnRead::new(&w);
    let mut payer = longer_window_on_reads(&w, &store, app_id, &reads, None).await;
    let t0 = w.clock.now_ms();
    crate::public::publish(&w, shop_endpoint(), Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    let attempt_id = stage_to_bob(&mut payer, &w).await;
    w.clock.advance_ms(10_000);
    let sooner = w.clock.now_ms() + 60_000;
    crate::public::publish(&w, shop_endpoint(), Some(sooner));
    // Her wallet's discovery reads it on the same copy, so the funding check reads again.
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.advance_ms(10_000);
    // The check's read of the shop's record arms the change, which comes `during` the pass.
    let world = Arc::clone(&w);
    let judged = Arc::clone(&store);
    reads.on_record(Box::new(move || {
        arm(
            &judged,
            during,
            Box::new(move || {
                world.clock.advance_ms(60_000);
                let until = Some(world.clock.now_ms() + 2 * DAY_MS);
                crate::public::publish(&world, shop_endpoint(), until);
            }),
        );
    }));
    let funded = payer.fund_staged_attempt(attempt_id).await;
    assert!(w.clock.now_ms() > sooner, "{during:?}: {funded:?}");
    assert!(funded.is_ok(), "{funded:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{funded:?}");
}

/// Alice's wallet `app_id` on `store`, reading the Homeservers through `reads`, with bob's
/// Dispatch reached through `slow` when given, and its attempts orphaned 20 minutes later
/// than its rail needs.
async fn longer_window_on_reads(
    w: &World,
    store: &Arc<HookedStore>,
    app_id: [u8; 16],
    reads: &Arc<GatedOwnRead>,
    slow: Option<&Arc<SlowDispatch>>,
) -> Paykit {
    let mut config = PaykitConfig::default();
    let floor = paykit_sdk::orphan_floor_s(&paykit_sdk::Rail::declaration(&*w.rail));
    config.orphan_after_s = Some(floor + 20 * 60);
    let mut env = w.env(&w.alice, Arc::clone(store) as Arc<dyn StateStore>);
    env.homeserver = Arc::clone(reads) as Arc<dyn HomeserverReader>;
    if let Some(slow) = slow {
        env.transport = Arc::clone(slow) as Arc<dyn Transport>;
    }
    Paykit::load(
        env,
        config,
        app_id,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn test_final_check_funding_not_bound_by_a_pass_the_late_dispatch_answer_discards() {
    funding_after_a_late_dispatch_answer(During::Judging, false).await;
}

#[tokio::test]
async fn test_final_check_funding_not_bound_by_a_pass_the_dispatch_answers_in_its_write() {
    funding_after_a_late_dispatch_answer(During::Write, false).await;
}

#[tokio::test]
async fn test_final_check_pass_ended_by_an_error_after_its_write_gives_back_its_limits() {
    funding_after_a_late_dispatch_answer(During::Write, true).await;
}

/// Whether `result` is the wallet's store failing, as the tests' store fails a commit.
fn store_unavailable<T>(result: &Result<T, paykit_sdk::PaykitError>) -> bool {
    matches!(result, Err(paykit_sdk::PaykitError::Client(e))
        if matches!(e.unkept(), pubky_dispatch_client::app::AppError::Store(StoreError::Unavailable)))
}

/// A harmless change to bob's identity.json, so a document his Dispatch serves is newer than
/// the one the payer holds.
fn unrelated_app_removed(now: u64) -> impl FnOnce(&mut IdentityBody) {
    move |body| {
        body.removed.push(RemovedApp {
            app_id: [7; 16],
            distrust_from: now,
        })
    }
}

#[tokio::test]
async fn test_final_check_pass_ended_by_an_error_after_its_write_restores_earlier_limits() {
    // Alice's staged payment, which she confirmed, is planned on bob's record, which runs for
    // a day. Bob republishes the same payload with a deadline 5 minutes away, her discovery
    // reads it, and the host funds the attempt: the check binds that deadline, and the
    // journal write of `Paying` then fails, so the attempt stays waiting with those limits.
    // Bob republishes the payload with a deadline a minute sooner, and only his Dispatch has
    // a newer identity.json. Her copy has aged when the host funds the attempt again, and his
    // Dispatch is slow. The check binds the sooner deadline, the Dispatch answers during
    // that write, and the store fails the answer's write: the funding ends with that error,
    // and the journal holds the limits it held before the pass (Paykit spec 4, 7.2).
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let reads = GatedOwnRead::new(&w);
    let mut payer = longer_window_on_reads(&w, &store, app_id, &reads, None).await;
    let t0 = w.clock.now_ms();
    crate::public::publish(&w, shop_endpoint(), Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    let mut payment = crate::public::public_to_bob(&w);
    payment.options.unconfirmed_identity_confirmed =
        Some(pubky_dispatch_client::app::UserConfirmed::new());
    let outcome = payer
        .pay_without_request_staged(payment, |_staged| async {
            paykit_sdk::CommitOutcome::Pending
        })
        .await
        .outcome;
    let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
        panic!("{outcome:?}");
    };
    w.clock.advance_ms(10_000);
    let sooner = w.clock.now_ms() + 5 * 60_000;
    crate::public::publish(&w, shop_endpoint(), Some(sooner));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.advance_ms(10_000);
    store.fail_the_paying_journal_once();
    let funded = payer.fund_staged_attempt(attempt_id).await;
    assert!(store_unavailable(&funded), "{funded:?}");
    let earlier = store.journaled_read_limits().unwrap();
    assert_eq!(
        earlier["expires_at"],
        serde_json::json!(sooner),
        "{earlier}"
    );
    drop(payer);
    w.clock.set_ms(t0 + 11 * 60_000);
    let soonest = sooner - 60_000;
    crate::public::publish(&w, shop_endpoint(), Some(soonest));
    let now = w.clock.now_ms();
    change_shop_on_the_dispatch_only(&w, unrelated_app_removed(now));
    let slow = held_dispatch(&w);
    let mut payer = longer_window_on_reads(&w, &store, app_id, &reads, Some(&slow)).await;
    let written = Arc::clone(&store);
    reads.on_record(Box::new(move || {
        let failing = Arc::clone(&written);
        written.on_pass_write(Box::new(move || {
            slow.release();
            failing.fail_the_commit_after_this();
        }));
    }));
    let funded = payer.fund_staged_attempt(attempt_id).await;
    assert!(store_unavailable(&funded), "{funded:?}");
    assert_eq!(store.journaled_read_limits(), Some(earlier), "{funded:?}");
    assert!(w.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_final_check_funding_keeps_the_records_seen_when_its_lookup_fails() {
    // Alice's staged payment, which she confirmed, is planned on bob's record A. Bob replaces
    // A with B, another payload, and only his Dispatch has a newer identity.json. Her copy
    // has aged when the host funds the attempt, and his Dispatch is slow: the check reads B,
    // and while B is judged the Dispatch answers and the store fails the answer's write. The
    // funding ends with that error, and B is kept among the records seen all the same: when
    // bob's Homeserver serves A again, A is older than a record seen and isn't used, so
    // nothing is paid (Paykit spec 4; Dispatch spec 4.2).
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let reads = GatedOwnRead::new(&w);
    let mut payer = longer_window_on_reads(&w, &store, app_id, &reads, None).await;
    let t0 = w.clock.now_ms();
    let planned = crate::public::publish(&w, shop_endpoint(), Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    let mut payment = crate::public::public_to_bob(&w);
    payment.options.unconfirmed_identity_confirmed =
        Some(pubky_dispatch_client::app::UserConfirmed::new());
    let outcome = payer
        .pay_without_request_staged(payment, |_staged| async {
            paykit_sdk::CommitOutcome::Pending
        })
        .await
        .outcome;
    let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
        panic!("{outcome:?}");
    };
    drop(payer);
    w.clock.advance_ms(10_000);
    let other = crate::public::one_endpoint("btc-lightning-bolt12", "lno1other");
    crate::public::publish(&w, other, Some(t0 + DAY_MS));
    let now = w.clock.now_ms();
    change_shop_on_the_dispatch_only(&w, unrelated_app_removed(now));
    w.clock.set_ms(t0 + 11 * 60_000);
    let slow = held_dispatch(&w);
    let mut payer = longer_window_on_reads(&w, &store, app_id, &reads, Some(&slow)).await;
    let judged = Arc::clone(&store);
    reads.on_record(Box::new(move || {
        let failing = Arc::clone(&judged);
        judged.on_seen_read(Box::new(move || {
            slow.release();
            failing.fail_the_next_commit_of_other_state();
        }));
    }));
    let funded = payer.fund_staged_attempt(attempt_id).await;
    assert!(store_unavailable(&funded), "{funded:?}");
    let path = pubky_dispatch_core::records::app_record_path(
        &w.bob.identity().app_keys("shop").app_id_bytes(),
    );
    w.homeserver.put(w.bob_id(), &path, planned);
    let replayed = payer.fund_staged_attempt(attempt_id).await;
    assert_eq!(w.rail.pay_calls(&attempt_id), 0, "{replayed:?}");
    assert!(
        matches!(&replayed, Ok(PayOutcome::Failed { .. }))
            || failed_for_destination(replayed.as_ref().err().and_then(|e| e.refusal())),
        "{replayed:?}"
    );
}

#[tokio::test]
async fn test_final_check_funding_held_on_a_version_other_than_the_one_confirmed() {
    // Bob's shop is renewed: its new certificate is listed, the earlier one still open.
    // Alice's staged payment is planned on the shop's record under the new certificate,
    // which runs for a day, and she confirms it over the Homeserver's copy of his
    // identity.json. Bob publishes another version of it, still listing the new certificate
    // with the earlier one open, and the same payload under the earlier certificate with a
    // deadline 30 s after the host will fund; then he closes the earlier certificate's
    // renewal in a version only his Dispatch knows. When the host funds the attempt her copy
    // has aged and his Dispatch is slow: the Homeserver serves the version she didn't
    // confirm, so the funding is held, and the record under the earlier certificate binds
    // nothing. After that deadline the Dispatch answers, the shop publishes a record running
    // for two days, and the next funding pays (Paykit spec 4, 7.2 step 1; Dispatch spec 4.3).
    use pubky_dispatch_client::testing::{issue_cert, AppSpec};
    use pubky_dispatch_core::records::AppRecord;
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let reads = GatedOwnRead::new(&w);
    let mut payer = longer_window_on_reads(&w, &store, app_id, &reads, None).await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let keys = w.bob.identity().app_keys("shop");
    let id = keys.app_id_bytes();
    let held = w.bob.dispatch().app(&id).record.unwrap();
    let earlier = AppRecord::verify(&held, &w.bob_id())
        .unwrap()
        .cert()
        .clone();
    let scopes: Vec<_> = earlier.scopes().iter().map(String::as_str).collect();
    let spec = AppSpec::new(&scopes).with_permissions(earlier.permissions());
    let now = w.clock.now_ms();
    let renewed = issue_cert(w.bob.identity().key(), &keys, &spec, now + 1).unwrap();
    list_instead(&w, id, &renewed, &earlier, None);
    w.clock.advance_ms(1_000);
    let t0 = w.clock.now_ms();
    serve_shop_under(&w, &renewed, t0, Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    let mut payment = crate::public::public_to_bob(&w);
    payment.options.unconfirmed_identity_confirmed =
        Some(pubky_dispatch_client::app::UserConfirmed::new());
    let outcome = payer
        .pay_without_request_staged(payment, |_staged| async {
            paykit_sdk::CommitOutcome::Pending
        })
        .await
        .outcome;
    let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
        panic!("{outcome:?}");
    };
    drop(payer);
    w.clock.advance_ms(10_000);
    let now = w.clock.now_ms();
    publish_newer(&w, unrelated_app_removed(now));
    let funded_at = now + 11 * 60_000;
    serve_shop_under(&w, &earlier, now, Some(funded_at + 30_000));
    let closed = now - crate::common::HOUR_MS;
    change_shop_on_the_dispatch_only(&w, |body| {
        body.close_renewals(&id, closed);
    });
    w.clock.set_ms(funded_at);
    let slow = held_dispatch(&w);
    let mut payer = longer_window_on_reads(&w, &store, app_id, &reads, Some(&slow)).await;
    let held = payer.fund_staged_attempt(attempt_id).await;
    assert!(matches!(held, Ok(PayOutcome::Pending { .. })), "{held:?}");
    let bound = store.journaled_read_limits();
    w.clock.advance_ms(31_000);
    slow.release();
    let now = w.clock.now_ms();
    serve_shop_under(&w, &renewed, now, Some(now + 2 * DAY_MS));
    let funded = payer.fund_staged_attempt(attempt_id).await;
    assert!(funded.is_ok(), "{funded:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{funded:?}");
    assert_eq!(bound, Some(serde_json::Value::Null));
}

/// The late Dispatch answer closing the earlier certificate's renewal comes `during` a pass
/// of the funding check's read. With `fail_after_write`, the commit after the pass's write
/// fails: the funding ends with that error, and the journal holds the limits it held before
/// the pass, none.
async fn funding_after_a_late_dispatch_answer(during: During, fail_after_write: bool) {
    // Bob's shop is renewed: its new certificate is listed, the earlier one still open.
    // Alice's staged payment, which she confirmed, is planned on the shop's record under the
    // new certificate, which runs for a day. Bob then publishes the same payload under the
    // earlier certificate, with a deadline 30 s after the host will fund, and closes that
    // certificate's renewal; only his Dispatch knows that document. When the host funds
    // the attempt, her copy has aged and his Dispatch is slow: the check reads the record
    // under the Homeserver's document, where the earlier certificate is still open. While
    // the record is judged, a minute passes, the Dispatch answers with the newer document and
    // the shop publishes a record running for two days. The pass is discarded and the next,
    // under the newer document, uses the new record: the discarded pass binds nothing, and
    // the attempt is funded (Paykit spec 4, 7.2; Dispatch spec 3.6, 4.3).
    use pubky_dispatch_client::testing::{issue_cert, AppSpec};
    use pubky_dispatch_core::records::AppRecord;
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let reads = GatedOwnRead::new(&w);
    let mut payer = longer_window_on_reads(&w, &store, app_id, &reads, None).await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let keys = w.bob.identity().app_keys("shop");
    let id = keys.app_id_bytes();
    let held = w.bob.dispatch().app(&id).record.unwrap();
    let earlier = AppRecord::verify(&held, &w.bob_id())
        .unwrap()
        .cert()
        .clone();
    let scopes: Vec<_> = earlier.scopes().iter().map(String::as_str).collect();
    let spec = AppSpec::new(&scopes).with_permissions(earlier.permissions());
    let now = w.clock.now_ms();
    let renewed = issue_cert(w.bob.identity().key(), &keys, &spec, now + 1).unwrap();
    list_instead(&w, id, &renewed, &earlier, None);
    w.clock.advance_ms(1_000);
    let t0 = w.clock.now_ms();
    serve_shop_under(&w, &renewed, t0, Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    let mut payment = crate::public::public_to_bob(&w);
    payment.options.unconfirmed_identity_confirmed =
        Some(pubky_dispatch_client::app::UserConfirmed::new());
    let outcome = payer
        .pay_without_request_staged(payment, |_staged| async {
            paykit_sdk::CommitOutcome::Pending
        })
        .await
        .outcome;
    let Ok(PayOutcome::Pending { attempt_id, .. }) = outcome else {
        panic!("{outcome:?}");
    };
    drop(payer);
    w.clock.advance_ms(10_000);
    let funded_at = w.clock.now_ms() + 11 * 60_000;
    serve_shop_under(&w, &earlier, w.clock.now_ms(), Some(funded_at + 30_000));
    let closed = w.clock.now_ms() - crate::common::HOUR_MS;
    change_shop_on_the_dispatch_only(&w, |body| {
        body.close_renewals(&id, closed);
    });
    w.clock.set_ms(funded_at);
    let slow = held_dispatch(&w);
    let mut payer = longer_window_on_reads(&w, &store, app_id, &reads, Some(&slow)).await;
    // The funding check's read of the shop's record arms the change, which comes `during`
    // the pass.
    let world = Arc::clone(&w);
    let judged = Arc::clone(&store);
    let release = Arc::clone(&slow);
    reads.on_record(Box::new(move || {
        let failing = Arc::clone(&judged);
        arm(
            &judged,
            during,
            Box::new(move || {
                world.clock.advance_ms(60_000);
                let now = world.clock.now_ms();
                serve_shop_under(&world, &renewed, now, Some(now + 2 * DAY_MS));
                release.release();
                if fail_after_write {
                    failing.fail_the_commit_after_this();
                }
            }),
        );
    }));
    let funded = payer.fund_staged_attempt(attempt_id).await;
    assert!(
        w.clock.now_ms() > funded_at + 30_000,
        "{during:?}: {funded:?}"
    );
    if fail_after_write {
        assert!(store_unavailable(&funded), "{funded:?}");
        assert_eq!(
            store.journaled_read_limits(),
            Some(serde_json::Value::Null),
            "{funded:?}"
        );
        assert!(w.rail.all_executions().is_empty());
        return;
    }
    assert!(funded.is_ok(), "{funded:?}");
    assert_eq!(w.rail.pay_calls(&attempt_id), 1, "{funded:?}");
}

#[tokio::test]
async fn test_final_check_pass_discarded_after_its_write_leaves_the_journaled_limits() {
    // Alice's staged payment is planned on bob's record, which runs for a day, and is
    // journaled without read limits. Bob republishes the same payload with a deadline 60 s
    // away, and the host funds the attempt: the check reads that record, and while its
    // records seen are written with that deadline a minute passes, her copy of bob's
    // identity.json ages past its use, and neither his Dispatch nor his Homeserver serves it
    // any more. The pass is discarded after its write, so the journal holds the limits it
    // held before, none, and the funding is refused for the identity (Paykit spec 4, 7.2;
    // Dispatch spec 4.3).
    let w = Arc::new(World::new());
    let store = Arc::new(HookedStore::default());
    let app_id = w
        .wallet_on("wallet", Arc::clone(&store) as Arc<dyn StateStore>)
        .await
        .app_id();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let reads = GatedOwnRead::new(&w);
    let mut payer = longer_window_on_reads(&w, &store, app_id, &reads, None).await;
    let t0 = w.clock.now_ms();
    crate::public::publish(&w, shop_endpoint(), Some(t0 + DAY_MS));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.set_ms(t0 + 9 * 60_000);
    let attempt_id = stage_to_bob(&mut payer, &w).await;
    assert_eq!(store.journal_limits(), Some(false));
    w.clock.advance_ms(10_000);
    let sooner = w.clock.now_ms() + 60_000;
    crate::public::publish(&w, shop_endpoint(), Some(sooner));
    assert!(payer.public_endpoints(&w.bob_id(), None).await.is_ok());
    w.clock.advance_ms(10_000);
    let world = Arc::clone(&w);
    let written = Arc::clone(&store);
    reads.on_record(Box::new(move || {
        arm(
            &written,
            During::Write,
            Box::new(move || {
                world.clock.advance_ms(60_000);
                world.router.remove(BOB_ORIGIN);
                world
                    .homeserver
                    .put(world.bob_id(), IDENTITY_PATH, b"not a document".to_vec());
            }),
        );
    }));
    let refused = payer.fund_staged_attempt(attempt_id).await.unwrap_err();
    assert!(w.clock.now_ms() > sooner, "{refused:?}");
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::AttemptFailed(reason))
                if matches!(reason.as_ref(), paykit_sdk::Refusal::IdentityUnavailable(_))
        ),
        "{refused:?}"
    );
    assert_eq!(store.journal_limits(), Some(false), "{refused:?}");
    assert!(w.rail.all_executions().is_empty());
}
