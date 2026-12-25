//! Destination checks before paying (Paykit spec 4, 6, 7.2 step 1).
//!
//! Destinations come only from the payee (Paykit spec 6): an app pays only to endpoints in a
//! verified message from the payee's current app, or to the payee's public endpoints. Before
//! money moves, the payer checks, against the payee's `identity.json` looked up within the
//! last 10 minutes at its Homeserver and its Dispatch, the higher version taken, through the
//! client's version floor and equivocation check ([`pubky_dispatch_client::app::App::identity_of`],
//! Dispatch spec 4.3):
//!
//! - the message carrying the destination is from the payee, from the app that owns the
//!   destination, and names the obligation paid by its signed fields (a request is the one
//!   paid);
//! - it carries the destination, and hasn't expired: a Private Payment List is used until the
//!   earlier of its `expires_at` and 30 days after its inbox accepted it (Paykit spec 5);
//! - the sending app's certificate allows `paykit_request` (a labelled selling scope counts), a
//!   listed certificate hasn't expired, and the app is current in the payee's
//!   `identity.json`, its certificate counting at the time the message was accepted.
//!
//! A public endpoint's carrier is the payee app's record, read from the Homeserver
//! ([`crate::app_records`]): it names the app whose path it was read from, carries the
//! endpoint in its Paykit member, and requires plain `paykit_request`: an unlabelled proof
//! cannot reach an app holding only a labelled selling scope. It is used only until the
//! earlier of its `expires_at` and its `updated_at` plus the identity's record age limit,
//! and not while its `updated_at` is
//! ahead of the payer's clock (Paykit spec 4, Paykit wire 3.2).
//!
//! A removed app's destinations are ignored, even if its messages or its record are still
//! held (Paykit spec 4).
//!
//! The payee's Dispatch is asked beside the Homeserver's reads, and waited on for at most
//! [`IDENTITY_GRACE_MS`] after them, on the host's [`crate::Timer`]; a lookup still running
//! is kept, and its answer taken at the next check before money moves (Paykit spec 4, 14).
//!
//! A request's or a Private Payment List's endpoint is a verified message's: it needs a copy
//! of the payee's `identity.json` read in the last 10 minutes, from its Homeserver or its
//! Dispatch, and doesn't wait on the Dispatch (Paykit spec 7.2). A public endpoint needs what
//! follows.
//!
//! The payee's `identity.json` is acted on as Dispatch spec 4.3 allows ([`PeerIdentity::may_act`]):
//! once its Dispatch confirmed the copy; otherwise a payment the user started goes on only on
//! the user's explicit confirmation, and an automatic one (an executor) never does.
//!
//! Security: this is the check that stops a payment to a destination an attacker planted. It
//! fails closed: a lookup that fails refuses the payment, and an automatic payment never acts
//! on the Homeserver's copy alone (Paykit spec 7.2).
//!
//! [`PeerIdentity::may_act`]: pubky_dispatch_client::app::PeerIdentity::may_act

use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};

use paykit_lib::app_record::PaykitMember;
use paykit_lib::bodies::RequestDestination;
use paykit_lib::kinds::check_sender_scopes;
use paykit_lib::records::{DestinationSource, StoredMessage};
use paykit_lib::scopes::{acts_as_payee, holds, PaykitScope};
use paykit_lib::Body;
use pubky_dispatch_client::app::{
    DispatchAnswer, DispatchCopy, Initiator, MayAct, PeerIdentity, UserConfirmed, DOC_CACHE_MS,
};
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::records::{AppCert, AppRecord, AppRecordBody, IdentityDoc, Standing};
use serde::{Deserialize, Serialize};

use crate::app_records::PublicAppFailureReason;
use crate::error::{Refusal, Result};
use crate::journal::{Destination, JournalEntry};
use crate::paykit::Paykit;

/// How long a payment waits for the payee's Dispatch to answer a lookup that is still running
/// after the Homeserver's read, before a user's payment may go on the user's confirmation
/// (Dispatch spec 4.3, "No added latency").
pub const IDENTITY_GRACE_MS: u64 = 2_000;

/// The time during which both parts of a public identity lookup are current
/// (Dispatch spec 4.3). A directory-only version has no qualifying observation.
pub(crate) fn public_read_window(identity: &PeerIdentity) -> Option<std::ops::Range<u64>> {
    let read = identity.read_at_ms?;
    Some(read.max(identity.dispatch_lookup_ms)..identity.fresh_until_ms())
}

/// The exact Homeserver observation available to a user when the lookup cannot confirm it.
pub(crate) fn homeserver_window(identity: &PeerIdentity) -> Option<std::ops::Range<u64>> {
    let at = identity.homeserver_read_ms?;
    Some(at..at.saturating_add(DOC_CACHE_MS))
}

fn public_action(identity: &PeerIdentity, now: u64, by: Initiator) -> MayAct {
    match (identity.dispatch_copy, by) {
        (DispatchCopy::Pending, Initiator::User)
            if now
                < identity
                    .dispatch_lookup_ms
                    .saturating_add(IDENTITY_GRACE_MS) =>
        {
            MayAct::WaitUntil(
                identity
                    .dispatch_lookup_ms
                    .saturating_add(IDENTITY_GRACE_MS),
            )
        }
        (
            DispatchCopy::Unavailable | DispatchCopy::Stale | DispatchCopy::Pending,
            Initiator::User,
        ) => {
            if homeserver_window(identity).is_some_and(|window| window.contains(&now)) {
                MayAct::IfUserConfirms
            } else {
                MayAct::LookUpAgain
            }
        }
        _ => identity.may_act(now, by, IDENTITY_GRACE_MS),
    }
}

/// The user's confirmation to act on a payee's `identity.json` the payee's Dispatch didn't
/// confirm (Paykit spec 7.2 step 1; Dispatch spec 4.3): for the copy the call reads, or,
/// once given for one version of the document, for that version alone. A confirmation for
/// one version never stands for another.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Confirmation {
    /// The host's word that the user confirmed.
    _user: UserConfirmed,
    /// The hash of the one document the confirmation was given for, when it names one.
    version: Option<[u8; 32]>,
}

impl Confirmation {
    /// The user's confirmation for the copy the call reads.
    pub(crate) fn any(user: UserConfirmed) -> Self {
        Self {
            _user: user,
            version: None,
        }
    }

    /// The user's confirmation for the document whose hash is `version`, and no other.
    pub(crate) fn of(user: UserConfirmed, version: [u8; 32]) -> Self {
        Self {
            _user: user,
            version: Some(version),
        }
    }

    /// Whether the confirmation stands for `identity`'s document.
    fn covers(&self, identity: &PeerIdentity) -> bool {
        self.version
            .is_none_or(|version| version == identity.doc.hash())
    }
}

/// Whether `confirmed` stands for the user's confirmation of `identity`'s document.
fn confirms(confirmed: Option<Confirmation>, identity: &PeerIdentity) -> bool {
    confirmed.is_some_and(|confirmed| confirmed.covers(identity))
}

/// The payee's copy of `identity.json` may still be acted on now, on the clock (Paykit
/// spec 4, 7.2; Dispatch spec 4.3): read in the last 10 minutes, for a destination a
/// verified message carries; for a public endpoint, as the Dispatch's rules let `by`
/// act, `confirmed` standing for the user's confirmation when it covers that copy.
pub(crate) fn payee_copy_usable(
    now: u64,
    identity: &PeerIdentity,
    need: Need,
    by: Initiator,
    confirmed: Option<Confirmation>,
) -> bool {
    match need {
        Need::FreshCopy => identity
            .read_at_ms
            .and_then(|at| now.checked_sub(at))
            .is_some_and(|age| age < DOC_CACHE_MS),
        Need::DispatchCopy => match public_action(identity, now, by) {
            MayAct::Now => true,
            MayAct::IfUserConfirms => confirms(confirmed, identity),
            _ => false,
        },
    }
}

impl Paykit {
    /// The payee's `identity.json` for acting on its destinations (Paykit spec 4, 7.2; Dispatch
    /// spec 4.3, "The Dispatch's copy"), as [`Paykit::payee_identity_with`] takes it, with no
    /// other reads beside the Dispatch's lookup.
    pub(crate) async fn payee_identity(
        &mut self,
        payee: &[u8; 32],
        need: Need,
        by: Initiator,
        confirmed: Option<Confirmation>,
    ) -> Result<std::result::Result<PeerIdentity, Refusal>> {
        let (identity, _) = self
            .payee_identity_with::<()>(payee, need, by, confirmed, |_| None)
            .await?;
        Ok(identity)
    }

