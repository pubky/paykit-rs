//! What a call asks of a payee: their `identity.json` from their Homeserver, the copy at their
//! Dispatch and their app records (Paykit spec 4, 7.2, 14; Dispatch spec 4.3).
//!
//! The Homeserver's `identity.json` is asked for first, as it names the rest: then the Dispatch
//! it names and the records of its apps, all at once. A copy or a look-up already there is used
//! instead, so two calls for one payee share one.
//!
//! A host that runs the call in turns ([`Paykit::payee_turn`]) makes these requests while the
//! wallet is free for its other calls. A turn that lacks one stops before it has written
//! anything, and the next one runs the call again from the start, on what the wallet holds
//! then: whatever was looked up is judged there, never carried over. From an attempt's first
//! write on the call doesn't stop any more ([`Paykit::end_look_up`]). Outside such turns the
//! same requests are made with the wallet held.
//!
//! A look-up asks for each of them once, and for the record of an app, or the Dispatch's copy,
//! once more under a newer `identity.json`. A call looks up once more at most: where what it
//! had aged before it could be used, and an automatic payment also after a failure (Dispatch
//! spec 4.3, "No silent fallback"). So its turns end.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use futures_util::future::{join, join_all, maybe_done, select, FutureExt};
use paykit_lib::bodies::RequestDestination;
use paykit_lib::derive::natural_key;
use paykit_lib::periods::PeriodRef;
use pubky_dispatch_client::app::{
    DispatchAnswer, HomeserverCopy, Initiator, PeerAnswer, PeerAsk, PeerIdentity,
};
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::records::app_record_path;

use crate::activity::ActivityTarget;
use crate::app_records::{PublicRead, RecordReads};
use crate::destination::{not_taken, Carrier, Confirmation, Need, IDENTITY_GRACE_MS};
use crate::error::{PaykitError, Refusal, Result};
use crate::heap::on_heap;
use crate::pay::{stops_resume, PayOptions, PaymentMode};
use crate::paykit::Paykit;
use crate::periods::needs_period_destination;
use crate::requests::{request_of, RequestRef};
use crate::timer::Timer;

/// The payees' look-ups of one loaded [`Paykit`].
#[derive(Default)]
pub(crate) struct Payees {
    /// The Dispatch look-ups whose answers weren't taken yet, oldest first: one that comes
    /// before money moves is still used (Paykit spec 4), also where a later look-up of the
    /// same payee still runs. Each goes once its request ends.
    running: Vec<Running>,
    /// The turn of a call under way, until the call is about to write.
    turn: Option<Turn>,
    /// What a payment that runs in no turn asked its payee before it judged a waiting message
    /// ([`Paykit::judges_first`]), so that it doesn't ask again before it writes.
    judging: Option<JudgingState>,
    /// Marks the look-ups that belong to this value.
    load: Arc<()>,
}

struct JudgingState {
    /// Dead once the payment is over.
    mark: Weak<()>,
    payee: [u8; 32],
    asked: Asked,
    judged: Judged,
}

/// How far a payment the user starts has judged the payee's waiting messages
/// ([`Paykit::judges_first`]).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Judged {
    #[default]
    Not,
    /// With no look-up of the payee, as the payment made none.
    WithoutLookUp,
    /// After its look-up of the payee, whether or not that brought an answer.
    AfterLookUp,
}

