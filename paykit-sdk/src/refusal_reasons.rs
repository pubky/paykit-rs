//! The typed reasons of the refusals that wait, that the user answers, or that a recovery step
//! clears. Each reason names what clears it, so a caller acts on the reason alone; its text
//! is for display.

/// What a call waits for: a later call, a read or a wait changes it, and the call is made
/// again then.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NotNowReason {
    /// The shared records aren't listed yet; calling `retry` again continues the listing
    /// (Dispatch spec 8.2, 8.3, 12.4).
    #[error("the shared records aren't listed yet. {} to continue the listing", retry.call())]
    RecordsUnlisted {
        /// The call that continues the listing.
        retry: ListingRetry,
    },
    /// The shared records aren't listed since the restore, the missed item or under the
    /// certificate held now; a receive or a write lists them (Dispatch spec 8.2, 8.3, 12.4
    /// step 2.1).
    #[error(
        "Dispatch spec 8.2, 8.3, 12.4 step 2.1: the shared records aren't listed since the \
         restore, the missed item or under the certificate held now"
    )]
    RecordsNotListed,
    /// The scope keys of the certificate taken aren't stored yet; the signer stores them when
    /// it is next online (Dispatch spec 3.5).
    #[error(
        "Dispatch spec 3.5: waiting for the scope keys of the certificate taken, which the \
         signer stores when it is next online"
    )]
    ScopeKeysAwaited,
    /// A record's value is sealed under scope keys not stored yet; the signer stores them
    /// when it is next online (Dispatch spec 3.5).
    #[error(
        "Dispatch spec 3.5: waiting for the scope keys the record's value is sealed under, which \
         the signer stores when it is next online"
    )]
    ValueAwaitsKey,
    /// The block floor can't be read now: the payer's records not listed yet, a scope key
    /// awaited, a kept floor write, a read or a write the Dispatch didn't answer, or a delete
    /// nothing authenticates. A later receive clears each of them with no one acting
    /// (Paykit wire 5.6). A floor record that doesn't read is rewritten, and one deleted or
    /// unlawfully absent is the rollback alarm.
    #[error("Paykit wire 5.6: the block floor can't be read now")]
    FloorUnreadable,
    /// A change of the app's public endpoints saved earlier and not signed couldn't be told
    /// to the host yet: nothing of the app's record is signed until it is, which a receive
    /// or the next call that signs tries again (Paykit spec 4, "Changes saved and not yet
    /// signed").
    #[error(
        "Paykit spec 4: a change of the public endpoints saved earlier and not signed is told \
         to the host before the app record is signed again"
    )]
    EndpointChangeUntold,
    /// The first edit of the app's record after a load waits for a read to the end of the
    /// feed: another device of the app may have signed a newer record meanwhile, and the
    /// Dispatch keeps the later `updated_at` (Dispatch spec 4.2, Paykit spec 4). The edit
    /// makes the reads itself: the host receives and makes the edit again later. This lasts
    /// while the feed has entries not read yet, a read stops, or a listing of the app's
    /// shared records is still owed or waits for a scope key. A read stopped for good, such as
    /// by the app's removal, returns the client's refusal instead.
    ///
    /// Later edits wait too while the client signs no record: after a restore, until a read
    /// settles the record the next one builds on (Dispatch spec 4.2, 12.4).
    #[error(
        "Dispatch spec 4.2: a change of the app's record waits for a read to the end of the \
         feed (Paykit spec 4)"
    )]
    RecordReadOwed,
    /// The app refused the renewed certificate its signer issued last, and the Dispatch takes
    /// no record under the one the app presents: the signer's next renewal that the app runs
    /// with clears this (Dispatch spec 3.5, 4.2). Only the app's own record waits, and the user
    /// has nothing to answer. No read ends it.
    #[error(
        "Dispatch spec 4.2: a change of the app's record waits for the signer's next renewal, \
         since the app refused the last one"
    )]
    RecordRenewalRefused,
    /// A raise of the block floor left unwritten waits before it is tried again; the same
    /// call once the wait has passed clears this (Paykit wire 5.6).
    #[error("Paykit wire 5.6: a block floor raise left unwritten waits before it is tried again")]
    FloorRaiseWaiting,
    /// No service time is verified yet; a read of the Dispatch that verifies one clears this
    /// (Dispatch spec 10.1). The text names the call's rule.
    #[error("{0}")]
    NoServiceTime(&'static str),
    /// What the call relies on isn't verified, isn't current or changed during the read, or an
    /// automatic payment waits for the rest of the feed; a later read clears this. The text
    /// names what.
    #[error("{0}")]
    ReadAgain(&'static str),
    /// An earlier write of this app is unresolved; its answer clears this. The text names it.
    #[error("{0}")]
    EarlierWriteUnresolved(&'static str),
    /// The same call made again clears this: it picks a new identifier or reads again. The
    /// text names why.
    #[error("{0}")]
    CallAgain(&'static str),
    /// The host ended the call while it only read: it wasn't made, nothing of it goes out
    /// later, and it can be made again at once. What stands all the same, such as an approval
    /// of automatic payments that a rejection or a withdrawal has taken back by then, is named
    /// at [`crate::Paykit::calls_give_way_to`].
    #[error("the host ended the call before it was made")]
    WaitEnded,
    /// An Allowance limit has no room for the payment now; its window rolling, or an
    /// earlier payment's release, makes room (Paykit spec 8.3).
    #[error("the {limit} limit has no room")]
    AllowanceLimit {
        /// The limit with no room.
        limit: String,
    },
}

/// The call [`NotNowReason::RecordsUnlisted`] names to continue a listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ListingRetry {
    /// Call `receive` again.
    Receive,
    /// Retry the original action.
    OriginalAction,
    /// Call `reconcile` again.
    Reconcile,
}

impl ListingRetry {
    fn call(self) -> &'static str {
        match self {
            Self::Receive => "Call receive again",
            Self::OriginalAction => "Retry the original action",
            Self::Reconcile => "Call reconcile again",
        }
    }
}

/// What the user or the host acts on before the call goes on, which no wait clears: an
/// unblock, a paused record's confirmation, a new decision to pay, a reload, the execution of
/// an Allowance taken up or a new one set up, or a hold on one record, publication or
/// delivery that only its repair or the loss steps lift (Paykit spec 7.3, 8.1, 8.3, 8.4). It
/// holds that item, not the wallet.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HeldForUserReason {
    /// The deny list holds the counterparty; the user unblocking it clears this (Paykit spec
    /// 8.1, "Blocked counterparties"). The text names what is held.
    #[error("{0}")]
    CounterpartyBlocked(&'static str),
    /// The request is held from automatic payment: by a block, a block floor, a restore's or
    /// a missed item's hold, or a pause. The user unblocking the payee, confirming the hold or
    /// the paused record, or paying it by hand clears it; a floor holds until it is paid by
    /// hand (Paykit spec 8.1, Paykit wire 5.6). So is one whose list an app removed since
    /// wrote and nothing dates, as after a provider loss: the payee's next list, or paying
    /// it by hand, clears it (Dispatch spec 12.2). A request whose rejection or cancellation
    /// by the user isn't recorded is held too, until the user answers it again, accepts it,
    /// pays it or cancels it (Paykit spec 8.1).
    #[error("this request is held from automatic payment")]
    HeldFromAutomatic,
    /// After a provider loss the Dispatch shows another write at the held activity record's
    /// version; a write the app takes replaces it (Dispatch spec 12.6).
    #[error("the Dispatch shows another write at the held activity record's version")]
    ActivityBaseChanged,
    /// The order of the request's cancellations is unknown after a provider loss; the loss
    /// steps decide it (Paykit spec 7.3).
    #[error("the order of the request's cancellations is unknown after provider loss")]
    CancellationOrderUnknown,
    /// Two signed lists, or another publisher's write, conflict at one publication counter:
    /// publication to that recipient is held while the other app's write stands, until a
    /// bound publisher write replaces it (Paykit spec 8.4.1, Paykit wire 5.8). The text names
    /// them.
    #[error("{0}")]
    PublicationConflict(String),
    /// A held record doesn't read; it is rewritten or recovered, or else stays held (Paykit
    /// wire 5.3). The text names the record.
    #[error("{0}")]
    RecordUnreadable(&'static str),
    /// After a restore this installation can't establish the Allowance's usage on its own:
    /// the wallet supplies no complete payment history, or the ledger moved on by more than
    /// one write since the backup and this version makes no repair. Or a provider loss came
    /// since the Allowance's grant. Where [`crate::Paykit::allowance_resume`] offers it, the
    /// user confirms the usage shown and automatic payment resumes
    /// ([`crate::Paykit::confirm_allowance_resume`]); where it offers none, the user ends the
    /// Allowance and sets up a new one, which stays possible always, or pays by hand (Paykit
    /// spec 8.3, "Resuming the same executor", "Resuming on confirmation", "After provider
    /// loss").
    #[error(
        "after a restore or a provider loss this installation can't establish the Allowance's \
         usage on its own: the user confirms a resume where one is offered, or ends it and \
         sets up a new one, or pays by hand"
    )]
    AllowanceNotResumedAfterRestore,
    /// This app's execution of the Allowance is held until the user or the host acts, as the
    /// text names: this app takes the execution up ([`crate::Paykit::resume_allowance_executor`]),
    /// the user confirms the Allowance record as shown, or pays by hand (Paykit spec 8.3,
    /// "Executor").
    #[error("{0}")]
    AllowanceExecutionHeld(&'static str),
    /// A check before money moved failed, so nothing was paid. It comes inside
    /// [`crate::Refusal::AttemptFailed`], the attempt written `failed`, or by itself from a
    /// payment made without the own Dispatch, which has no attempt yet (Paykit spec 8.4,
    /// "Without the dispatch"). A new payment is the user's decision, made once the check can
    /// pass: for a certificate expiring too soon, after the signer renews it (Paykit spec 7.2
    /// step 1). The text names the check.
    #[error("{0}")]
    AttemptCheck(&'static str),
    /// The store couldn't tell whether the last write of the app's record was applied; the
    /// host loads the app again ([`crate::Paykit::load`]) before editing its record, which
    /// no wait on this handle clears.
    #[error(
        "the store couldn't tell whether the last write of the app's record was applied: load \
         the app again (Paykit::load) before editing its record"
    )]
    ReloadRequired,
    /// The Dispatch client holds the attempt back, named in its text: reconcile mode, which the
    /// user ends, the clocks apart, which the user may have to correct, or a display read the
    /// host owes (Dispatch spec 10.1, 12.4). The text alone tells them apart, so it is shown.
    #[error("{0}")]
    DispatchClient(String),
    /// A hold on one request, publication or delivery that no wait clears as far as this
    /// wallet can tell: the text names it, and the host shows it (Paykit spec 8.1, 8.4).
    #[error("{0}")]
    Unresolved(&'static str),
    /// Eight own Allowance proposals to this counterparty are already pending: the
    /// counterparty answering one makes room, though a conflicted one keeps counting until
    /// the user discards or withdraws it, so it is shown (Paykit spec 8.3).
    #[error("eight own proposals to this counterparty are already pending")]
    PendingProposalsFull,
    /// The Allowance ledger has no room for the payment and its outcome: earlier outcomes
    /// resolving may let it compact and make room, or the entries it keeps may never, so it
    /// is shown (Paykit spec 8.3).
    #[error("the Allowance ledger has no room for the payment and its outcome")]
    AllowanceLedgerFull,
    /// The original Allowance answer has no verified outcome: a receive may learn whether it
    /// was delivered, or its delivery may have failed for good, so it is shown (Paykit spec
    /// 8.3).
    #[error("the original Allowance answer has no verified outcome")]
    AnswerOutcomeUnknown,
    /// A public payment named the payload the user reviewed
    /// ([`crate::PayOptions::expected_payload_hash`]), and the record read at payment time
    /// offers another one under that app and identifier: the payee replaced it since. A
    /// public payment without one gets it too when the record, read again before any write,
    /// offers another payload than the one the payment was planned on. No
    /// attempt, activity record or journal entry was made and nothing was handed to the
    /// payment method; the newer signed record is kept, so an older copy isn't taken as
    /// current after a restart. The host reads the payee's public endpoints again, shows the
    /// current one and pays it only once the user chooses it (Paykit spec 4, 8.4). A
    /// replacement or a withdrawal found after the attempt is recorded refuses its first
    /// handoff with [`crate::Refusal::AttemptFailed`] for [`crate::Refusal::Destination`]
    /// instead, and an endpoint withdrawn before the attempt is recorded with
    /// [`crate::Refusal::NoDestination`]; the host asks again on those too. A repeat after a
    /// handoff that may have paid stays open instead (Paykit spec 7.2).
    #[error(
        "Paykit spec 8.4: the public endpoint changed since it was reviewed or the payment planned"
    )]
    PublicEndpointChanged,
    /// A payment, of a request or without one, named the destination its user was shown
    /// ([`crate::Paykit::request_destination_preview`],
    /// [`crate::Paykit::period_destination_preview`],
    /// [`crate::Paykit::contact_destination_preview`]), and that can't be paid as shown any
    /// more: the payee replaced its list, a single-use endpoint was used, a list expired, the
    /// method would transfer another amount than the one shown, the method pays nothing the
    /// payee offers any more, or the name was never one the payee offered. No attempt, activity
    /// record or journal entry was made and nothing was handed to the payment method. The host
    /// previews again, shows the destinations listed now and pays one only once the user
    /// approves it (Paykit spec 8.1, 8.4).
    #[error("Paykit spec 8.4: the destination changed since it was shown")]
    DestinationChanged,
}

/// The recovery step of the wallet as a whole that clears a refusal: no wait does (Paykit
/// spec 7.3).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RecoveryReason {
    /// No reconcile under `paykit_pay` has read the payer's obligations since the restore;
    /// [`crate::Paykit::reconcile`] runs that payer pass (Paykit spec 7.3).
    #[error(
        "Paykit spec 7.3: no reconcile under pay has read the payer's obligations since the \
         restore"
    )]
    PayerPassOwed,
}