    /// The payee's `identity.json` for acting on its destinations (Paykit spec 4, 7.2; Dispatch
    /// spec 4.3, "The Dispatch's copy"): the copy held while it and its last Dispatch lookup are
    /// fresh, else the Homeserver's copy and then the payee's Dispatch's, through the client's
    /// version floor and equivocation check.
    ///
    /// The Dispatch's lookup runs beside `reads`, the Homeserver reads started from this copy.
    /// For a public endpoint a user may confirm the exact Homeserver observation after the
    /// lookup fails or the grace period on the host timer passes. An automatic payment waits
    /// for an answer. An outstanding lookup stays with this payee for the next check
    /// before money moves (Paykit spec 4, 14; Dispatch spec 4.3, "No added latency").
    /// `Err` inside holds the refusal; the reads' result comes with it.
    pub(crate) async fn payee_identity_with<R: Send + 'static>(
        &mut self,
        payee: &[u8; 32],
        need: Need,
        by: Initiator,
        confirmed: Option<Confirmation>,
        reads: impl FnOnce(&PeerIdentity) -> Option<BoxFuture<'static, R>>,
    ) -> Result<(std::result::Result<PeerIdentity, Refusal>, Option<R>)> {
        let mut reads = Some(reads);
        let mut read: Option<R> = None;
        let mut refresh = false;
        loop {
            // A lookup still running from an earlier check goes on: its copy and its answer,
            // while the copy is fresh.
            // Apply an answer already received, including one for a copy whose
            // time window has since expired. Its signed document still sets the floor.
            if let Err(refusal) = self.take_kept_lookup(payee).await? {
                return Ok((Err(refusal), read));
            }
            let kept = self.lookups.remove(payee).filter(|kept| {
                public_read_window(&kept.identity)
                    .is_some_and(|window| window.contains(&self.now()))
            });
            let (identity, dispatch) = match kept {
                Some(kept) => (kept.identity, Some(kept.dispatch)),
                None => match self.app.begin_identity_lookup(payee, refresh).await {
                    Ok(lookup) => (lookup.identity, lookup.dispatch.map(PendingLookup::new)),
                    Err(error) => {
                        let why = format!(
                            "Dispatch spec 4.3: the payee's identity.json can't be read now: {error}"
                        );
                        crate::pay::unless_local_stop(error)?;
                        return Ok((Err(Refusal::IdentityUnavailable(why)), read));
                    }
                },
            };
            let started = reads.take().and_then(|start| start(&identity));
            let identity = match dispatch {
                None => {
                    if let Some(started) = started {
                        read = Some(started.await);
                    }
                    identity
                }
                Some(dispatch) => {
                    // A destination a verified message carries doesn't wait on the dispatch:
                    // its answer is taken only if it is there already.
                    let sleep: BoxFuture<'static, ()> = match (need, by) {
                        (Need::DispatchCopy, Initiator::Automatic) => {
                            Box::pin(std::future::pending())
                        }
                        (Need::DispatchCopy, _) => self.timer.sleep(IDENTITY_GRACE_MS),
                        (Need::FreshCopy, _) => Box::pin(async {}),
                    };
                    let (lookup, done) = race(dispatch, started, sleep).await;
                    if done.is_some() {
                        read = done;
                    }
                    match lookup {
                        Lookup::Answered(answer) => {
                            match self.app.finish_identity_lookup(answer).await {
                                Ok(identity) => identity,
                                Err(error) => {
                                    let refusal = not_taken(&error);
                                    crate::pay::unless_local_stop(error)?;
                                    return Ok((Err(refusal), read));
                                }
                            }
                        }
                        Lookup::Running(dispatch) => {
                            self.lookups.insert(
                                *payee,
                                KeptLookup {
                                    identity: identity.clone(),
                                    dispatch,
                                },
                            );
                            identity
                        }
                    }
                }
            };
            if need == Need::FreshCopy {
                // A copy read in the last 10 minutes, from the Homeserver or the Dispatch, is
                // the one acted on (Paykit spec 7.2); the Dispatch's confirmation isn't needed.
                if payee_copy_usable(self.now(), &identity, need, by, confirmed) {
                    return Ok((Ok(identity), read));
                }
                if !refresh {
                    refresh = true;
                    continue;
                }
                return Ok((
                    Err(Refusal::IdentityUnavailable(
                        "Paykit spec 7.2: no copy of the payee's identity.json read in the last \
                         10 minutes"
                            .into(),
                    )),
                    read,
                ));
            }
            match public_action(&identity, self.now(), by) {
                MayAct::Now => return Ok((Ok(identity), read)),
                MayAct::IfUserConfirms if confirms(confirmed, &identity) => {
                    return Ok((Ok(identity), read))
                }
                MayAct::IfUserConfirms => return Ok((Err(Refusal::IdentityUnconfirmed), read)),
                MayAct::No | MayAct::LookUpAgain | MayAct::WaitForLookup | MayAct::WaitUntil(_)
                    if !refresh =>
                {
                    refresh = true;
                }
                _ => {
                    return Ok((
                        Err(Refusal::IdentityUnavailable(
                            "Dispatch spec 4.3: no fresh copy of the payee's identity.json that \
                             its dispatch confirmed; an automatic payment never acts on the \
                             Homeserver's copy alone"
                                .into(),
                        )),
                        read,
                    ))
                }
            }
        }
    }

    /// The checks of a destination before money moves (Paykit spec 4, 7.2): the payee's
    /// `identity.json` that passed them, as the lookup found it, or the refusal.
    /// `before_attempt` is the check before any write: a public endpoint a fresh read finds
    /// replaced is refused as [`crate::HeldForUserReason::PublicEndpointChanged`], and one
    /// withdrawn as [`Refusal::NoDestination`], as the read that planned the payment would
    /// have refused them (Paykit spec 8.4). Once the attempt is recorded both are
    /// [`Refusal::Destination`], which fails it.
    ///
    /// The destination, its carrier and its obligation are `entry`'s, judged with its
    /// [`ReadLimits`] from the first check, before any read. A public endpoint's record this
    /// check reads again tightens them once the pass of the read that judged it is kept,
    /// after the pass's identity check and before the record's time is judged, and the pass
    /// is checked again after that write (see [`ReadBind`]); once the attempt is recorded,
    /// they are committed with the records seen that pass keeps. `confirmed` covers only the
    /// version of the payee's `identity.json` it names, if it names one ([`Confirmation`]).
    pub(crate) async fn check_destination(
        &mut self,
        entry: &mut JournalEntry,
        carrier: &Carrier,
        by: Initiator,
        confirmed: Option<Confirmation>,
        before_attempt: bool,
    ) -> Result<std::result::Result<PeerIdentity, Refusal>> {
        let payee = &entry.payee.clone();
        let destination = &entry.destination.clone();
        let request_hash = entry.request_hash()?;
        let request_hash = request_hash.as_ref();
        let limits = entry.read_limits;
        let clocks = self.clocks();
        let judged = |clocks| {
            carries_under(
                payee,
                destination,
                carrier,
                limits,
                request_hash,
                None,
                clocks,
            )
        };
        let mut expired = None;
        if let Err(why) = judged(clocks) {
            // A record whose expiry only the service's time shows is judged below with the
            // identity's age limit too, which may show it expired on the device clock: the
            // refusal then names no clock behind (Paykit spec 4, 7.2).
            let device_only = Clocks {
                service: None,
                ..clocks
            };
            let by_service_alone =
                matches!(carrier, Carrier::Record(_)) && judged(device_only).is_ok();
            if !by_service_alone {
                return Ok(Err(Refusal::Destination(why)));
            }
            expired = Some(why);
        }
        // Dispatch spec 4.3 asks for the Dispatch's confirmation for public endpoints only; a
        // request's or a list's endpoint is the payee's verified message (Paykit spec 7.2).
        let mut identity = match self
            .payee_identity(payee, Need::of(carrier), by, confirmed)
            .await?
        {
            Ok(identity) => identity,
            Err(refusal) => return Ok(Err(known(expired, refusal))),
        };
        // A read is reused only while the payee app records kept still use the record it
        // selected, judged now (Paykit spec 4).
        let reused = match carrier {
            Carrier::Record(record) => {
                self.last_public_read
                    .as_ref()
                    .is_some_and(|read| read.qualifies(record, &identity, self.now()))
                    && self.seen_still_uses(payee, record).await?
            }
            _ => false,
        };
        match carrier {
            Carrier::Record(kept) if !reused => {
                // A changed source or a recovered payment needs a fresh read of the selected app.
                let mut failures = Vec::new();
                let mut bind = ReadBind {
                    entry: &mut *entry,
                    kept: (**kept).clone(),
                    journaled: !before_attempt,
                };
                let checked = Box::pin(self.public_records(
                    payee,
                    Some(destination.app_id),
                    by,
                    confirmed,
                    &mut failures,
                    Some(&mut bind),
                ))
                .await?;
                // Before any write, a record that verified now and changes the selected
                // endpoint is refused as the read that planned the payment would have
                // refused it; anything else keeps the destination's refusal below.
                let change = match &checked {
                    Ok((_, records))
                        if before_attempt
                            && !records.iter().any(|r| {
                                record_carries(payee, destination, &r.record, None, self.clocks())
                                    .is_ok()
                            })
                            && !failures.iter().any(|failure| {
                                failure.app_id == destination.app_id
                                    && matches!(failure.reason, PublicAppFailureReason::Expired(_))
                            }) =>
                    {
                        public_change(destination, records, &failures)?
                    }
                    _ => None,
                };
                if let Some(refusal) = change {
                    return Ok(Err(refusal));
                }
                // The newest record read that carries the endpoint, judged on one reading of
                // the clocks.
                let clocks = self.clocks();
                let fresh = checked.as_ref().ok().and_then(|(_, records)| {
                    records
                        .iter()
                        .filter(|r| {
                            record_carries(payee, destination, &r.record, None, clocks).is_ok()
                        })
                        .max_by_key(|r| r.record.updated_at())
                        .map(|r| r.record.clone())
                });
                match (checked, fresh) {
                    (Ok((checked, _)), Some(_)) => identity = checked,
                    // The limits the read kept name a deadline it passed; else a record the
                    // read found expired keeps its reason, a device clock behind the
                    // service's time included (Paykit spec 7.2).
                    (Ok((checked, _)), None) => return Ok(Err(self.destination_valid(
                        payee,
                        destination,
                        carrier,
                        entry.read_limits,
                        request_hash,
                        &checked.doc,
                        self.now(),
                    ).err().unwrap_or_else(|| Refusal::Destination(
                        failures
                            .into_iter()
                            .find_map(|failure| match failure.reason {
                                PublicAppFailureReason::Expired(why)
                                | PublicAppFailureReason::Refused(why)
                                    if failure.app_id == destination.app_id => Some(why),
                                _ => None,
                            })
                            .unwrap_or_else(|| "Paykit spec 7.2: the payee app no longer offers the selected public endpoint".into()),
                    )))),
                    (Err(refusal), _) => return Ok(Err(known(expired, refusal))),
                }
            }
            _ => {}
        }
        // The lookup awaited the network: the destination is judged again on the clock now.
        Ok(self
            .destination_valid(
                payee,
                destination,
                carrier,
                entry.read_limits,
                request_hash,
                &identity.doc,
                self.now(),
            )
            .map(|()| identity))
    }

    /// The payee's Dispatch lookup kept from an earlier check, taken if its answer has come,
    /// without waiting for one that hasn't (Paykit spec 4): the copy it gives, or `None`
    /// when none was kept or it still runs, kept again. `Err` inside: the client refused
    /// the answer, and nothing is paid on it.
    pub(crate) async fn take_kept_lookup(
        &mut self,
        payee: &[u8; 32],
    ) -> Result<std::result::Result<Option<PeerIdentity>, Refusal>> {
        let Some(kept) = self.lookups.remove(payee) else {
            return Ok(Ok(None));
        };
        match race::<()>(kept.dispatch, None, Box::pin(async {})).await {
            (Lookup::Answered(answer), _) => match self.app.finish_identity_lookup(answer).await {
                Ok(identity) => Ok(Ok(Some(identity))),
                // An answer the client refuses to take is no answer to ignore: it may show
                // the payee's identity.json equivocating, and then nothing is paid to it
                // (Dispatch wire 3.3). It refuses as it does anywhere else.
                Err(error) => {
                    let refusal = not_taken(&error);
                    crate::pay::unless_local_stop(error)?;
                    Ok(Err(refusal))
                }
            },
            (Lookup::Running(dispatch), _) => {
                self.lookups.insert(
                    *payee,
                    KeptLookup {
                        identity: kept.identity,
                        dispatch,
                    },
                );
                Ok(Ok(None))
            }
        }
    }

    /// Inspect an arrived Dispatch answer without waiting or taking it. The owner still
    /// finishes that exact answer through the client before acting on it (Paykit spec 7.2).
    pub(crate) fn inspect_ready_lookup<T>(
        &mut self,
        payee: &[u8; 32],
        inspect: impl FnOnce(&DispatchAnswer) -> T,
    ) -> Option<T> {
        use std::task::Waker;
        let kept = self.lookups.get_mut(payee)?;
        let mut cx = Context::from_waker(Waker::noop());
        match Pin::new(&mut kept.dispatch).poll(&mut cx) {
            Poll::Ready(answer) => {
                let result = inspect(&answer);
                kept.dispatch = PendingLookup::new(std::future::ready(answer));
                Some(result)
            }
            Poll::Pending => None,
        }
    }

    /// The checks of a destination that need no network, on the clock now and the payee's
    /// `identity.json` taken (Paykit spec 4, 5, 7.2): the carrier carries it and hasn't
    /// expired, nor passed the payment's `limits`, and its app is current. Run again after
    /// every await before money moves.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn destination_valid(
        &self,
        payee: &[u8; 32],
        destination: &Destination,
        carrier: &Carrier,
        limits: Option<ReadLimits>,
        request_hash: Option<&[u8; 32]>,
        doc: &IdentityDoc,
        now: u64,
    ) -> std::result::Result<(), Refusal> {
        // Judged again immediately before handoff, by both clocks (Paykit spec 7.2).
        let clocks = Clocks {
            device: now,
            service: self.service_time(),
        };
        carries_under(
            payee,
            destination,
            carrier,
            limits,
            request_hash,
            Some(doc),
            clocks,
        )
        .map_err(Refusal::Destination)?;
        current(doc, &destination.app_id, carrier, clocks).map_err(Refusal::Destination)
    }
}