/// A payment that first judges a waiting message of its payee: while it lives, what was asked
/// of the payee for that counts for the payment too, until it is about to write.
pub(crate) struct Judging(#[allow(dead_code)] Arc<()>);

struct Running {
    payee: [u8; 32],
    ask: PeerAsk,
    /// When it began, app clock.
    began_ms: u64,
    /// Whether the host is to get it ([`Paykit::take_look_ups`]).
    due: bool,
    /// The delivery operation of the call that last went by it.
    used_in: Option<u64>,
    /// The mark of its [`DispatchLookUp`]s: dead once nobody makes the request any more.
    open: Weak<()>,
}

/// A look-up of a payee's Dispatch, for whoever makes its request ([`Paykit::take_look_ups`]).
/// Dropping it, as a task that is cancelled or panics does, leaves the look-up to nobody: past
/// its grace the next call that needs the payee asks anew.
#[must_use = "an answer that comes late may stop a payment"]
pub struct DispatchLookUp {
    ask: PeerAsk,
    _open: Arc<()>,
}

impl DispatchLookUp {
    /// Make the request, without the wallet. [`Paykit::look_up_answered`] takes the answer.
    pub async fn ask(&self) {
        self.ask.clone().ask().await;
    }
}

pub(crate) struct Turn {
    /// Dead once the turn's future is dropped.
    mark: Weak<()>,
    look_up: PayeeLookUp,
    /// What the turn lacks.
    lacks: Option<(Wanted, Asks)>,
}

/// What a call has asked of its payee so far, for its next turn ([`Paykit::payee_turn`]). It
/// starts empty. It counts only for the loaded [`Paykit`] it comes from: another, such as the
/// same app closed or restored meanwhile, begins the look-up anew.
#[derive(Default)]
pub struct PayeeLookUp {
    load: Weak<()>,
    asked: BTreeMap<[u8; 32], Asked>,
    /// What the last turn lacked.
    wanted: Option<Wanted>,
    /// How far the turns judged the payee's waiting messages.
    judged: Judged,
}

/// What a turn of a call came to ([`Paykit::payee_turn`]).
#[must_use = "the call has done nothing yet while it asks"]
pub enum PayeeTurn<T> {
    /// Make these requests without the wallet, then run the call again with what they brought.
    Ask(PayeeAsk),
    /// The call's own answer.
    Done(T),
}

/// Requests to a payee's servers that a call needs before it goes on. Dropping it, as a host
/// that stops waiting does, ends the call with nothing written.
#[must_use = "the call has done nothing yet"]
pub struct PayeeAsk {
    look_up: PayeeLookUp,
    asks: Asks,
    timer: Arc<dyn Timer>,
}

impl PayeeAsk {
    /// Make the requests: at the same time where none depends on another. A payment the user
    /// started waits for the payee's Dispatch at most the grace of Paykit spec 7.2, an
    /// automatic one until it answers.
    pub async fn ask(self) -> PayeeLookUp {
        let Self {
            mut look_up,
            asks,
            timer,
        } = self;
        let came = asks.make(timer.as_ref()).await;
        if let Some(wanted) = &look_up.wanted {
            look_up.asked.entry(wanted.payee).or_default().came(came);
        }
        look_up
    }
}

/// What a call needs of a payee.
#[derive(Clone, Copy)]
pub(crate) struct Wanted {
    pub(crate) payee: [u8; 32],
    pub(crate) need: Need,
    pub(crate) by: Initiator,
    pub(crate) records: Records,
}

/// The app records a call needs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Records {
    None,
    /// Those of every current app.
    All,
    Of([u8; 16]),
}

impl Records {
    pub(crate) fn of(app: Option<[u8; 16]>) -> Self {
        app.map_or(Self::All, Self::Of)
    }

    /// Whether a read of these has all that `wanted` needs.
    pub(crate) fn cover(self, wanted: Self) -> bool {
        self == Self::All || self == wanted
    }
}

/// What a call asked one payee for.
#[derive(Default)]
pub(crate) struct Asked {
    homeserver: Homeserver,
    /// Whether the Homeserver's answer was a copy.
    read: bool,
    /// How often this look-up waited for the payee's Dispatch.
    waits: usize,
    /// The records this look-up asked for, once for each time.
    asked_records: Vec<Records>,
    records: Vec<RecordReads>,
    /// Whether this is the look-up after a failed one.
    repeated: bool,
    /// The copy as the look-up last had it, of any age.
    pub(crate) last: Option<PeerIdentity>,
}

#[derive(Default)]
enum Homeserver {
    #[default]
    NotAsked,
    /// The answer to this came. It stays until the client took it, so each further step of the
    /// look-up meets it again, and none goes by the copy held instead.
    Came(PeerAsk),
    Taken,
}

impl Asked {
    fn came(&mut self, came: Came) {
        match came {
            Came::Homeserver(ask) => self.homeserver = Homeserver::Came(ask),
            Came::Rest { waited, records } => {
                self.waits += usize::from(waited);
                self.asked_records
                    .extend(records.iter().map(|read| read.of));
                self.records.extend(records);
            }
        }
    }

    /// Look up once more if this call may: any call whose look-up so far asked for nothing
    /// itself, or brought a copy that aged before its turn, and an automatic payment also
    /// after a failure.
    pub(crate) fn repeat(&mut self, by: Initiator) -> bool {
        let failed = !self.read && !matches!(self.homeserver, Homeserver::NotAsked);
        if self.repeated || (by == Initiator::User && failed) {
            return false;
        }
        self.anew();
        true
    }

    fn anew(&mut self) {
        self.repeated = true;
        self.read = false;
        self.homeserver = Homeserver::NotAsked;
        self.waits = 0;
        self.asked_records.clear();
    }

    /// The records read so far turned out not to count: the call may only read them again.
    pub(crate) fn discard_records(&mut self) {
        self.records.clear();
    }
}

/// The requests a look-up needs next.
enum Asks {
    Homeserver(PeerAsk),
    Rest {
        /// The copy at the Dispatch.
        dispatch: Option<DispatchLookUp>,
        /// How long to wait for it, unless the records take longer. `None`: until it answers.
        grace_ms: Option<u64>,
        records: Option<Box<RecordAsks>>,
    },
}

/// The reads of the app records `of`, by app, under the copy `observed`.
struct RecordAsks {
    of: Records,
    observed: PublicRead,
    asks: Vec<([u8; 16], PeerAsk)>,
}

/// What [`Asks`] brought. A Dispatch's answer isn't in it: it is taken from
/// [`Payees::running`], also when it comes after the wait.
enum Came {
    /// This one was answered.
    Homeserver(PeerAsk),
    Rest {
        waited: bool,
        records: Option<RecordReads>,
    },
}

