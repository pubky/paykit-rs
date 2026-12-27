use crate::{Amount, PaymentRefusal, RequestId};
use paykit_sdk::{RateSource, Refusal};
use std::sync::Arc;

/// The provider loss that decides a payment doubt (Paykit spec 7.3).
#[derive(uniffi::Record)]
pub struct ProviderLossBoundary {
    /// The generation the loss recovered at: of two losses, the newer is the one at the later
    /// generation.
    pub generation: u64,
    /// When the loss was declared, in Unix milliseconds of the service; 0 while the client
    /// doesn't know it.
    pub declared_at_ms: u64,
    /// Until when, in Unix milliseconds of the service, an attempt could have been authorized at
    /// the old service.
    pub uncertain_until_ms: u64,
    /// The original obligation and loss for an explicit not-paid statement. A notice that
    /// the loss changed has no payment to confirm: read the doubtful payment again.
    pub payment: Option<Arc<PaymentBeforeLoss>>,
}
impl From<paykit_sdk::LossBoundary> for ProviderLossBoundary {
    fn from(v: paykit_sdk::LossBoundary) -> Self {
        Self {
            generation: v.generation(),
            declared_at_ms: v.declared_at_ms(),
            uncertain_until_ms: v.uncertain_until_ms(),
            payment: None,
        }
    }
}
/// An obligation and its original deciding provider loss, as shown by the wallet.
#[derive(uniffi::Object)]
pub struct PaymentBeforeLoss {
    pub(crate) obligation: [u8; 32],
    pub(crate) loss: paykit_sdk::LossBoundary,
}
impl ProviderLossBoundary {
    pub(crate) fn for_payment(obligation: [u8; 32], loss: paykit_sdk::LossBoundary) -> Self {
        Self {
            payment: Some(Arc::new(PaymentBeforeLoss { obligation, loss })),
            ..Self::from(loss)
        }
    }
}
/// Evidence that an earlier attempt may already have paid this obligation.
#[derive(uniffi::Record)]
pub struct PriorPaymentDoubt {
    /// The stable obligation whose attempts are in doubt.
    pub obligation: Vec<u8>,
    /// The claim step that was checked, if available.
    pub step: Option<u64>,
    /// Restored attempts whose outcomes still matter to the decision.
    pub restored: Vec<String>,
    /// Attempts with unknown outcomes.
    pub unknown: Vec<String>,
    /// Attempts whose original claim or journal evidence is incomplete.
    pub orphaned: Vec<String>,
    /// The next payment could duplicate the prior transfer.
    pub next_possibly_duplicate: bool,
    /// Attempts recorded failed that the payment method still reports pending, so their
    /// money may still move.
    pub pending_at_method: Vec<String>,
    /// Attempts recorded failed that another of the user's apps made. Only that app's
    /// payment method can say whether their money moved, and its answer doesn't reach this
    /// app: that app may already have paid, or its payment may still complete, so paying
    /// again could pay twice.
    pub other_app_failed: Vec<String>,
    /// The activity record or its history diverges.
    pub divergent: bool,
    /// The evidence falls after a recorded distrust boundary.
    pub after_distrust: bool,
    /// The provider pin requires review before use.
    pub early_pin: bool,
    /// The declared loss interval that affects these attempts, if any.
    pub before_loss: Option<ProviderLossBoundary>,
    /// Whether history continuity or the provider-loss boundary is unverified.
    pub unverified_history: bool,
    /// Whether the record of this payment, or of its recurring request, may have been moved to
    /// the user's Homeserver with a payment in it.
    pub may_be_moved: bool,
    /// This has no deadline and is old enough that the Dispatch may have deleted an earlier
    /// claim of it: another of the user's apps may have settled it as paid without a proof,
    /// and nothing would show it any more.
    pub claim_deleted_by_age: bool,
}
/// The SDK refusal, including the exact quote, restored obligation or other evidence for review.
#[derive(uniffi::Enum)]
pub enum RefusalKind {
    /// The payee may have cancelled the original request during the gap.
    HeldAfterRestore {
        /// The held activity record requiring the user's confirmation.
        record: Vec<u8>,
    },
    /// The payee is on the user's deny list. The user must see this exact payment before confirming it.
    Blocked {
        /// The payee's identity key.
        payee: Vec<u8>,
        /// The original request associated with the refusal.
        request: Option<RequestId>,
        /// The named Billing Period when this payment belongs to a recurring request.
        period: Option<crate::BillingPeriod>,
        /// The amount of the proposed payment to a blocked payee.
        amount: Amount,
    },
    /// An earlier attempt may have paid the obligation. Only a supplied doubt can be confirmed.
    MayBePaid {
        /// What the user may pay over.
        doubt: Option<PriorPaymentDoubt>,
    },
    /// The provider loss that decides the doubt changed before confirmation.
    LossChanged {
        /// The current provider-loss boundary the host must review.
        boundary: Option<ProviderLossBoundary>,
    },
    /// The method's proposed transfer requires the user's approval.
    Transfer {
        /// The payee's identity key.
        payee: Vec<u8>,
        /// The 16-byte Dispatch App ID.
        app_id: Vec<u8>,
        /// The selected Payment Endpoint Identifier.
        endpoint: String,
        /// Hash of the exact selected Payment Endpoint Payload.
        payload_hash: Vec<u8>,
        /// The amount in the original request.
        requested: Amount,
        /// The exact transfer the payment method proposes, if known.
        amount: Option<Amount>,
    },
    /// This payment requires authorization of the original rate, destination and resulting amount.
    PricedByRate {
        /// The original request associated with the refusal.
        request: RequestId,
        /// The named Billing Period when this payment belongs to a recurring request.
        period: Option<crate::BillingPeriod>,
        /// Hash of the signed message that supplies the rate.
        source_hash: Vec<u8>,
        /// The 16-byte Dispatch App ID.
        app_id: Vec<u8>,
        /// The selected Payment Endpoint Identifier.
        endpoint: String,
        /// Hash of the exact selected Payment Endpoint Payload.
        payload_hash: Vec<u8>,
        /// The amount in the original request.
        requested: Amount,
        /// The signed period details message ID if those details supplied the rate.
        detail_message_id: Option<String>,
        /// The exact quoted rate expressed in the destination asset.
        rate: Amount,
        /// The exact amount resulting from the quoted rate.
        amount: Amount,
    },
    /// The settlement mark cannot be stored.
    SettlementBucketFull {
        /// The settlement bucket that could not accept the mark.
        bucket: u16,
    },
    /// The delivery of the counterparty's current Private Payment List is unknown. Only the
    /// user can authorize another version.
    ListDeliveryUnknown {
        /// The counterparty the list was sent to.
        recipient: Vec<u8>,
        /// The publishing identity generation of the list's version.
        generation: u64,
        /// The list version's counter.
        counter: u64,
        /// The list message's ID.
        msg_id: String,
        /// Whether the list was empty, withdrawing an earlier one.
        withdrawal: bool,
        /// For a withdrawal, when an earlier list may last be paid; otherwise when the list
        /// expires. `None` when it can't be bounded.
        payable_until_ms: Option<u64>,
    },
    /// The host must show the affected records and their observed versions before asking for confirmation.
    Divergent {
        /// The records the user is asked to confirm.
        records: Vec<Divergence>,
    },
    /// The app holds no such request, record or payment.
    NotFound,
    /// The certificate lacks a scope required for this call.
    ScopeMissing {
        /// The missing Paykit scope.
        scope: String,
    },
    /// A labelled selling app sends every request under one of its labels, and only under a label
    /// it holds (Paykit spec 3.1, 8.1).
    Label,
    /// The request was rejected by this identity (Paykit spec 8.1), or the Allowance by either
    /// side (Paykit spec 8.3): nothing more is done under it.
    Rejected,
    /// The request was cancelled by either side (Paykit spec 8.1).
    Cancelled,
    /// The Allowance has ended, by either side, by its proposal's withdrawal or when its terms
    /// expire, or this app keeps the counterparty's end as its stop: nothing more is done under
    /// it, and no later call changes that (Paykit spec 8.3).
    AllowanceEnded,
    /// The Allowance is conflicted: a second, different proposal or response came, so nothing is
    /// answered, ended, granted or paid under it, for good (Paykit spec 8.3, "Conflicted").
    AllowanceConflicted,
    /// The user must confirm this Allowance again before this app pays under it, after a missed
    /// item, a restore until it is judged clean or the user confirms, or a provider loss, for one
    /// the user confirmed before the loss. Show the view from `allowance(record)`. Once the
    /// user confirms it, pass its `hold` to `confirm_allowance_executor` (Paykit spec 8.3).
    AllowanceConfirmationNeeded {
        /// The 32-byte record key of the Allowance to confirm.
        record: Vec<u8>,
    },
    /// The obligation is paid: its claim is SETTLED, or its record holds the proof of a payment
    /// (Paykit spec 7.2).
    AlreadyPaid,
    /// Another wallet owns an open attempt on this obligation.
    BeingHandledByOtherWallet,
    /// The attempt's deadline has passed, or the request's proposal expired (Paykit spec 7.1).
    DeadlinePassed,
    /// This request is payable per Billing Period.
    Recurring,
    /// The settlement may already have been credited.
    MaybeCredited,
    /// The payment was verified, but its verified payment time lies outside what the request
    /// allows: before the request less the method's tolerance, or past its deadline or the
    /// validity of its destination or rates (Paykit spec 7.1, 8.2). Nothing is credited.
    PaymentTimeOutside {
        /// The verified payment time, in Unix milliseconds.
        paid_at_ms: u64,
    },
    /// The recurring request is accepted already, by this app or another own app (Paykit spec
    /// 8.2): it is neither accepted nor rejected again, only cancelled.
    Subscribed,
    /// The one-time request or the Allowance proposal is accepted already, by this app or
    /// another own app (Paykit spec 8.1, 8.3): it is neither accepted nor rejected again. The
    /// request is cancelled instead, the Allowance ended.
    AlreadyAccepted,
    /// The payer must accept the recurring request before paying a Billing Period (Paykit spec 8.2).
    NotSubscribed,
    /// Automatic payment must wait for the period. Paying early requires explicit confirmation.
    PeriodNotStarted,
    /// Not paid by this call's automatic payer: a manual-only mark leaves it for the user; a
    /// Billing Period funded under an Allowance, asked of the wallet's own policy, is left for
    /// that Allowance's executor; one funded under none, asked of an executor, is left for the
    /// wallet's own policy or the user.
    ManualOnly,
    /// Not paid automatically, for good: the subscription or service time doesn't authorize
    /// automatic payment (Paykit spec 8.2), or the request or Billing Period doesn't qualify
    /// under its Allowance: outside its terms, or its lifetime limit used up with nothing
    /// reserved that could come back, the Allowance the payment was reserved under expired before
    /// its first handoff, or it was set up before a provider loss and never granted here:
    /// end it and set up a new one (Paykit spec 8.3). Or, after a restore or a `missed` item,
    /// the request may be an old one sent again, which is never paid or accepted
    /// automatically (Paykit spec 7.2). The user may still pay or accept it by hand.
    NotAutomatic,
    /// All retained period slots may have an open attempt.
    AttemptedPeriodsFull,
    /// The destination failed the payment checks.
    Destination,
    /// An attempt was written and failed before handoff. Inspect attemptedFailure for the original refusal.
    AttemptFailed,
    /// The wallet could not find a usable destination.
    NoDestination,
    /// The method cannot pay the selected endpoint.
    UnsupportedEndpoint,
    /// No current app of the payee, or not the one the payment names, sends Private Payment
    /// Lists: this payment asked for none, and waiting brings none (Paykit spec 8.4).
    NoPrivateLists,
    /// A changed Private Payment List offers a payload again, or twice, that is single-use.
    /// Nothing was stored or sent: every changed list with a single-use endpoint needs a new
    /// payload for each of them (Paykit spec 8.4, "Reusable and single-use endpoints").
    EndpointReused {
        /// The Payment Endpoint Identifier of the payload offered again.
        identifier: String,
    },
    /// A usable Private Payment List is required.
    WaitingForList {
        /// Whether a list expired only by the service's time: the device clock is behind it,
        /// and the user is told so.
        device_clock_behind: bool,
    },
    /// The wallet could not read or revalidate the identity required for payment.
    IdentityUnavailable,
    /// The payee identity needs explicit confirmation.
    IdentityUnconfirmed,
    /// The claim's attempt is open: a rejection or cancellation is refused while a payment is in
    /// progress (Paykit spec 8.1).
    PaymentInProgress,
    /// The current identity does not authorize this installation or attempt.
    NotCurrent,
    /// The identity's signer removed this app: the newest `identity.json` no longer lists it
    /// (Dispatch spec 12.2). It is final, also after a restart: the App ID never comes back, and
    /// the user connects again, with a new enrollment, which makes a new app. The call went no
    /// further, and no later one signs, pays or sends. What it finished before it met the removal
    /// stands, such as a payment that `resume_payments` settled first. A Dispatch that only
    /// refuses the app, or can't be reached, never gives this.
    AppRemoved,
    /// The call waits: a later call, a read or a wait clears it, as `reason` names.
    NotNow {
        /// What clears it.
        reason: NotNowKind,
    },
    /// The user answers first: an unblock or a paused record's confirmation.
    HeldForUser {
        /// What the user answers.
        reason: HeldForUserKind,
    },
    /// A recovery step clears this; no wait does.
    RecoveryNeeded {
        /// The recovery step.
        reason: RecoveryNeededKind,
    },
    /// A value the protocol or the host gave breaks a rule: the text names it.
    Usage,
    /// The message would be larger than its recipient takes, over 16 KiB: the values the host
    /// gave are too long. Nothing was written or sent (Paykit wire 4.1).
    MessageTooLarge,
    /// A payment action is held by its record. If the payer's payment history was lost to
    /// deletion, the obligation stays held and the user cannot confirm another payment.
    RecordHeld,
    /// The wallet's own Dispatch service did not answer.
    DispatchUnavailable,
    /// A native case that this binding does not recognize.
    Unknown,
}
#[uniffi::export]
impl PaymentRefusal {
    /// Return the reason and the evidence carried by this refusal.
    pub fn kind(&self) -> RefusalKind {
        use RefusalKind as D;
        match &self.0 {
            Refusal::HeldAfterRestore { held } => D::HeldAfterRestore {
                record: held.record().into(),
            },
            Refusal::Blocked { payment: p } => D::Blocked {
                payee: p.payee.into(),
                request: p.request.map(Into::into),
                period: p.period.map(Into::into),
                amount: (&p.amount).into(),
            },
            Refusal::MayBePaid { doubt, .. } => D::MayBePaid {
                doubt: doubt.as_ref().map(|d| PriorPaymentDoubt {
                    obligation: d.obligation.into(),
                    step: d.step,
                    restored: d.restored.iter().map(|i| i.to_text()).collect(),
                    unknown: d.unknown.iter().map(|i| i.to_text()).collect(),
                    orphaned: d.orphaned.iter().map(|i| i.to_text()).collect(),
                    next_possibly_duplicate: d.next_possibly_duplicate,
                    pending_at_method: d.pending_at_method.iter().map(|i| i.to_text()).collect(),
                    other_app_failed: d.other_app_failed.iter().map(|i| i.to_text()).collect(),
                    divergent: d.divergent,
                    after_distrust: d.after_distrust,
                    early_pin: d.early_pin,
                    before_loss: d
                        .before_loss
                        .map(|loss| ProviderLossBoundary::for_payment(d.obligation, loss)),
                    unverified_history: d.unverified_history,
                    may_be_moved: d.may_be_moved,
                    claim_deleted_by_age: d.claim_deleted_by_age,
                }),
            },
            Refusal::LossChanged { decisive } => D::LossChanged {
                boundary: decisive.map(Into::into),
            },
            Refusal::Transfer { quote: q, .. } => D::Transfer {
                payee: q.payee.into(),
                app_id: q.app_id.into(),
                endpoint: q.endpoint_id.as_str().into(),
                payload_hash: q.payload_hash.into(),
                requested: (&q.amount).into(),
                amount: q.transfer.amount.as_ref().map(Into::into),
            },
            Refusal::PricedByRate { payment: p } => D::PricedByRate {
                request: p.request.into(),
                period: p.billing_period.map(Into::into),
                source_hash: p.rate_source_hash.into(),
                app_id: p.app_id.into(),
                endpoint: p.endpoint_id.as_str().into(),
                payload_hash: p.payload_hash.into(),
                requested: (&p.requested).into(),
                detail_message_id: match &p.source {
                    RateSource::PeriodDetails { msg_id, .. } => Some(msg_id.clone()),
                    RateSource::Request => None,
                    _ => return D::Unknown,
                },
                rate: Amount {
                    asset: p.rate.asset().as_str().into(),
                    value: p.rate.value().as_str().into(),
                },
                amount: (&p.amount).into(),
            },
            Refusal::SettlementBucketFull { bucket } => D::SettlementBucketFull { bucket: *bucket },
            Refusal::ListDeliveryUnknown(list) => D::ListDeliveryUnknown {
                recipient: list.recipient().into(),
                generation: list.version().generation(),
                counter: list.version().counter(),
                msg_id: list.msg_id().to_owned(),
                withdrawal: list.withdrawal(),
                payable_until_ms: list.payable_until_ms(),
            },
            Refusal::Divergent { records } => D::Divergent {
                records: records.iter().cloned().map(Into::into).collect(),
            },
            Refusal::NotFound => D::NotFound,
            Refusal::ScopeMissing(scope) => D::ScopeMissing {
                scope: scope.clone(),
            },
            Refusal::Label(_) => D::Label,
            Refusal::Rejected => D::Rejected,
            Refusal::Cancelled => D::Cancelled,
            Refusal::AllowanceEnded => D::AllowanceEnded,
            Refusal::AllowanceConflicted => D::AllowanceConflicted,
            Refusal::AllowanceConfirmationNeeded { hold } => D::AllowanceConfirmationNeeded {
                record: hold.record().into(),
            },
            Refusal::AlreadyPaid => D::AlreadyPaid,
            Refusal::BeingHandledByOtherWallet => D::BeingHandledByOtherWallet,
            Refusal::DeadlinePassed => D::DeadlinePassed,
            Refusal::Recurring => D::Recurring,
            Refusal::MaybeCredited => D::MaybeCredited,
            Refusal::PaymentTimeOutside { paid_at_ms } => D::PaymentTimeOutside {
                paid_at_ms: *paid_at_ms,
            },
            Refusal::Subscribed => D::Subscribed,
            Refusal::AlreadyAccepted => D::AlreadyAccepted,
            Refusal::NotSubscribed => D::NotSubscribed,
            Refusal::PeriodNotStarted => D::PeriodNotStarted,
            Refusal::ManualOnly => D::ManualOnly,
            Refusal::NotAutomatic(_) => D::NotAutomatic,
            Refusal::AttemptedPeriodsFull => D::AttemptedPeriodsFull,
            Refusal::Destination(_) => D::Destination,
            Refusal::AttemptFailed(_) => D::AttemptFailed,
            Refusal::NoDestination(_) => D::NoDestination,
            Refusal::UnsupportedEndpoint(_) => D::UnsupportedEndpoint,
            Refusal::NoPrivateLists => D::NoPrivateLists,
            Refusal::EndpointReused { identifier } => D::EndpointReused {
                identifier: identifier.as_str().into(),
            },
            Refusal::WaitingForList {
                device_clock_behind,
            } => D::WaitingForList {
                device_clock_behind: *device_clock_behind,
            },
            Refusal::IdentityUnavailable(_) => D::IdentityUnavailable,
            Refusal::IdentityUnconfirmed => D::IdentityUnconfirmed,
            Refusal::PaymentInProgress => D::PaymentInProgress,
            Refusal::NotCurrent(_) => D::NotCurrent,
            Refusal::AppRemoved => D::AppRemoved,
            Refusal::NotNow(reason) => D::NotNow {
                reason: reason.into(),
            },
            Refusal::HeldForUser(reason) => D::HeldForUser {
                reason: reason.into(),
            },
            Refusal::RecoveryNeeded(reason) => D::RecoveryNeeded {
                reason: reason.into(),
            },
            Refusal::Usage(_) => D::Usage,
            Refusal::MessageTooLarge { .. } => D::MessageTooLarge,
            Refusal::RecordHeld(_) => D::RecordHeld,
            Refusal::DispatchUnavailable(_) => D::DispatchUnavailable,
            _ => D::Unknown,
        }
    }
}