/// The refusal of a Dispatch answer the client wouldn't take, such as two documents at one
/// version, equivocation (Dispatch wire 3.3), for which the client also raises
/// `AppEvent::PeerEquivocation` for the host to alert the user, and refuses every later
/// lookup of that identity.
fn not_taken(error: &pubky_dispatch_client::app::AppError) -> Refusal {
    Refusal::IdentityUnavailable(format!(
        "Dispatch spec 4.3: the payee's identity.json can't be taken: {error}"
    ))
}

/// What a destination needs of the payee's `identity.json` (Paykit spec 4, 7.2; Dispatch spec
/// 4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Need {
    /// A public endpoint: the copy the payee's Dispatch confirmed, waited on through a grace,
    /// or the user's explicit confirmation without it.
    DispatchCopy,
    /// A destination a verified message carries: a copy read in the last 10 minutes.
    FreshCopy,
}

impl Need {
    /// What `carrier`'s destination needs.
    pub(crate) fn of(carrier: &Carrier) -> Self {
        match carrier {
            Carrier::Message(_) => Self::FreshCopy,
            Carrier::Record(_) => Self::DispatchCopy,
        }
    }
}

/// A payee's Dispatch lookup still running after its grace, with the copy it began from. An
/// answer the payment fence saw come is kept in it, as a lookup that answers at once.
pub(crate) struct KeptLookup {
    pub(crate) identity: PeerIdentity,
    pub(crate) dispatch: PendingLookup,
}