impl Asks {
    async fn make(self, timer: &dyn Timer) -> Came {
        match self {
            Self::Homeserver(ask) => {
                ask.clone().ask().await;
                Came::Homeserver(ask)
            }
            Self::Rest {
                dispatch,
                grace_ms,
                records,
            } => {
                let (under, asks) = match records.map(|records| *records) {
                    Some(RecordAsks { of, observed, asks }) => (Some((of, observed)), asks),
                    None => (None, Vec::new()),
                };
                let (apps, asks): (Vec<_>, Vec<_>) = asks.into_iter().unzip();
                let reads = join_all(asks.into_iter().map(PeerAsk::ask));
                let mut reads = Box::pin(maybe_done(reads));
                let waited = dispatch.is_some();
                if let Some(ask) = dispatch {
                    let grace: BoxFuture<'static, ()> = match grace_ms {
                        Some(ms) => timer.sleep(ms),
                        None => Box::pin(std::future::pending()),
                    };
                    // The grace runs beside the records, and the Dispatch's copy until both
                    // end (Dispatch spec 4.3, "No added latency"). The copy is polled first: a
                    // record counts under the answer only if it was read no earlier
                    // (`PublicRead::current`).
                    select(Box::pin(ask.ask()), join(&mut reads, grace)).await;
                }
                (&mut reads).await;
                let reads = reads.as_mut().take_output().unwrap_or_default();
                let records =
                    under.map(|(of, observed)| RecordReads::new(of, observed, apps, &reads));
                Came::Rest { waited, records }
            }
        }
    }
}

/// Where a look-up stands.
enum Next {
    Ask(Asks),
    Found(Box<Payee>),
    /// Its servers were asked, and gave no copy as fresh as the call needs.
    Unread,
}

/// A payee's `identity.json` with the app records asked for with it.
pub(crate) type Payee = (PeerIdentity, Option<RecordReads>);

impl Paykit {
    /// Run `call`, which may need something of a payee, for a host that keeps the wallet free
    /// while a payee's servers are asked: a preview, a payment, a read of public endpoints or
    /// a proposal of an Allowance.
    ///
    /// The host starts with an empty look-up and goes on until the turn is
    /// [`PayeeTurn::Done`]. `call` runs anew in every turn, so it must be the same call each
    /// time. No turn but the last writes anything of it, though one may read the feed first, as
    /// [`Paykit::receive`] does ([`Paykit::pay_request`]). A host that calls the wallet's
    /// methods without this has the same requests made while the wallet is held.
    ///
    /// ```no_run
    /// #![recursion_limit = "256"]
    ///
    /// use paykit_sdk::{Paykit, PayOptions, PayResult, PayeeLookUp, PayeeTurn, RequestRef};
    /// use tokio::sync::Mutex;
    ///
    /// async fn pay(wallet: &Mutex<Paykit>, request: RequestRef, options: PayOptions) -> PayResult {
    ///     let mut look_up = PayeeLookUp::default();
    ///     loop {
    ///         let options = options.clone();
    ///         let turn = wallet
    ///             .lock()
    ///             .await
    ///             .payee_turn(look_up, move |app| {
    ///                 Box::pin(async move { app.pay_request(&request, options).await })
    ///             })
    ///             .await;
    ///         look_up = match turn {
    ///             // Without the wallet: a payee that can't be reached takes seconds.
    ///             PayeeTurn::Ask(ask) => ask.ask().await,
    ///             PayeeTurn::Done(paid) => return paid,
    ///         };
    ///     }
    /// }
    /// ```
    pub async fn payee_turn<T, F>(&mut self, mut look_up: PayeeLookUp, call: F) -> PayeeTurn<T>
    where
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, T>,
    {
        if !std::ptr::eq(look_up.load.as_ptr(), Arc::as_ptr(&self.payees.load)) {
            look_up = PayeeLookUp {
                load: Arc::downgrade(&self.payees.load),
                ..PayeeLookUp::default()
            };
        }
        // The answers may name more to ask. An error is the call's to meet, and so is the app's
        // removal: a removed app takes no answer and asks nobody (Dispatch spec 12.2).
        let wanted = look_up.wanted.take();
        if let Some(wanted) = wanted.filter(|_| !self.app_removed()) {
            let mut asked = look_up.asked.remove(&wanted.payee).unwrap_or_default();
            let next = Box::pin(self.next_ask(&wanted, &mut asked)).await;
            look_up.asked.insert(wanted.payee, asked);
            if let Ok(Ok(Next::Ask(asks))) = next {
                return PayeeTurn::Ask(self.payee_ask(look_up, wanted, asks));
            }
        }
        let mark = Arc::new(());
        self.payees.turn = Some(Turn {
            mark: Arc::downgrade(&mark),
            look_up,
            lacks: None,
        });
        let told = call(self).await;
        match self.payees.turn.take() {
            Some(Turn {
                look_up,
                lacks: Some((wanted, asks)),
                ..
            }) => PayeeTurn::Ask(self.payee_ask(look_up, wanted, asks)),
            _ => PayeeTurn::Done(told),
        }
    }

    fn payee_ask(&self, mut look_up: PayeeLookUp, wanted: Wanted, asks: Asks) -> PayeeAsk {
        look_up.wanted = Some(wanted);
        PayeeAsk {
            look_up,
            asks,
            timer: Arc::clone(&self.timer),
        }
    }