/// A record version (Dispatch wire 1.7, 6.2): the (generation, `seq`) of the write that
/// produced it, given by the service.
#[derive(uniffi::Record)]
pub struct Version {
    /// The generation of the write.
    pub generation: u64,
    /// The `seq` of the write in its generation.
    pub version: u64,
}
impl From<pubky_dispatch_core::ops::RecordVersion> for Version {
    fn from(v: pubky_dispatch_core::ops::RecordVersion) -> Self {
        Self {
            generation: v.generation,
            version: v.version,
        }
    }
}

/// A record the app has seen divergent, as the host shows it (Paykit spec 6): from
/// `Paykit::divergent_records`, a receive's summary, or a refusal (`Refusal::Divergent`).
/// After showing these fields, pass the original observation to the wallet for confirmation.
#[derive(uniffi::Record)]
pub struct Divergence {
    /// The record key.
    pub record: Vec<u8>,
    /// Its collection: what the upload may hold a newer copy of, such as a cancellation in a
    /// request record or a newer list in a `payment_lists` record.
    pub collection: String,
    /// Paused: nothing is paid, accepted or credited on it automatically, and by hand only once
    /// the user confirms (`Paykit::confirm_divergent`).
    pub paused: bool,
    /// The latest view the app read shows it divergent now.
    pub divergent: bool,
    /// The write of the record the app holds, the one shown; `None` for a record it holds no
    /// more. `Paykit::confirm_divergent` confirms only that write.
    pub version: Option<Version>,
    /// Shown for a credit (Paykit spec 8.1 step 4): the record may hold a credit of a settlement
    /// its current write lacks, a receipt in its upload, so the app can't tell a proof isn't
    /// credited already.
    pub may_hold_credit: bool,
    /// The user has confirmed it, and the messages kept over it, receipts included, are written
    /// at the next receive (`Paykit::receive`): until then nothing is paid, accepted or credited
    /// on it, by hand or automatically.
    pub writes_waiting: bool,
    /// The original SDK observation. Return it only after showing this record to the user.
    pub observation: Arc<DivergentObservation>,
}
/// The original divergent record, including its observed write and credit warning.
#[derive(uniffi::Object)]
pub struct DivergentObservation(pub(crate) paykit_sdk::DivergentRecord);