/// A Dispatch lookup's answer to come.
///
/// The boxed future is `Send` but not `Sync`, and [`Paykit`] keeps it, so it sits in a
/// `Mutex`: `Paykit` is then `Sync`, and the future of a call awaiting a `&self` method is
/// `Send`, for a host to spawn on a multi-threaded runtime. The `Mutex` is never locked: the
/// future is polled only through `&mut`.
pub(crate) struct PendingLookup(Mutex<BoxFuture<'static, DispatchAnswer>>);

impl PendingLookup {
    fn new(future: impl Future<Output = DispatchAnswer> + Send + 'static) -> Self {
        Self(Mutex::new(Box::pin(future)))
    }
}

impl Future for PendingLookup {
    type Output = DispatchAnswer;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<DispatchAnswer> {
        // Never locked, so never poisoned; a poisoned `Mutex` would still hold the future.
        let future = self
            .get_mut()
            .0
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        future.as_mut().poll(cx)
    }
}

/// Where a Dispatch lookup stands after [`race`].
enum Lookup {
    Answered(DispatchAnswer),
    Running(PendingLookup),
}

/// Run the Dispatch's lookup beside `reads` until they finish, then wait on it at most until
/// `grace` resolves (Dispatch spec 4.3, "No added latency"). Both are polled in turn on the
/// caller's task: nothing is spawned, and a lookup not answered is handed back to be kept.
async fn race<R>(
    mut dispatch: PendingLookup,
    reads: Option<BoxFuture<'static, R>>,
    mut grace: BoxFuture<'static, ()>,
) -> (Lookup, Option<R>) {
    let mut answer = None;
    let mut done = None;
    if let Some(mut reads) = reads {
        std::future::poll_fn(|cx| {
            if answer.is_none() {
                if let Poll::Ready(a) = Pin::new(&mut dispatch).poll(cx) {
                    answer = Some(a);
                }
            }
            match reads.as_mut().poll(cx) {
                Poll::Ready(value) => {
                    done = Some(value);
                    Poll::Ready(())
                }
                Poll::Pending => Poll::Pending,
            }
        })
        .await;
    }
    if let Some(answer) = answer {
        return (Lookup::Answered(answer), done);
    }
    let answered = std::future::poll_fn(|cx| {
        if let Poll::Ready(a) = Pin::new(&mut dispatch).poll(cx) {
            return Poll::Ready(Some(a));
        }
        grace.as_mut().poll(cx).map(|()| None)
    })
    .await;
    match answered {
        Some(answer) => (Lookup::Answered(answer), done),
        None => (Lookup::Running(dispatch), done),
    }
}

/// What carries a destination (Paykit spec 4, 7.2): a verified message from the payee, a
/// request or a Private Payment List, or the payee app's verified record, for a public
/// endpoint.
#[derive(Clone, Debug)]
pub(crate) enum Carrier {
    /// A request or a Private Payment List.
    Message(Box<StoredMessage>),
    /// An app record, read from the Homeserver.
    Record(Box<AppRecord>),
}

impl Carrier {
    /// The certificate the carrier came with.
    fn cert(&self) -> &AppCert {
        match self {
            Self::Message(message) => message.cert(),
            Self::Record(record) => record.cert(),
        }
    }

    /// When the certificate must count: when the inbox accepted the message, or now for a
    /// record, read now.
    fn counts_at(&self, now: u64) -> u64 {
        match self {
            Self::Message(message) => message.accepted_at().unwrap_or(now),
            Self::Record(_) => now,
        }
    }
}

/// The clocks a destination's expiry is judged by (Paykit spec 7.2, check the destination):
/// the device clock, and the highest service time the app has verified for its own account
/// at its current service. A destination has expired once its expiry is at or before the
/// later of the two, so a device clock running behind a verified service time never keeps an
/// expired destination usable; with no service time verified, the device clock decides.
/// Other checks, such as a record's `updated_at` ahead of the clock, stay on the device clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Clocks {
    pub(crate) device: u64,
    pub(crate) service: Option<u64>,
}

impl Clocks {
    /// Whether a destination expiring at `at` has expired by the later clock (Paykit spec 7.2).
    pub(crate) fn past(&self, at: u64) -> bool {
        paykit_lib::periods::destination_expired(at, self.device, self.service)
    }

    /// What a refusal of an expiry at `at` adds when only the service time shows it passed:
    /// the payer tells the user that its device clock is behind the service's time.
    pub(crate) fn note(&self, at: u64) -> &'static str {
        if at > self.device {
            ", by the service's time: the device clock is behind it"
        } else {
            ""
        }
    }
}

impl Paykit {
    /// The device clock now, and the highest service time verified, to judge an expiry by.
    pub(crate) fn clocks(&self) -> Clocks {
        Clocks {
            device: self.now(),
            service: self.service_time(),
        }
    }
}

/// The carrier carries the destination, names the obligation, and hasn't expired by either
/// of `clocks` (Paykit spec 4, 5, 7.2). A record's age limit needs the identity's
/// `identity.json`, and is checked with the app's standing ([`current`]).
#[cfg(test)]
pub(crate) fn carries(
    payee: &[u8; 32],
    destination: &Destination,
    carrier: &Carrier,
    request_hash: Option<&[u8; 32]>,
    clocks: Clocks,
) -> std::result::Result<(), String> {
    carries_under(
        payee,
        destination,
        carrier,
        None,
        request_hash,
        None,
        clocks,
    )
}

/// The carrier carries the destination, names the obligation, and hasn't expired by either
/// of `clocks` (Paykit spec 4, 5, 7.2). A record is judged also by the age limit of `doc`,
/// the payee's `identity.json`, when it is known, and by a public payment's `limits`, all
/// together: the earliest limit passed names the refusal, so it says the device clock is
/// behind only when no limit has passed on the device clock. A record's age limit is also
/// checked with the app's standing ([`current`]).
pub(crate) fn carries_under(
    payee: &[u8; 32],
    destination: &Destination,
    carrier: &Carrier,
    limits: Option<ReadLimits>,
    request_hash: Option<&[u8; 32]>,
    doc: Option<&IdentityDoc>,
    clocks: Clocks,
) -> std::result::Result<(), String> {
    let carrier = match carrier {
        Carrier::Message(message) => message,
        Carrier::Record(record) => {
            record_names(payee, destination, record)?;
            let max_age_s = doc.map(|doc| doc.record_max_age_ms() / 1000);
            let age_limit = max_age_s.map(|age| record.trusted_until(age));
            let [read_expiry, read_age] = limits.map_or([(None, ""); 2], |l| l.bounds(max_age_s));
            return record_time(
                record,
                &[
                    (record.expires_at(), "the record is past its expires_at"),
                    (
                        age_limit,
                        "the record is past the identity's record age limit",
                    ),
                    read_expiry,
                    read_age,
                ],
                clocks,
            );
        }
    };
    if &carrier.sender() != payee {
        return Err("Paykit spec 6: the destination comes from another identity".into());
    }
    if carrier.message().from.app_id != destination.app_id {
        return Err("Paykit wire 4.4: the destination isn't owned by the sending app".into());
    }
    let endpoint_id = destination.endpoint_id().map_err(|e| e.to_string())?;
    match (
        destination.source().map_err(|e| e.to_string())?,
        carrier.body(),
    ) {
        (DestinationSource::Request, Body::PaymentRequest(request)) => {
            if request_hash.is_some_and(|h| *h != carrier.hash()) {
                return Err("Paykit spec 7.2: the destination comes from another request".into());
            }
            let RequestDestination::Endpoints(endpoints) = &request.destination else {
                return Err("Paykit spec 8.1: the request carries no endpoints".into());
            };
            if endpoints
                .get(&endpoint_id)
                .is_none_or(|p| p.as_str() != destination.payload)
            {
                return Err("Paykit spec 7.2: the request doesn't carry the destination".into());
            }
            Ok(())
        }
        (DestinationSource::Request, Body::PaymentPeriodDetails(details)) => {
            if request_hash.is_none_or(|hash| carrier.message().refs.as_slice() != [*hash]) {
                return Err("Paykit spec 8.2: the period details name another request".into());
            }
            if !period_endpoint_matches(details, destination) {
                return Err(
                    "Paykit spec 7.2: the period details do not carry the destination".into(),
                );
            }
            if clocks.past(details.expires_at) {
                return Err(format!(
                    "Paykit wire 4.9: the period details have expired{}",
                    clocks.note(details.expires_at)
                ));
            }
            Ok(())
        }
        (DestinationSource::List, Body::PrivatePaymentList(list)) => {
            let listed = list
                .payment_endpoints
                .get(&endpoint_id)
                .is_some_and(|e| e.payload.as_str() == destination.payload);
            if !listed || destination.list_version != Some(list.version) {
                return Err("Paykit spec 7.2: the list doesn't carry the destination".into());
            }
            let until = list.usable_until(carrier.accepted_at().unwrap_or(0));
            if clocks.past(until) {
                return Err(format!(
                    "Paykit spec 5: the Private Payment List has expired{}",
                    clocks.note(until)
                ));
            }
            Ok(())
        }
        _ => Err("Paykit spec 7.2: no verified message carries the destination".into()),
    }
}