    /// The turn under way, while its call may still stop to ask.
    pub(crate) fn payee_turn_open(&mut self) -> Option<&mut Turn> {
        let turn = self.payees.turn.as_mut()?;
        (turn.mark.strong_count() > 0).then_some(turn)
    }

    /// The call is about to write: from here on it runs to its end in this turn, and is never
    /// run again.
    ///
    /// # Errors
    ///
    /// When the turn lacks something of the payee, whatever the call made of that.
    pub(crate) fn end_look_up(&mut self) -> Result<()> {
        if self
            .payee_turn_open()
            .is_some_and(|turn| turn.lacks.is_some())
        {
            return Err(asked_between_turns());
        }
        (self.payees.turn, self.payees.judging) = (None, None);
        Ok(())
    }

    /// Look up what a payment to `payee` with `options` seems to need of them, before the
    /// call's own requests to the user's Dispatch, so that a turn that stops for it leaves
    /// none of those to be made again. `own_endpoints` says that the payee's message names
    /// the endpoints. Only a hint: the call judges and asks where it needs the payee, and
    /// nothing is done outside a turn that may stop.
    pub(crate) async fn look_ahead_payment(
        &mut self,
        payee: &[u8; 32],
        own_endpoints: bool,
        destination: Option<&RequestDestination>,
        options: &PayOptions,
        by: Initiator,
    ) -> Result<()> {
        if self.payee_turn_open().is_none() {
            return Ok(());
        }
        let look_up = self
            .payment_look_up(payee, own_endpoints, destination, options, by)
            .await?;
        if let Some((wanted, confirmed)) = look_up {
            let _ = self.payee_identity_with(wanted, confirmed).await?;
        }
        Ok(())
    }

    /// Whether a payment the user starts first has [`Paykit::judge_before_payment`] judge a
    /// waiting message of `payee`, which may cancel what is paid or replace the list it is
    /// paid from, and is then planned anew (Paykit spec 8.1, "Messages not judged yet"). The
    /// payee is then looked up here as the payment does anyway, so that the judging can go by
    /// the answer. With nothing of theirs waiting, no request is made.
    ///
    /// A payment judges once. It judges a second time, the last, where the first had no look-up
    /// to go by and what it read, such as the payee's first list, has the payment make one.
    pub(crate) async fn judges_first(
        &mut self,
        payee: &[u8; 32],
        own_endpoints: bool,
        destination: Option<&RequestDestination>,
        options: &PayOptions,
    ) -> Result<Option<Judging>> {
        if !self.may_judge(payee).await? {
            return Ok(None);
        }
        let look_up = self
            .payment_look_up(payee, own_endpoints, destination, options, Initiator::User)
            .await?;
        self.judges_after(payee, look_up).await
    }

    /// [`Paykit::judges_first`] for an attempt of the user's to `payee` that waits before its
    /// handoff: its look-up is the one the checks before the handoff make of `carrier`.
    pub(crate) async fn judges_before_handoff(
        &mut self,
        payee: &[u8; 32],
        carrier: &Carrier,
        confirmed: Option<Confirmation>,
    ) -> Result<Option<Judging>> {
        if !self.may_judge(payee).await? {
            return Ok(None);
        }
        let wanted = Wanted {
            payee: *payee,
            need: Need::of(carrier),
            by: Initiator::User,
            records: Records::None,
        };
        self.judges_after(payee, Some((wanted, confirmed))).await
    }

    /// Whether a message of `payee` waits that the payment under way hasn't judged after its
    /// look-up of them.
    async fn may_judge(&mut self, payee: &[u8; 32]) -> Result<bool> {
        Ok(self.judged(payee) != Judged::AfterLookUp
            && self.has_message_holding_payments(payee).await?)
    }

    /// Make the payment's `look_up` of `payee`, if it makes one, for the judging to go by.
    /// `None` when the payment judged as much already.
    async fn judges_after(
        &mut self,
        payee: &[u8; 32],
        look_up: Option<(Wanted, Option<Confirmation>)>,
    ) -> Result<Option<Judging>> {
        let earlier = self.judged(payee);
        let mark = match self
            .judging(payee)
            .and_then(|judging| judging.mark.upgrade())
        {
            Some(mark) => mark,
            None => {
                let mark = Arc::new(());
                self.payees.judging = Some(JudgingState {
                    mark: Arc::downgrade(&mark),
                    payee: *payee,
                    asked: Asked::default(),
                    judged: Judged::Not,
                });
                mark
            }
        };
        let (now, copy) = match look_up {
            Some((wanted, confirmed)) => {
                let copy = self.payee_identity_with(wanted, confirmed).await?;
                (Judged::AfterLookUp, copy.map(drop))
            }
            None => (Judged::WithoutLookUp, Ok(())),
        };
        if now == earlier {
            return Ok(None);
        }
        self.note_judged(payee, now);
        // With no copy to go by, a second judging finds what the first did: it reads nothing.
        if earlier != Judged::Not && matches!(copy, Err(Refusal::IdentityUnavailable(_))) {
            return Ok(None);
        }
        Ok(Some(Judging(mark)))
    }