impl From<paykit_sdk::DivergentRecord> for Divergence {
    fn from(v: paykit_sdk::DivergentRecord) -> Self {
        Self {
            record: v.record.into(),
            collection: v.collection.name().into(),
            paused: v.paused,
            divergent: v.divergent,
            version: v.version.map(Into::into),
            may_hold_credit: v.may_hold_credit,
            writes_waiting: v.writes_waiting,
            observation: Arc::new(DivergentObservation(v)),
        }
    }
}

/// What clears a [`RefusalKind::NotNow`]; `PaymentRefusal.reason()` gives its text.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum NotNowKind {
    /// The shared records aren't listed yet; calling `retry` again continues the listing.
    RecordsUnlisted {
        /// The call that continues the listing.
        retry: ListingRetryKind,
    },
    /// The shared records aren't listed since a restore or a missed item; a receive lists
    /// them.
    RecordsNotListed,
    /// The certificate's scope keys aren't stored yet; the signer stores them when online.
    ScopeKeysAwaited,
    /// A record's value is sealed under keys not stored yet; the signer stores them when
    /// online.
    ValueAwaitsKey,
    /// The block floor can't be read now; a later receive clears this, though a floor deleted
    /// or lost keeps it: if it stays, show that blocks and unblocks wait.
    FloorUnreadable,
    /// A change of the public endpoints saved earlier and not signed isn't told yet; nothing
    /// of the app record is signed until it is. A receive tries again.
    EndpointChangeUntold,
    /// The first edit of the app record after a load waits for a read to the end of the
    /// feed. The edit makes the reads itself: receive and make the edit again later. This
    /// lasts while the feed has entries not read yet, a read stops, or a listing of the app's
    /// shared records is still owed or waits for a scope key. A read stopped for good, such
    /// as at the app's removal, returns that refusal instead.
    RecordReadOwed,
    /// The app refused the renewed certificate its signer issued last: only the app record
    /// waits, for the signer's next renewal. Show nothing and keep the edit; make it again once
    /// a later renewal is taken.
    RecordRenewalRefused,
    /// A raise of the block floor left unwritten waits before it is tried again.
    FloorRaiseWaiting,
    /// No service time is verified yet; a read of the Dispatch clears this.
    NoServiceTime,
    /// What the call relies on isn't verified or changed, or an automatic payment waits for the
    /// rest of the feed; a later read clears this.
    ReadAgain,
    /// An earlier write is unresolved; its answer clears this.
    EarlierWriteUnresolved,
    /// The same call made again clears this.
    CallAgain,
    /// The host ended the call with `stop_waiting_for_dispatch` while it only read: it wasn't
    /// made, nothing of it goes out later, and it can be made again at once. A rejection or a
    /// withdrawal may have taken back an approval of automatic payments all the same.
    WaitEnded,
    /// An Allowance limit has no room now; its window rolling, or an earlier payment's
    /// release, makes room.
    AllowanceLimit {
        /// The limit with no room.
        limit: String,
    },
    /// A reason these bindings don't know.
    Unknown,
}