/// Match the signed endpoint identifier and its actual payment method payload.
pub(crate) fn period_endpoint_matches(
    details: &paykit_lib::bodies::PeriodDetails,
    destination: &Destination,
) -> bool {
    destination
        .endpoint_id()
        .ok()
        .and_then(|id| details.payment_endpoints.as_ref()?.get(&id))
        .is_some_and(|payload| payload.as_str() == destination.payload)
}

/// How the selected app's records read now change the public endpoint `destination`
/// selected (Paykit spec 8.4): another payload under its identifier is
/// [`crate::HeldForUserReason::PublicEndpointChanged`]; a record that no longer offers the
/// identifier, or an app that offers no public endpoint at all with no failure of its
/// read, is [`Refusal::NoDestination`]. `None` when the app's read failed, or a record
/// offers the same payload and failed only on its time limits.
fn public_change(
    destination: &Destination,
    records: &[crate::app_records::UsableRecord],
    failures: &[crate::app_records::PublicAppFailure],
) -> Result<Option<Refusal>> {
    let id = destination.endpoint_id()?;
    for usable in records
        .iter()
        .filter(|usable| usable.record.body().app_id == destination.app_id)
    {
        match usable.member.public_endpoints.get(&id) {
            Some(payload) if payload.as_str() != destination.payload => {
                return Ok(Some(Refusal::HeldForUser(
                    crate::HeldForUserReason::PublicEndpointChanged,
                )))
            }
            Some(_) => return Ok(None),
            None => {}
        }
    }
    // An app whose read failed says nothing of a withdrawal; one read with no record, or
    // none with public endpoints, withdrew them.
    let failed = failures
        .iter()
        .any(|failure| failure.app_id == destination.app_id);
    Ok((!failed).then(|| {
        Refusal::NoDestination(
            "Paykit spec 8.4: the payee app no longer offers the selected public endpoint".into(),
        )
    }))
}

/// A public endpoint's record carries it (Paykit spec 4, Paykit wire 3.2): it names it
/// ([`record_names`]), is before any signed deadline, and its `updated_at` isn't ahead of
/// the payer's clock.
fn record_carries(
    payee: &[u8; 32],
    destination: &Destination,
    record: &AppRecord,
    age_limit: Option<u64>,
    clocks: Clocks,
) -> std::result::Result<(), String> {
    record_names(payee, destination, record)?;
    check_record_time(record, age_limit, clocks)
}

/// A public endpoint's record names it, whatever its time (Paykit spec 4, Paykit wire
/// 3.2): the payee's record of the app the destination names, whose Paykit member reads and
/// lists the endpoint with its payload.
fn record_names(
    payee: &[u8; 32],
    destination: &Destination,
    record: &AppRecord,
) -> std::result::Result<(), String> {
    if destination.source().map_err(|e| e.to_string())? != DestinationSource::Public {
        return Err("Paykit spec 7.2: no verified message carries the destination".into());
    }
    if &record.body().identity != payee {
        return Err("Paykit spec 6: the destination comes from another identity".into());
    }
    if record.body().app_id != destination.app_id {
        return Err("Paykit wire 3.2: the record isn't the destination app's".into());
    }
    let member = PaykitMember::read(record).map_err(|e| e.to_string())?;
    let endpoint_id = destination.endpoint_id().map_err(|e| e.to_string())?;
    if member
        .public_endpoints
        .get(&endpoint_id)
        .is_none_or(|p| p.as_str() != destination.payload)
    {
        return Err("Paykit spec 7.2: the record doesn't carry the destination".into());
    }
    Ok(())
}

/// A record's time limits (Paykit spec 4): an `updated_at` ahead of the device clock, and,
/// passed by either clock, its signed `expires_at` and the identity's age limit
/// `age_limit`, the end of the record's `updated_at` plus `record_max_age`, when the
/// payee's `identity.json` is known. The earliest limit passed names the refusal, so it
/// says the device clock is behind only when the device clock shows no limit passed.
pub(crate) fn check_record_time(
    record: &AppRecord,
    age_limit: Option<u64>,
    clocks: Clocks,
) -> std::result::Result<(), String> {
    record_time(
        record,
        &[
            (record.expires_at(), "the record is past its expires_at"),
            (
                age_limit,
                "the record is past the identity's record age limit",
            ),
        ],
        clocks,
    )
}

/// `record`'s `updated_at` isn't ahead of the device clock, and no limit of `limits` has
/// passed by either clock: the earliest passed names the refusal.
fn record_time(
    record: &AppRecord,
    limits: &[(Option<u64>, &str)],
    clocks: Clocks,
) -> std::result::Result<(), String> {
    if record.is_ahead(clocks.device) {
        return Err("Paykit spec 4: the record's updated_at is ahead of the device clock".into());
    }
    past_limit(limits, clocks)
}

/// The earliest of `limits` that either clock has passed names the refusal.
fn past_limit(limits: &[(Option<u64>, &str)], clocks: Clocks) -> std::result::Result<(), String> {
    match limits
        .iter()
        .filter_map(|(at, what)| at.map(|at| (at, *what)))
        .filter(|(at, _)| clocks.past(*at))
        .min_by_key(|(at, _)| *at)
    {
        Some((at, what)) => Err(format!("Paykit spec 4: {what}{}", clocks.note(at))),
        None => Ok(()),
    }
}

/// The time limits a public payment keeps from the records of its app read again after
/// the payment was planned, each still carrying the selected endpoint with its payload
/// (Paykit spec 4, 7.2): the soonest signed `expires_at` and the earliest `updated_at` of
/// them and of the record kept. A destination is judged on them beside the kept record's
/// own limits, the identity's record age limit counted from that `updated_at` at each
/// check, so they only ever bring the payment's deadline sooner: neither a later record
/// nor a later `record_max_age`, raised or lowered, lets it go past a deadline a verified
/// record set, nor on a record the age limit then verified has aged out. A record read
/// again under a conflict, an earlier one, counts the same (Dispatch spec 4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadLimits {
    /// The soonest signed `expires_at`, if any of them signs one.
    #[serde(deserialize_with = "Option::deserialize")]
    expires_at: Option<u64>,
    /// The earliest `updated_at`.
    updated_at: u64,
}

impl ReadLimits {
    /// Tighten `limits`, kept for a payment planned on `kept`, by `read`, a record read
    /// again that still carries its endpoint. Left as they are, `None` included, when
    /// `read` brings nothing sooner.
    pub(crate) fn tighten(limits: &mut Option<Self>, kept: &AppRecord, read: &AppRecord) {
        let held = limits.unwrap_or(Self {
            expires_at: kept.expires_at(),
            updated_at: kept.updated_at(),
        });
        let next = Self {
            expires_at: match (held.expires_at, read.expires_at()) {
                (Some(held), Some(read)) => Some(held.min(read)),
                (held, read) => held.or(read),
            },
            updated_at: held.updated_at.min(read.updated_at()),
        };
        if next != held {
            *limits = Some(next);
        }
    }

    /// The limits, each named for a refusal: the signed deadline, and, with the payee's
    /// `record_max_age_s` known, the age limit.
    fn bounds(self, record_max_age_s: Option<u64>) -> [(Option<u64>, &'static str); 2] {
        let by_age =
            record_max_age_s.map(|age| self.updated_at.saturating_add(age.saturating_mul(1000)));
        [
            (
                self.expires_at,
                "a record read again for the payment is past its expires_at",
            ),
            (
                by_age,
                "a record read again for the payment is past the identity's record age limit",
            ),
        ]
    }

    /// The limits passed by either clock.
    #[cfg(test)]
    fn check(
        self,
        record_max_age_s: Option<u64>,
        clocks: Clocks,
    ) -> std::result::Result<(), String> {
        past_limit(&self.bounds(record_max_age_s), clocks)
    }

    /// Whether these limits are no looser than `kept`'s own, the record they were kept
    /// for: they only ever bring its limits sooner.
    pub(crate) fn within(self, kept: &AppRecordBody) -> bool {
        self.updated_at <= kept.updated_at
            && kept
                .expires_at
                .is_none_or(|at| self.expires_at.is_some_and(|limit| limit <= at))
    }
}

/// A payment's journal entry while a destination check reads its public endpoint's app
/// again (Paykit spec 4, 7.2; Dispatch spec 4.2). The record the reader uses for that app,
/// when it names the endpoint with its payload, tightens the entry's [`ReadLimits`] once the
/// pass of the read that judged it is kept, after the pass's last identity check and before
/// the record's time is judged: a deadline it signs binds the payment even when it has passed
/// by then. An entry already `journaled` is committed in the same commit as the records seen
/// the pass keeps, or alone when it keeps none, so no later check sees the read without its
/// limits. The pass is checked again after that write; found invalid then, or ended by an
/// error, it gives the entry back the limits it held before it.
pub(crate) struct ReadBind<'a> {
    /// The payment's entry.
    pub(crate) entry: &'a mut JournalEntry,
    /// The record the payment was planned on.
    kept: AppRecord,
    /// Whether the entry is journaled already: after the attempt is recorded.
    pub(crate) journaled: bool,
}