    /// Judge what waits on the feed or in local storage, as a [`Paykit::receive`] that doesn't
    /// wait, before a payment the user starts is planned (Paykit spec 8.1, "Messages not judged
    /// yet"). The host gets the summary with its next receive. A read that fails holds the
    /// payment back no more than the message did, unless it stops the wallet.
    pub(crate) async fn judge_before_payment(&mut self) -> Result<()> {
        // The read is no part of the turn: nothing in it may stop to ask.
        let (turn, judging) = (self.payees.turn.take(), self.payees.judging.take());
        // Nor is what it writes a write of the payment, which the host can still end after it.
        let reads = self.reads_apart();
        let read = on_heap(|| self.receive_for_payment()).await;
        self.reading = reads;
        (self.payees.turn, self.payees.judging) = (turn, judging);
        match read {
            Err(error) if stops_resume(&error) => Err(error),
            _ => Ok(()),
        }
    }

    /// The look-up of `payee` a payment with `options` makes, and the user's confirmation it
    /// goes by. `None` when it makes none.
    async fn payment_look_up(
        &self,
        payee: &[u8; 32],
        own_endpoints: bool,
        destination: Option<&RequestDestination>,
        options: &PayOptions,
        by: Initiator,
    ) -> Result<Option<(Wanted, Option<Confirmation>)>> {
        let app = match destination {
            Some(RequestDestination::RequiredApp(app)) => Some(*app),
            _ => options.list_app,
        };
        let public = matches!(options.mode, PaymentMode::Public(_)) && !own_endpoints;
        let (need, records) = if public {
            (Need::DispatchCopy, Records::of(app))
        } else {
            (Need::FreshCopy, Records::None)
        };
        if !public && !own_endpoints && !self.holds_a_list_of(payee).await? {
            return Ok(None);
        }
        let wanted = Wanted {
            payee: *payee,
            need,
            by,
            records,
        };
        let confirmed = options.unconfirmed_identity_confirmed;
        Ok(Some((wanted, confirmed.map(Confirmation::any))))
    }

    /// Look up what the payment of `request`, of its Billing Period `period`, or without a
    /// request may need of `payee`, for a call that makes requests of its own to the user's
    /// Dispatch before it pays, so that they are made once ([`Paykit::payee_turn`]). It
    /// refuses only a removed app: the payment judges everything else itself, a period of a
    /// one-time request included, and asks for what it lacks.
    ///
    /// # Errors
    ///
    /// [`Refusal::AppRemoved`]; a failure of the store or of a read. In a turn that has to ask
    /// first also an error that means only that: the call returns it at once, and nobody sees
    /// it.
    pub async fn look_payee_up(
        &mut self,
        payee: &[u8; 32],
        request: Option<&RequestRef>,
        period: Option<&PeriodRef>,
        options: &PayOptions,
    ) -> Result<()> {
        self.refuse_removed()?;
        let mut own_endpoints = false;
        let mut destination = None;
        if let Some(request) = request {
            let key = natural_key::request_record(&request.payee, &request.request_hash);
            let record = self.activity(&ActivityTarget::payer(key)).await?;
            let Some((_, body)) = record.as_ref().and_then(request_of) else {
                return Ok(());
            };
            if period.is_some() && !body.is_recurring() {
                return Ok(());
            }
            own_endpoints = matches!(body.destination, RequestDestination::Endpoints(_))
                || match period {
                    Some(period) => needs_period_destination(body, *period)?,
                    None => false,
                };
            destination = Some(body.destination.clone());
        }
        let destination = destination.as_ref();
        self.look_ahead_payment(payee, own_endpoints, destination, options, Initiator::User)
            .await
    }

    /// [`Paykit::payee_identity_anew`] ahead of the call's own requests, as
    /// [`Paykit::look_ahead_payment`] does.
    pub(crate) async fn look_ahead_anew(&mut self, payee: &[u8; 32]) -> Result<()> {
        if self.payee_turn_open().is_some() {
            let _ = self.payee_identity_anew(payee).await?;
        }
        Ok(())
    }

    /// The payee's `identity.json` looked up for this call, whatever the copy held: the newest
    /// one its servers gave, or the one held when they gave none.
    pub(crate) async fn payee_identity_anew(
        &mut self,
        payee: &[u8; 32],
    ) -> Result<std::result::Result<PeerIdentity, Refusal>> {
        let wanted = Wanted {
            payee: *payee,
            need: Need::DispatchCopy,
            by: Initiator::Automatic,
            records: Records::None,
        };
        let mut asked = self.take_asked(payee);
        if !asked.repeated {
            asked.anew();
        }
        let found = self.look_up(&wanted, &mut asked).await;
        let last = asked.last.clone();
        self.keep_asked(payee, asked);
        Ok(match found? {
            Ok(Some((identity, _))) => Ok(identity),
            Ok(None) => last.ok_or_else(unread),
            Err(refusal) => Err(refusal),
        })
    }