/// The call [`NotNowKind::RecordsUnlisted`] names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ListingRetryKind {
    /// Call `receive` again.
    Receive,
    /// Retry the original action.
    OriginalAction,
    /// Call `reconcile` again.
    Reconcile,
    /// A call these bindings don't know.
    Unknown,
}

/// What the user or the host acts on for a [`RefusalKind::HeldForUser`], which no wait
/// clears: it holds one item, not the wallet.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum HeldForUserKind {
    /// The deny list holds the counterparty; unblocking it clears this.
    CounterpartyBlocked,
    /// A block or a pause holds the request from automatic payment; unblocking or confirming
    /// the record clears it. The user may still pay by hand.
    HeldFromAutomatic,
    /// After a provider loss another write sits at the held activity record's version.
    ActivityBaseChanged,
    /// After a provider loss the order of the request's cancellations is unknown.
    CancellationOrderUnknown,
    /// Writes conflict at one publication counter: publication to that recipient is held
    /// until a write of the bound publisher replaces the other.
    PublicationConflict,
    /// A held record doesn't read; it is rewritten or recovered.
    RecordUnreadable,
    /// After a restore or a provider loss this installation can't establish the Allowance's
    /// usage on its own: the user confirms a resume where one is offered, or ends it and sets
    /// up a new one, or pays by hand.
    AllowanceNotResumedAfterRestore,
    /// This app's execution of the Allowance is held until the user or the host acts, as the
    /// message names.
    AllowanceExecutionHeld,
    /// A check before money moved failed, inside `AttemptFailed`: a new payment is the
    /// user's decision once the check can pass.
    AttemptCheck,
    /// The host loads the wallet again before editing its record.
    ReloadRequired,
    /// The Dispatch client holds the attempt back, as the message names: reconcile mode, the
    /// clocks apart, or a display read owed.
    DispatchClient,
    /// A hold on one request, publication or delivery that no wait clears, as the message
    /// names.
    Unresolved,
    /// Eight own Allowance proposals to this counterparty are pending; a conflicted one counts
    /// until the user discards or withdraws it.
    PendingProposalsFull,
    /// The Allowance ledger has no room for this payment; earlier outcomes may make room, or
    /// never. The user may pay by hand.
    AllowanceLedgerFull,
    /// The original Allowance answer's delivery isn't known, and may never be.
    AnswerOutcomeUnknown,
    /// The public endpoint the user reviewed (`PaymentOptions.expected_payload_hash`), or the
    /// one a public payment was planned on, changed since: no attempt, activity record or journal entry was made and nothing was paid; the
    /// newer signed record is kept, so an older copy isn't taken as current after a restart.
    /// Read `payee_public_endpoints` again, show the current row and pay it only once the user
    /// chooses it.
    PublicEndpointChanged,
    /// A payment, of a request or without one, named the destination its user was shown
    /// (`request_destination_preview`, `period_destination_preview`,
    /// `contact_destination_preview`), and that isn't offered
    /// any more, or the method would transfer another amount to it than the one shown, or pays
    /// nothing the payee offers any more: no attempt, activity record or journal entry was made
    /// and nothing was paid. Preview again, show the destinations listed now and pay one only
    /// once the user approves it.
    DestinationChanged,
    /// A reason these bindings don't know.
    Unknown,
}