impl ReadBind<'_> {
    /// Tighten the entry's limits by `used`: whether they changed. A record binds a payment
    /// only when both hold:
    /// 1. this read confirmed it as the record the reader uses for the app, the record served
    ///    and verified now, or one held that the read keeps using, never a copy held that the
    ///    read didn't use: the caller passes only that record (`judge_public_records`);
    /// 2. it passes every check of a record used but its time, which is what it binds: it
    ///    may speak for the payee under `doc` at `now` ([`record_speaks`]), and names the
    ///    endpoint with its payload ([`record_names`]).
    pub(crate) fn tighten(&mut self, used: &AppRecord, doc: &IdentityDoc, now: u64) -> bool {
        let app_id = self.entry.destination.app_id;
        if record_names(&self.entry.payee, &self.entry.destination, used).is_err()
            || record_speaks(doc, &app_id, used, now).is_err()
        {
            return false;
        }
        let before = self.entry.read_limits;
        ReadLimits::tighten(&mut self.entry.read_limits, &self.kept, used);
        self.entry.read_limits != before
    }
}

/// The refusal of a check that couldn't finish: an expiry the service's time already
/// showed, `expired`, stays the refusal (Paykit spec 4, 7.2).
fn known(expired: Option<String>, refusal: Refusal) -> Refusal {
    expired.map_or(refusal, Refusal::Destination)
}

/// The app `app_id` that sent the carrier, or whose record it is, is current in the payee's
/// `identity.json`, with a certificate that allows the destination and, when listed, hasn't
/// expired. Nothing else of the certificate counts (Paykit wire 3.1). Requests and period
/// details may come from a labelled selling app. A list or public record requires plain
/// `paykit_request`. The record stays within the identity's age limit (Paykit spec 4).
pub(crate) fn current(
    doc: &IdentityDoc,
    app_id: &[u8; 16],
    carrier: &Carrier,
    clocks: Clocks,
) -> std::result::Result<(), String> {
    let now = clocks.device;
    let cert = carrier.cert();
    let message = match carrier {
        Carrier::Message(message) => message,
        Carrier::Record(record) => {
            record_speaks(doc, app_id, record, now)?;
            // The record age limit is the identity's (Paykit spec 4): a record is used only
            // until its `updated_at` plus `record_max_age`, whatever `expires_at` it signed.
            let until = record.trusted_until(doc.record_max_age_ms() / 1000);
            if clocks.past(until) {
                return Err(format!(
                    "Paykit spec 4: the record is past the identity's record age limit{}",
                    clocks.note(until)
                ));
            }
            return Ok(());
        }
    };
    let allowed = check_sender_scopes(message.message(), cert.scopes()).is_ok()
        && acts_as_payee(cert.scopes());
    current_app(doc, app_id, cert, allowed, carrier.counts_at(now), now)
}

/// `record`, of the app `app_id`, may speak for the payee whatever its time (Paykit spec 4,
/// Paykit wire 3.1): its certificate allows public endpoints (plain `paykit_request`), and is
/// the app's in `doc` at `now`, listed and not expired or still within a renewal. Every check
/// of a record used ([`current`]) but its time limits.
pub(crate) fn record_speaks(
    doc: &IdentityDoc,
    app_id: &[u8; 16],
    record: &AppRecord,
    now: u64,
) -> std::result::Result<(), String> {
    let cert = record.cert();
    current_app(
        doc,
        app_id,
        cert,
        holds(cert.scopes(), &PaykitScope::Request),
        now,
        now,
    )
}

/// A rates-only Period Details message can be signed by a different payee app than
/// the destination. It must still count in the same payee identity (Paykit spec 8.2).
pub(crate) fn current_rate_source(
    doc: &IdentityDoc,
    details: &StoredMessage,
    now: u64,
) -> std::result::Result<(), String> {
    let cert = details.cert();
    current_app(
        doc,
        &details.message().from.app_id,
        cert,
        acts_as_payee(cert.scopes()),
        details.accepted_at().unwrap_or(now),
        now,
    )
}