    /// What the call asked `payee` for in its turns, or, in none, before it judged a waiting
    /// message of theirs; else nothing.
    pub(crate) fn take_asked(&mut self, payee: &[u8; 32]) -> Asked {
        if let Some(turn) = self.payee_turn_open() {
            return turn.look_up.asked.remove(payee).unwrap_or_default();
        }
        self.asked_to_judge(payee)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    pub(crate) fn keep_asked(&mut self, payee: &[u8; 32], asked: Asked) {
        if let Some(turn) = self.payee_turn_open() {
            turn.look_up.asked.insert(*payee, asked);
        } else if let Some(kept) = self.asked_to_judge(payee) {
            *kept = asked;
        }
    }

    fn asked_to_judge(&mut self, payee: &[u8; 32]) -> Option<&mut Asked> {
        self.judging(payee).map(|judging| &mut judging.asked)
    }

    /// The payment to `payee` under way that judged, or judges, their waiting messages.
    fn judging(&mut self, payee: &[u8; 32]) -> Option<&mut JudgingState> {
        let judging = self.payees.judging.as_mut()?;
        (judging.mark.strong_count() > 0 && judging.payee == *payee).then_some(judging)
    }

    /// How far the payment to `payee` under way judged their waiting messages: in its turns, or
    /// in the one call it is.
    fn judged(&mut self, payee: &[u8; 32]) -> Judged {
        match self.payee_turn_open() {
            Some(turn) => turn.look_up.judged,
            None => self
                .judging(payee)
                .map(|judging| judging.judged)
                .unwrap_or_default(),
        }
    }

    fn note_judged(&mut self, payee: &[u8; 32], judged: Judged) {
        if let Some(turn) = self.payee_turn_open() {
            turn.look_up.judged = judged;
        } else if let Some(judging) = self.judging(payee) {
            judging.judged = judged;
        }
    }

    /// Look `wanted` up, on from what `asked` has: what is held, or what the payee's servers
    /// give now. In a turn that may stop, nothing is asked: the turn notes what it lacks and
    /// the call ends with an error, which nobody sees. `None` when they gave no copy fresh
    /// enough.
    pub(crate) async fn look_up(
        &mut self,
        wanted: &Wanted,
        asked: &mut Asked,
    ) -> Result<std::result::Result<Option<Payee>, Refusal>> {
        loop {
            match Box::pin(self.next_ask(wanted, asked)).await? {
                Err(refusal) => return Ok(Err(refusal)),
                Ok(Next::Unread) => return Ok(Ok(None)),
                Ok(Next::Found(found)) => return Ok(Ok(Some(*found))),
                Ok(Next::Ask(asks)) => {
                    if let Some(turn) = self.payee_turn_open() {
                        turn.lacks.get_or_insert((*wanted, asks));
                        return Err(asked_between_turns());
                    }
                    let timer = Arc::clone(&self.timer);
                    asked.came(asks.make(timer.as_ref()).await);
                }
            }
        }
    }

    /// Take what came, and say what `wanted` still needs. It makes no request.
    async fn next_ask(
        &mut self,
        wanted: &Wanted,
        asked: &mut Asked,
    ) -> Result<std::result::Result<Next, Refusal>> {
        let payee = &wanted.payee;
        // An answer already received counts also when the copy it was asked under has aged
        // since: its signed document still sets the floor.
        if let Err(refusal) = self.take_kept_lookup(payee).await? {
            return Ok(Err(refusal));
        }
        let call = self.protocol.delivery.current();
        // One this call waited for in an earlier turn is still its own.
        if matches!(asked.homeserver, Homeserver::NotAsked) && asked.waits == 0 {
            let now = self.now();
            self.payees.let_go(payee, now, call);
        }
        let came = match &asked.homeserver {
            Homeserver::Came(ask) => ask.answered(),
            Homeserver::NotAsked | Homeserver::Taken => None,
        };
        let lookup = match came {
            Some(answer) => self.app.continue_identity_lookup(answer).await,
            None => {
                let anew = asked.repeated && matches!(asked.homeserver, Homeserver::NotAsked);
                self.app.begin_identity_lookup(payee, anew).await
            }
        };
        let lookup = match lookup {
            Ok(lookup) => lookup,
            Err(error) => {
                let why = format!(
                    "Dispatch spec 4.3: the payee's identity.json can't be read now: {error}"
                );
                crate::pay::unless_local_stop(error)?;
                return Ok(Err(Refusal::IdentityUnavailable(why)));
            }
        };
        asked.homeserver = match std::mem::take(&mut asked.homeserver) {
            Homeserver::Came(_) => Homeserver::Taken,
            // A look-up anew that has no Homeserver to ask, one just found silent, began.
            Homeserver::NotAsked if asked.repeated && lookup.identity.is_some() => {
                Homeserver::Taken
            }
            homeserver => homeserver,
        };
        let Some(mut identity) = lookup.identity else {
            return Ok(Ok(match (lookup.ask, &asked.homeserver) {
                (Some(ask), Homeserver::NotAsked) => Next::Ask(Asks::Homeserver(ask)),
                _ => Next::Unread,
            }));
        };
        asked.read |= identity.homeserver == HomeserverCopy::Read;
        let mut dispatch = None;
        let mut grace_ms = None;
        if let Some(ask) = lookup.ask {
            let began_ms = identity.dispatch_lookup_ms;
            let apart = self.sends_apart();
            let look_up = self.payees.keep(payee, ask, began_ms, apart, call);
            // The grace is the look-up's, whichever call began it: a user's call waits only
            // for what is left of it (Dispatch spec 4.3, "No added latency").
            if wanted.by == Initiator::User {
                let ends = began_ms.saturating_add(IDENTITY_GRACE_MS);
                grace_ms = Some(ends.saturating_sub(self.now()).min(IDENTITY_GRACE_MS));
            }
            // A destination a verified message carries doesn't wait on the Dispatch: its answer
            // is taken only if it is there already (Paykit spec 7.2).
            let waits = wanted.need == Need::DispatchCopy
                && grace_ms != Some(0)
                && asked.waits < ASKS_PER_CALL;
            if waits {
                dispatch = Some(look_up);
            } else {
                match self.take_kept_lookup(payee).await? {
                    Ok(answered) => identity = answered.unwrap_or(identity),
                    Err(refusal) => return Ok(Err(refusal)),
                }
            }
        }
        asked.last = Some(identity.clone());
        let mut held = None;
        let mut records = None;
        if wanted.records != Records::None {
            let observed = PublicRead::under(&identity);
            let now = self.now();
            let reads = asked.records.iter().rev();
            let mut covering = reads.filter(|read| read.of.cover(wanted.records));
            let current = covering
                .clone()
                .find(|read| read.observed.current(&identity, now));
            let same = asked
                .asked_records
                .iter()
                .filter(|of| **of == wanted.records);
            if current.is_none() && same.count() < ASKS_PER_CALL && observed.open(now) {
                records = Some(Box::new(RecordAsks {
                    of: wanted.records,
                    observed,
                    asks: self.record_asks(&identity, wanted),
                }));
            } else {
                let latest = current.or_else(|| covering.next());
                held = latest.map(|read| read.only(wanted.records));
            }
        }
        if dispatch.is_none() && records.is_none() {
            return Ok(Ok(Next::Found(Box::new((identity, held)))));
        }
        Ok(Ok(Next::Ask(Asks::Rest {
            dispatch,
            grace_ms,
            records,
        })))
    }

    /// The reads of the records `wanted` names, of the apps current in `identity`.
    fn record_asks(
        &mut self,
        identity: &PeerIdentity,
        wanted: &Wanted,
    ) -> Vec<([u8; 16], PeerAsk)> {
        let apps = identity.doc.body().apps.iter().map(|app| app.app_id);
        apps.filter(|app| wanted.records.cover(Records::Of(*app)))
            .map(|app| {
                let path = app_record_path(&app);
                (app, self.app.ask_file(&wanted.payee, path))
            })
            .collect()
    }

    /// The payees' Dispatch look-ups that calls began and the host hasn't got yet. The host
    /// takes them after every call on the wallet, as it asks for the [`Paykit::work_due`], and
    /// gives each a task of its own: it makes the request without the wallet
    /// ([`DispatchLookUp::ask`]), then has the answer taken ([`Paykit::look_up_answered`]). So
    /// an answer that comes after the call that asked counts for the next one, and may stop its
    /// payment, though nobody asks again (Paykit spec 4). For a host that doesn't take them, a
    /// look-up goes on only while a call waits for it. A removed app asks nobody, so there are
    /// none for its host (Dispatch spec 12.2).
    pub fn take_look_ups(&mut self) -> Vec<DispatchLookUp> {
        if self.app_removed() {
            return Vec::new();
        }
        let running = self.payees.running.iter_mut();
        running
            .filter_map(|kept| std::mem::take(&mut kept.due).then(|| kept.look_up()))
            .collect()
    }

    /// Take the answer to a look-up of [`Paykit::take_look_ups`] that the host made. One not
    /// answered yet changes nothing.
    ///
    /// # Errors
    ///
    /// A refusal of the wallet as a whole, a store failure or an alarm.
    pub async fn look_up_answered(&mut self, look_up: DispatchLookUp) -> Result<()> {
        self.refuse_removed()?;
        let Some(answer) = look_up.ask.answered() else {
            return Ok(());
        };
        if let Err(error) = self.app.continue_identity_lookup(answer).await {
            // A refused answer, as an equivocation is, tells nothing more: later look-ups are
            // refused too, until the payee publishes a newer version. An answer the store
            // didn't take stays, for the next call that needs the payee.
            crate::pay::unless_local_stop(error)?;
        }
        self.payees.running.retain(|kept| kept.ask != look_up.ask);
        Ok(())
    }

    /// The payee's Dispatch look-ups kept from earlier checks, each taken if its answer has
    /// come, without waiting for one that hasn't (Paykit spec 4): the copy they leave, or
    /// `None` when none was kept or all still run, kept again. `Err` inside: the client
    /// refused an answer, and nothing is paid on it.
    pub(crate) async fn take_kept_lookup(
        &mut self,
        payee: &[u8; 32],
    ) -> Result<std::result::Result<Option<PeerIdentity>, Refusal>> {
        let taken = self.take_kept_answers(payee).await?;
        Ok(taken.map(|(identity, _)| identity))
    }

    /// [`Paykit::take_kept_lookup`], with the answers taken.
    pub(crate) async fn take_kept_answers(
        &mut self,
        payee: &[u8; 32],
    ) -> Result<std::result::Result<(Option<PeerIdentity>, Vec<DispatchAnswer>), Refusal>> {
        let (mut identity, mut answers) = (None, Vec::new());
        for (ask, answer) in self.kept_answers(payee) {
            let taken = answer.dispatch().cloned();
            let refusal = match self.app.continue_identity_lookup(answer).await {
                Ok(lookup) => {
                    identity = lookup.identity;
                    None
                }
                // An answer the client refuses to take is no answer to ignore: it may show
                // the payee's identity.json equivocating, and then nothing is paid to it
                // (Dispatch wire 3.3). It refuses as it does anywhere else.
                Err(error) => {
                    let refusal = not_taken(&error);
                    crate::pay::unless_local_stop(error)?;
                    Some(refusal)
                }
            };
            // Not before the store has it: until then the next check takes it.
            self.payees.running.retain(|kept| kept.ask != ask);
            answers.extend(taken);
            if let Some(refusal) = refusal {
                return Ok(Err(refusal));
            }
        }
        Ok(Ok((identity, answers)))
    }

    /// Whether the answer to a look-up kept for `payee` has come and wasn't taken yet: a
    /// payment takes it before it acts (Paykit spec 7.2).
    pub(crate) fn kept_lookup_answered(&self, payee: &[u8; 32]) -> bool {
        !self.kept_answers(payee).is_empty()
    }

    /// The answers that have come to the look-ups kept for `payee`. The host makes the
    /// requests, so they aren't touched here; in a test that sends before a call returns, each
    /// goes on by a look at it.
    fn kept_answers(&self, payee: &[u8; 32]) -> Vec<(PeerAsk, PeerAnswer)> {
        let kept = self.payees.running.iter();
        kept.filter(|kept| kept.payee == *payee)
            .filter_map(|kept| {
                let answer = if self.sends_apart() {
                    kept.ask.answered()
                } else {
                    kept.ask.clone().ask().now_or_never()
                };
                answer.map(|answer| (kept.ask.clone(), answer))
            })
            .collect()
    }
}

impl Payees {
    /// Keep the look-up `ask` of `payee`, begun at `began_ms`, until its answer is taken. A
    /// host that sends `apart` gets it, unless somebody makes its request. The delivery
    /// operation `call` goes by it.
    fn keep(
        &mut self,
        payee: &[u8; 32],
        ask: PeerAsk,
        began_ms: u64,
        apart: bool,
        call: Option<u64>,
    ) -> DispatchLookUp {
        if let Some(kept) = self.running.iter_mut().find(|kept| kept.ask == ask) {
            kept.due |= apart && !kept.is_open();
            kept.used_in = call;
            return kept.look_up();
        }
        let mut kept = Running {
            payee: *payee,
            ask,
            began_ms,
            due: apart,
            used_in: call,
            open: Weak::new(),
        };
        let look_up = kept.look_up();
        self.running.push(kept);
        look_up
    }