/// The recovery step of the wallet as a whole for a [`RefusalKind::RecoveryNeeded`].
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum RecoveryNeededKind {
    /// `reconcile` runs the payer pass owed since a restore.
    PayerPassOwed,
    /// A reason these bindings don't know.
    Unknown,
}

impl From<&paykit_sdk::NotNowReason> for NotNowKind {
    fn from(reason: &paykit_sdk::NotNowReason) -> Self {
        use paykit_sdk::{ListingRetry as L, NotNowReason as R};
        match reason {
            R::RecordsUnlisted { retry } => Self::RecordsUnlisted {
                retry: match retry {
                    L::Receive => ListingRetryKind::Receive,
                    L::OriginalAction => ListingRetryKind::OriginalAction,
                    L::Reconcile => ListingRetryKind::Reconcile,
                    _ => ListingRetryKind::Unknown,
                },
            },
            R::RecordsNotListed => Self::RecordsNotListed,
            R::ScopeKeysAwaited => Self::ScopeKeysAwaited,
            R::ValueAwaitsKey => Self::ValueAwaitsKey,
            R::FloorUnreadable => Self::FloorUnreadable,
            R::EndpointChangeUntold => Self::EndpointChangeUntold,
            R::RecordReadOwed => Self::RecordReadOwed,
            R::RecordRenewalRefused => Self::RecordRenewalRefused,
            R::FloorRaiseWaiting => Self::FloorRaiseWaiting,
            R::NoServiceTime(_) => Self::NoServiceTime,
            R::ReadAgain(_) => Self::ReadAgain,
            R::EarlierWriteUnresolved(_) => Self::EarlierWriteUnresolved,
            R::CallAgain(_) => Self::CallAgain,
            R::WaitEnded => Self::WaitEnded,
            R::AllowanceLimit { limit } => Self::AllowanceLimit {
                limit: limit.clone(),
            },
            _ => Self::Unknown,
        }
    }
}