fn current_app(
    doc: &IdentityDoc,
    app_id: &[u8; 16],
    cert: &AppCert,
    allowed: bool,
    at: u64,
    now: u64,
) -> std::result::Result<(), String> {
    if !allowed {
        return Err("Paykit spec 4: the certificate doesn't allow this destination".into());
    }
    let standing = doc.standing(app_id, &cert.hash());
    if standing == Standing::Listed && cert.expired_at(now) {
        return Err("Paykit spec 4: the sending app's listed certificate has expired".into());
    }
    if doc.listed_cert(app_id).is_none() || !standing.counts_at(at) {
        return Err(
            "Paykit spec 4: the sending app isn't current in the payee's identity.json".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use paykit_lib::{PaymentEndpointIdentifier, PaymentEndpointPayload};
    use pubky_dispatch_core::records::{IdentityBody, RemovedApp};
    use serde_json::json;

    use super::*;
    use crate::testkit::{object, Party, NOW};

    /// [`super::carries`] on the device clock at `now`, with no service time verified.
    fn carries(
        payee: &[u8; 32],
        destination: &Destination,
        carrier: &Carrier,
        request_hash: Option<&[u8; 32]>,
        now: u64,
    ) -> std::result::Result<(), String> {
        super::carries(
            payee,
            destination,
            carrier,
            request_hash,
            Clocks {
                device: now,
                service: None,
            },
        )
    }

    /// [`super::current`] on the device clock at `now`, with no service time verified.
    fn current(
        doc: &IdentityDoc,
        app_id: &[u8; 16],
        carrier: &Carrier,
        now: u64,
    ) -> std::result::Result<(), String> {
        super::current(
            doc,
            app_id,
            carrier,
            Clocks {
                device: now,
                service: None,
            },
        )
    }

    /// `party`'s record made at `updated_at`, signed with `expires_at`.
    fn timed_record(party: &Party, updated_at: u64, expires_at: Option<u64>) -> AppRecord {
        let mut body = party.record(&[]).body().clone();
        body.updated_at = updated_at;
        body.expires_at = expires_at;
        AppRecord::sign(&party.keys, body).unwrap()
    }

    #[test]
    fn test_destination_read_limits_tightened_only_by_a_sooner_limit() {
        let (_, bob) = parties();
        let kept = timed_record(&bob, NOW, Some(NOW + 3_600_000));
        let mut limits = None;
        // A later record with a later deadline brings nothing sooner: nothing is kept.
        let later = timed_record(&bob, NOW + 60_000, Some(NOW + 7_200_000));
        ReadLimits::tighten(&mut limits, &kept, &later);
        assert_eq!(limits, None);
        // A later record with a sooner deadline keeps that deadline and the kept record's
        // `updated_at`.
        let sooner = timed_record(&bob, NOW + 60_000, Some(NOW + 600_000));
        ReadLimits::tighten(&mut limits, &kept, &sooner);
        let expected = ReadLimits {
            expires_at: Some(NOW + 600_000),
            updated_at: NOW,
        };
        assert_eq!(limits, Some(expected));
        // An earlier record, as a conflict's fallback, keeps its `updated_at` and never
        // brings back a later deadline.
        let earlier = timed_record(&bob, NOW - 60_000, Some(NOW + 7_200_000));
        ReadLimits::tighten(&mut limits, &kept, &earlier);
        let expected = ReadLimits {
            updated_at: NOW - 60_000,
            ..expected
        };
        assert_eq!(limits, Some(expected));
        // A record without a deadline keeps the sooner one held.
        let open = timed_record(&bob, NOW + 120_000, None);
        ReadLimits::tighten(&mut limits, &kept, &open);
        assert_eq!(limits, Some(expected));
    }

    #[test]
    fn test_destination_record_speaks_whatever_its_time_never_under_a_certificate_refused() {
        let (_, bob) = parties();
        // Past its `expires_at` and its age limit, a record of the app listed with its
        // certificate may still speak for the payee: its time is judged apart.
        let past = timed_record(&bob, NOW - 3_600_000, Some(NOW - 60_000));
        let doc = bob.doc(&[&bob]);
        assert!(record_speaks(&doc, &bob.app_id(), &past, NOW).is_ok());
        let carrier = Carrier::Record(Box::new(past.clone()));
        assert!(current(&doc, &bob.app_id(), &carrier, NOW).is_err());
        // Not listed in the payee's identity.json.
        let refused = record_speaks(&bob.doc(&[]), &bob.app_id(), &past, NOW).unwrap_err();
        assert!(refused.contains("isn't current"), "{refused}");
        // A certificate without plain `paykit_request`.
        let contacts = Party::new("bob", "shop", &["paykit_contacts"]);
        let record = timed_record(&contacts, NOW, Some(NOW + 60_000));
        let doc = contacts.doc(&[&contacts]);
        let refused = record_speaks(&doc, &contacts.app_id(), &record, NOW).unwrap_err();
        assert!(refused.contains("doesn't allow"), "{refused}");
    }

    #[test]
    fn test_destination_read_limits_within_the_kept_record_only() {
        let (_, bob) = parties();
        let kept = timed_record(&bob, NOW, Some(NOW + 3_600_000));
        let sooner = ReadLimits {
            expires_at: Some(NOW + 600_000),
            updated_at: NOW - 60_000,
        };
        assert!(sooner.within(kept.body()));
        // A later deadline, a later `updated_at`, or none where the kept record signs one,
        // would loosen the kept record's own.
        for looser in [
            ReadLimits {
                expires_at: Some(NOW + 3_600_001),
                ..sooner
            },
            ReadLimits {
                updated_at: NOW + 1,
                ..sooner
            },
            ReadLimits {
                expires_at: None,
                ..sooner
            },
        ] {
            assert!(!looser.within(kept.body()), "{looser:?}");
        }
        // A kept record that signs no deadline takes limits without one.
        let open = timed_record(&bob, NOW, None);
        assert!(ReadLimits {
            expires_at: None,
            ..sooner
        }
        .within(open.body()));
    }

    #[test]
    fn test_destination_record_and_read_limits_judged_together() {
        let (_, bob) = parties();
        let dest = destination(
            &bob,
            "btc-bitcoin-p2wpkh",
            "bc1q",
            DestinationSource::Public,
        );
        let mut body = bob.record(&[]).body().clone();
        body.protocols.insert(
            "paykit".into(),
            object(json!({ "public_endpoints": { "btc-bitcoin-p2wpkh": "bc1q" } })),
        );
        body.expires_at = Some(NOW + 600_000);
        let record = Carrier::Record(Box::new(AppRecord::sign(&bob.keys, body).unwrap()));
        let limits = ReadLimits {
            expires_at: Some(NOW + 300_000),
            updated_at: NOW,
        };
        let judge = |device: u64, service: Option<u64>| {
            carries_under(
                &bob.id(),
                &dest,
                &record,
                Some(limits),
                None,
                None,
                Clocks { device, service },
            )
        };
        // The kept record is past only by the service's time, the limits by the device
        // clock: the earlier limit names the refusal, with no clock behind.
        let both = judge(NOW + 300_000, Some(NOW + 600_000)).unwrap_err();
        assert!(both.contains("a record read again"), "{both}");
        assert!(!both.contains("the device clock is behind"), "{both}");
        // The limits alone, before the kept record's own deadline.
        let read = judge(NOW + 300_000, None).unwrap_err();
        assert!(read.contains("a record read again"), "{read}");
        assert!(judge(NOW + 299_999, None).is_ok());
    }

    #[test]
    fn test_destination_read_limits_never_loosened_by_the_age_limit() {
        let clocks = |device: u64| Clocks {
            device,
            service: None,
        };
        let limits = ReadLimits {
            expires_at: Some(NOW + 600_000),
            updated_at: NOW,
        };
        // Within both limits, the age limit known or not.
        assert!(limits.check(Some(3_600), clocks(NOW + 599_999)).is_ok());
        assert!(limits.check(None, clocks(NOW + 599_999)).is_ok());
        // The signed deadline binds whatever the age limit: raised, or unknown.
        let past = limits
            .check(Some(86_400), clocks(NOW + 600_000))
            .unwrap_err();
        assert!(past.contains("its expires_at"), "{past}");
        assert!(limits.check(None, clocks(NOW + 600_000)).is_err());
        // A lowered age limit counts from the earliest `updated_at` kept.
        let aged = limits.check(Some(300), clocks(NOW + 300_000)).unwrap_err();
        assert!(aged.contains("record age limit"), "{aged}");
        assert!(limits.check(Some(300), clocks(NOW + 299_999)).is_ok());
    }

    #[test]
    fn test_destination_expiry_judged_by_the_later_clock() {
        let (alice, bob) = parties();
        let expires = NOW + 3_600_000;
        let list = bob.message(
            &alice,
            "paykit.private_payment_list",
            vec![],
            list_body(expires),
        );
        let dest = destination(&bob, "btc-bitcoin-p2wpkh", "bc1q", DestinationSource::List);
        let judge = |device: u64, service: Option<u64>| {
            super::carries(
                &bob.id(),
                &dest,
                &Carrier::Message(Box::new(list.clone())),
                None,
                Clocks { device, service },
            )
        };
        // A device clock behind a verified service time at the expiry: expired, and the
        // refusal says the device clock is behind.
        let behind = judge(expires - 1, Some(expires)).unwrap_err();
        assert!(behind.contains("the device clock is behind"), "{behind}");
        // A service time behind a device clock at the expiry: expired, by the device clock.
        let ahead = judge(expires, Some(expires - 1)).unwrap_err();
        assert!(!ahead.contains("the device clock is behind"), "{ahead}");
        // A millisecond before the expiry by both clocks, or by the device clock with no
        // service time verified: usable.
        assert_eq!(judge(expires - 1, Some(expires - 1)), Ok(()));
        assert_eq!(judge(expires - 1, None), Ok(()));
        assert!(judge(expires, None).is_err());
    }

    fn request_body() -> serde_json::Map<String, serde_json::Value> {
        object(json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": "order-1",
            "proposal_expires_at": null,
            "payment_endpoints": { "btc-lightning-bolt11": "lnbc1" }
        }))
    }

    fn list_body(expires_at: u64) -> serde_json::Map<String, serde_json::Value> {
        object(json!({
            "version": { "generation": 1, "counter": 7 },
            "expires_at": pubky_dispatch_core::time::rfc3339(expires_at),
            "payment_endpoints": { "btc-bitcoin-p2wpkh": { "payload": "bc1q", "single_use": true } }
        }))
    }

    fn destination(app: &Party, id: &str, payload: &str, source: DestinationSource) -> Destination {
        Destination::new(
            app.app_id(),
            &PaymentEndpointIdentifier::new(id).unwrap(),
            &PaymentEndpointPayload::new(payload).unwrap(),
            source,
            (source == DestinationSource::List)
                .then(|| paykit_lib::ListVersion::new(1, 7).unwrap()),
            source == DestinationSource::List,
        )
    }

    fn parties() -> (Party, Party) {
        (
            Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]),
            Party::new(
                "bob",
                "shop",
                &["paykit_request", "paykit_settlements", "paykit_contacts"],
            ),
        )
    }

    #[test]
    fn test_destination_request_carries_its_endpoint() {
        let (alice, bob) = parties();
        let request = bob.message(&alice, "paykit.payment_request", vec![], request_body());
        let dest = destination(
            &bob,
            "btc-lightning-bolt11",
            "lnbc1",
            DestinationSource::Request,
        );
        assert_eq!(
            carries(
                &bob.id(),
                &dest,
                &Carrier::Message(Box::new(request.clone())),
                Some(&request.hash()),
                NOW
            ),
            Ok(())
        );
    }

    #[test]
    fn test_destination_refuses_another_identity_app_payload_or_request() {
        let (alice, bob) = parties();
        let carol = Party::new(
            "carol",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let request = bob.message(&alice, "paykit.payment_request", vec![], request_body());
        let dest = destination(
            &bob,
            "btc-lightning-bolt11",
            "lnbc1",
            DestinationSource::Request,
        );
        assert!(carries(
            &carol.id(),
            &dest,
            &Carrier::Message(Box::new(request.clone())),
            None,
            NOW
        )
        .is_err());
        let other_app = destination(
            &carol,
            "btc-lightning-bolt11",
            "lnbc1",
            DestinationSource::Request,
        );
        assert!(carries(
            &bob.id(),
            &other_app,
            &Carrier::Message(Box::new(request.clone())),
            None,
            NOW
        )
        .is_err());
        let other_payload = destination(
            &bob,
            "btc-lightning-bolt11",
            "lnbc2",
            DestinationSource::Request,
        );
        assert!(carries(
            &bob.id(),
            &other_payload,
            &Carrier::Message(Box::new(request.clone())),
            None,
            NOW
        )
        .is_err());
        assert!(carries(
            &bob.id(),
            &dest,
            &Carrier::Message(Box::new(request.clone())),
            Some(&[9; 32]),
            NOW
        )
        .is_err());
    }

    #[test]
    fn test_destination_list_used_until_it_expires() {
        let (alice, bob) = parties();
        let list = bob.message(
            &alice,
            "paykit.private_payment_list",
            vec![],
            list_body(NOW + 3_600_000),
        );
        let dest = destination(&bob, "btc-bitcoin-p2wpkh", "bc1q", DestinationSource::List);
        assert_eq!(
            carries(
                &bob.id(),
                &dest,
                &Carrier::Message(Box::new(list.clone())),
                None,
                NOW
            ),
            Ok(())
        );
        assert!(carries(
            &bob.id(),
            &dest,
            &Carrier::Message(Box::new(list.clone())),
            None,
            NOW + 3_600_000
        )
        .is_err());
        let mut other_version = dest.clone();
        other_version.list_version = Some(paykit_lib::ListVersion::new(1, 8).unwrap());
        assert!(carries(
            &bob.id(),
            &other_version,
            &Carrier::Message(Box::new(list.clone())),
            None,
            NOW
        )
        .is_err());
    }

    #[test]
    fn test_destination_sending_app_current_with_request() {
        let (alice, bob) = parties();
        let request = bob.message(&alice, "paykit.payment_request", vec![], request_body());
        let dest = destination(
            &bob,
            "btc-lightning-bolt11",
            "lnbc1",
            DestinationSource::Request,
        );
        assert_eq!(
            current(
                &bob.doc(&[&bob]),
                &dest.app_id,
                &Carrier::Message(Box::new(request.clone())),
                NOW
            ),
            Ok(())
        );
        // Not listed.
        assert!(current(
            &bob.doc(&[]),
            &dest.app_id,
            &Carrier::Message(Box::new(request.clone())),
            NOW
        )
        .is_err());
    }

    #[test]
    fn test_destination_public_record_requires_plain_request_scope() {
        let (alice, plain) = parties();
        let labelled = Party::new(
            "bob",
            "hosted",
            &[
                "paykit_request:shop1",
                "paykit_settlements",
                "paykit_contacts",
            ],
        );
        for (app, allowed) in [(&plain, true), (&labelled, false)] {
            let carrier = Carrier::Record(Box::new(app.record(&["paykit.payment_request"])));
            assert_eq!(
                current(&app.doc(&[app]), &app.app_id(), &carrier, NOW).is_ok(),
                allowed
            );
        }
        let mut body = request_body();
        body.insert("label".into(), json!("shop1"));
        let request = labelled.message(&alice, "paykit.payment_request", vec![], body);
        assert_eq!(
            current(
                &labelled.doc(&[&labelled]),
                &labelled.app_id(),
                &Carrier::Message(Box::new(request)),
                NOW
            ),
            Ok(())
        );
    }

    #[test]
    fn test_destination_only_a_plain_publisher_can_supply_a_stored_list() {
        let (payer, publisher) = parties();
        let shop = Party::new(
            "bob",
            "hosted",
            &[
                "paykit_request:shop1",
                "paykit_settlements",
                "paykit_contacts",
            ],
        );
        for empty in [false, true] {
            let mut body = list_body(NOW + 60_000);
            if empty {
                body.insert("payment_endpoints".into(), json!({}));
            }
            assert!(shop
                .try_message(&payer, "paykit.private_payment_list", vec![], body.clone())
                .is_err());
            let list = publisher.message(&payer, "paykit.private_payment_list", vec![], body);
            current(
                &publisher.doc(&[&publisher]),
                &publisher.app_id(),
                &Carrier::Message(Box::new(list)),
                NOW,
            )
            .unwrap();
        }
    }

    /// Bob's app holding `scope` as a later signer may issue it: without the scopes it
    /// requires, beside scopes nothing reads, and with every permission (Paykit wire 3.1).
    fn later(scope: &str) -> Party {
        Party::with_permissions(
            "bob",
            "shop",
            &[scope, "paykit_future", "paykit_ext:cap", "paykit_prune"],
            &pubky_dispatch_core::scopes::Permission::ALL,
        )
    }

    #[test]
    fn test_destination_certificate_needs_the_request_scope_alone() {
        let short = Party::with_permissions("bob", "shop", &["paykit_request"], &[]);
        for app in [&later("paykit_request"), &short] {
            let carrier = Carrier::Record(Box::new(app.record(&["paykit.payment_request"])));
            assert_eq!(
                current(&app.doc(&[app]), &app.app_id(), &carrier, NOW),
                Ok(())
            );
        }
        let other = later("paykit_contacts");
        let carrier = Carrier::Record(Box::new(other.record(&["paykit.payment_request"])));
        assert!(current(&other.doc(&[&other]), &other.app_id(), &carrier, NOW).is_err());
    }

    #[test]
    fn test_destination_stored_copy_needs_the_senders_scope_alone() {
        let (payer, _) = parties();
        for (kind, body) in [
            ("paykit.payment_request", request_body()),
            ("paykit.private_payment_list", list_body(NOW + 60_000)),
        ] {
            let seller = later("paykit_request");
            let stored = seller.message(&payer, kind, vec![], body.clone());
            let carrier = Carrier::Message(Box::new(stored));
            current(&seller.doc(&[&seller]), &seller.app_id(), &carrier, NOW)
                .unwrap_or_else(|e| panic!("{kind}: {e}"));
            // No copy of one from an app without it is kept, so none is ever used.
            assert!(later("paykit_contacts")
                .try_message(&payer, kind, vec![], body)
                .is_err());
        }
    }

    #[test]
    fn test_destination_public_endpoints_only_from_paykit_request() {
        // A labelled selling app publishes no public endpoints (Paykit spec 3.4, 4): its
        // record carries none a payer takes, while its request under its label does.
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let shop = Party::new(
            "bob",
            "shop1",
            &[
                "paykit_request:shop1",
                "paykit_settlements",
                "paykit_contacts",
            ],
        );
        let carrier = Carrier::Record(Box::new(shop.record(&["paykit.payment_request"])));
        let doc = shop.doc(&[&shop]);
        assert!(current(&doc, &shop.app_id(), &carrier, NOW).is_err());
        let mut body = request_body();
        body.insert("label".into(), serde_json::json!("shop1"));
        let request = shop.message(&alice, "paykit.payment_request", vec![], body);
        let carrier = Carrier::Message(Box::new(request));
        assert_eq!(current(&doc, &shop.app_id(), &carrier, NOW), Ok(()));
    }

    #[test]
    fn test_destination_removed_app_and_payer_app_refused() {
        let (alice, bob) = parties();
        let request = bob.message(&alice, "paykit.payment_request", vec![], request_body());
        let dest = destination(
            &bob,
            "btc-lightning-bolt11",
            "lnbc1",
            DestinationSource::Request,
        );
        let listed = bob.doc(&[&bob]);
        let mut body: IdentityBody = listed.body().clone();
        body.version += 1;
        body.apps.clear();
        body.removed.push(RemovedApp {
            app_id: bob.app_id(),
            distrust_from: NOW - 1,
        });
        let removed = IdentityDoc::sign(&bob.key, body).unwrap();
        assert!(current(
            &removed,
            &dest.app_id,
            &Carrier::Message(Box::new(request.clone())),
            NOW
        )
        .is_err());
        // A request from an app without `paykit_request` carries no destination: the reader refuses
        // to store it at all (Paykit wire 5.2, the sender's side of check 8).
        let payer_app = Party::new("bob", "wallet", &["paykit_pay", "paykit_contacts"]);
        assert!(payer_app
            .try_message(&alice, "paykit.payment_request", vec![], request_body())
            .is_err());
    }
}