    /// Let go of the look-ups past their grace that have no answer and nobody to make their
    /// request, before the delivery operation `call` looks `payee` up: they stand still, and
    /// one asked anew may be answered. One the host didn't get yet goes only once an earlier
    /// call left it: `call` waits a grace out once, and one of another payee is still for the
    /// host.
    fn let_go(&mut self, payee: &[u8; 32], now: u64, call: Option<u64>) {
        self.running.retain(|kept| {
            let left = kept.payee == *payee && (call.is_none() || kept.used_in != call);
            kept.is_open()
                || kept.ask.answered().is_some()
                || now < kept.began_ms.saturating_add(IDENTITY_GRACE_MS)
                || (kept.due && !left)
        });
    }
}

impl Running {
    /// Whether somebody makes the request.
    fn is_open(&self) -> bool {
        self.open.strong_count() > 0
    }

    fn look_up(&mut self) -> DispatchLookUp {
        let open = self.open.upgrade().unwrap_or_default();
        self.open = Arc::downgrade(&open);
        DispatchLookUp {
            ask: self.ask.clone(),
            _open: open,
        }
    }
}

/// How often a look-up asks for the same thing: once, and once more under a newer document of the
/// payee's (Dispatch spec 4.3).
const ASKS_PER_CALL: usize = 2;

pub(crate) fn unread() -> Refusal {
    let why = "Dispatch spec 4.3: no copy of the payee's identity.json could be read";
    Refusal::IdentityUnavailable(why.into())
}

/// The end of a turn that lacks something of the payee. The host gets a [`PayeeTurn::Ask`]
/// instead.
fn asked_between_turns() -> PaykitError {
    let why = "Paykit spec 14: the payee is looked up before the call goes on";
    Refusal::IdentityUnavailable(why.into()).into()
}