impl From<&paykit_sdk::HeldForUserReason> for HeldForUserKind {
    fn from(reason: &paykit_sdk::HeldForUserReason) -> Self {
        use paykit_sdk::HeldForUserReason as R;
        match reason {
            R::CounterpartyBlocked(_) => Self::CounterpartyBlocked,
            R::HeldFromAutomatic => Self::HeldFromAutomatic,
            R::ActivityBaseChanged => Self::ActivityBaseChanged,
            R::CancellationOrderUnknown => Self::CancellationOrderUnknown,
            R::PublicationConflict(_) => Self::PublicationConflict,
            R::RecordUnreadable(_) => Self::RecordUnreadable,
            R::AllowanceNotResumedAfterRestore => Self::AllowanceNotResumedAfterRestore,
            R::AllowanceExecutionHeld(_) => Self::AllowanceExecutionHeld,
            R::AttemptCheck(_) => Self::AttemptCheck,
            R::ReloadRequired => Self::ReloadRequired,
            R::DispatchClient(_) => Self::DispatchClient,
            R::Unresolved(_) => Self::Unresolved,
            R::PendingProposalsFull => Self::PendingProposalsFull,
            R::AllowanceLedgerFull => Self::AllowanceLedgerFull,
            R::AnswerOutcomeUnknown => Self::AnswerOutcomeUnknown,
            R::PublicEndpointChanged => Self::PublicEndpointChanged,
            R::DestinationChanged => Self::DestinationChanged,
            _ => Self::Unknown,
        }
    }
}

impl From<&paykit_sdk::RecoveryReason> for RecoveryNeededKind {
    fn from(reason: &paykit_sdk::RecoveryReason) -> Self {
        use paykit_sdk::RecoveryReason as R;
        match reason {
            R::PayerPassOwed => Self::PayerPassOwed,
            _ => Self::Unknown,
        }
    }
}
