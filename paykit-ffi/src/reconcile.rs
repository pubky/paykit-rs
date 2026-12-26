use crate::{NativeWallet, PaymentOutcome, ProviderLossBoundary, WalletError};
use paykit_lib::AttemptId;
use std::sync::Arc;

/// An original attempt and the obligation it pays, as the wallet reports it: among a doubtful
/// payment's attempts, or on a payment entry of the journal. `resolve_confirmed_attempt`
/// takes it back, so an attempt is never paired with another obligation (Paykit spec 7.3).
#[derive(uniffi::Object)]
pub struct DoubtfulAttempt {
    obligation: [u8; 32],
    id: AttemptId,
}

impl DoubtfulAttempt {
    pub(crate) fn new(obligation: [u8; 32], id: AttemptId) -> Arc<Self> {
        Arc::new(Self { obligation, id })
    }
}

#[uniffi::export]
impl DoubtfulAttempt {
    /// The attempt ID as text for display (Paykit wire 1.3).
    pub fn attempt_id(&self) -> String {
        self.id.to_text()
    }
}

/// A payment that may already have been made (Paykit spec 7.3).
#[derive(uniffi::Record)]
pub struct DoubtfulPayment {
    /// The 32-byte claim key of this obligation (Paykit wire 1.5).
    pub obligation: Vec<u8>,
    /// The unresolved attempts. A provider loss alone can leave this empty (Paykit spec 7.3).
    pub attempts: Vec<Arc<DoubtfulAttempt>>,
    /// The payee identity when the payer's records identify it (Paykit spec 7.3).
    pub payee: Option<Vec<u8>>,
    /// The authenticated request hash when available (Paykit spec 7.3).
    pub request_hash: Option<Vec<u8>>,
    /// The provider loss that still decides this payment, when known (Paykit spec 7.3).
    pub before_loss: Option<ProviderLossBoundary>,
}

impl From<paykit_sdk::Doubtful> for DoubtfulPayment {
    fn from(payment: paykit_sdk::Doubtful) -> Self {
        let obligation = payment.obligation;
        Self {
            obligation: obligation.into(),
            attempts: payment
                .attempts
                .into_iter()
                .map(|id| DoubtfulAttempt::new(obligation, id))
                .collect(),
            payee: payment.payee.map(Vec::from),
            request_hash: payment.request_hash.map(Vec::from),
            before_loss: payment
                .before_loss
                .map(|loss| ProviderLossBoundary::for_payment(obligation, loss)),
        }
    }
}

/// Results of the SDK's account-wide reconciliation on this wallet.
#[derive(uniffi::Record)]
pub struct WalletReconciliation {
    /// Unacknowledged outcomes decided by the wallet across `pay`, `resume_payments`,
    /// `reconcile`, and background settles; acknowledge each via `acknowledge_payment_outcome`
    /// once durably handled (Paykit spec 7.2, 7.3).
    pub resolved: Vec<PaymentOutcome>,
    /// Obligations that could not be decided.
    pub doubtful: Vec<DoubtfulPayment>,
    /// The payer's records were outside this wallet's usable scope or coverage.
    pub payer_skipped: bool,
}

/// The outcome the user confirmed for an unresolved original attempt (Paykit spec 7.3).
#[derive(uniffi::Enum)]
pub enum ConfirmedResolution {
    /// The attempt paid. Record it as paid (Paykit spec 7.3).
    Paid,
    /// The outcome is unknown. A later attempt can duplicate the transfer (Paykit spec 7.3).
    Unknown,
    /// The attempt definitively failed (Paykit spec 7.3).
    Failed,
}

#[uniffi::export]
impl NativeWallet {
    /// Reconcile the journal and claims against method history and shared records.
    /// Return the outcomes and payments still in doubt (Paykit spec 7.3). As
    /// [`Self::resume_payments`], it tries no message queued before it.
    pub async fn reconcile(&self) -> Result<WalletReconciliation, WalletError> {
        let flights = self.rail().flights().clone();
        self.with_wallet(move |app| {
            Box::pin(async move {
                crate::swap_requests::ready_outbox(app).await?;
                let report = app.reconcile().await?;
                flights.settle_kept(app.app_id());
                Ok(report.into())
            })
        })
        .await
    }

    /// The user states that this one-time obligation was not paid before the loss they saw.
    /// Show that another wallet may already have paid it. A loss alone can leave zero attempts
    /// in the reconciliation report. If the loss changed, show the new report before asking again.
    pub async fn confirm_not_paid_before_loss(
        &self,
        payment: std::sync::Arc<crate::PaymentBeforeLoss>,
    ) -> Result<(), WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                Ok(app
                    .confirm_not_paid_before_loss(
                        &payment.obligation,
                        &payment.loss,
                        paykit_sdk::UserConfirmed::new(),
                    )
                    .await?)
            })
        })
        .await
    }

    /// List the observed divergent records, including those whose held messages still await receive.
    pub async fn divergent_records(&self) -> Result<Vec<crate::Divergence>, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                Ok(app
                    .divergent_records()
                    .await?
                    .into_iter()
                    .map(Into::into)
                    .collect())
            })
        })
        .await
    }

    /// The user permits this wallet to proceed over the exact record version and warning shown.
    /// Run receive until its held writes are drained, then retry the original action. If the
    /// record changed, show the new observation and ask again.
    pub async fn confirm_divergent(
        &self,
        observation: std::sync::Arc<crate::DivergentObservation>,
    ) -> Result<(), WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                Ok(app
                    .confirm_divergent(&observation.0, paykit_sdk::UserConfirmed::new())
                    .await?)
            })
        })
        .await
    }

    /// Record the user's decision for this reported attempt after showing that it may
    /// already have paid. A paid decision also updates the payer's activity record, but for a
    /// payment made offline and not recorded yet, which is recorded with its proof, if one is
    /// found later. If no claim shows the attempt, as for a payment made offline, only this
    /// wallet's own open handoff can be resolved, as paid or failed. For one whose claim was
    /// lost with its provider it is refused `not_now` until the loss's window is over: receive,
    /// then call it again. Paid is refused `not_now` too while another app's attempt to pay the
    /// same is open: call it again once that one ended. An attempt of this wallet's whose
    /// payment never started can't be resolved as paid: that is refused as invalid input. Call
    /// it only with the user's answer (Paykit spec 7.2, 7.3, 8.4).
    pub async fn resolve_confirmed_attempt(
        &self,
        attempt: Arc<DoubtfulAttempt>,
        resolution: ConfirmedResolution,
    ) -> Result<(), WalletError> {
        use paykit_sdk::Resolution;
        let resolution = match resolution {
            ConfirmedResolution::Paid => Resolution::Done,
            ConfirmedResolution::Unknown => Resolution::Unknown,
            ConfirmedResolution::Failed => Resolution::Failed,
        };
        // The call itself is the user's confirmed answer, as its name says.
        let consent = paykit_sdk::UserConfirmed::new();
        self.with_wallet(move |app| {
            Box::pin(async move {
                Ok(app
                    .resolve_attempt(&attempt.obligation, attempt.id, resolution, consent)
                    .await?)
            })
        })
        .await
    }

    /// Finish Paykit's reconciliation by itself (Paykit spec 7.3; Dispatch spec 12.4). It
    /// reconciles, as [`Self::reconcile`] does, and ends Paykit's part of reconcile mode with
    /// no confirmation. Call it after each `receive`, always, also once it has answered `Done`:
    /// the host keeps no state of its own about a restore. A payment record sealed under a
    /// scope key this wallet didn't hold can open at any later `receive`, and a payment made
    /// after the backup that only that record names is reported, and its proof sent, by the
    /// call after it, not by the `receive` or a resume. With nothing due a call sends no
    /// request and writes nothing: it reads a few local entries.
    ///
    /// - `Done`: Paykit's part is over; ask nothing. Payments resume once every protocol the
    ///   wallet runs has finished (a wallet that runs `swap` also calls
    ///   [`Self::finish_swap_reconciliation`]). Payments in doubt don't hold it: each stays
    ///   held on its own until the user decides it. The report it carries lists them, for
    ///   information, a one-time request's row and a Billing Period's view show their own
    ///   (`MayBePaid`, `may_be_paid`), and [`Self::reconcile`] lists the ones in doubt again.
    /// - `Later`: only this wallet's next receives are missing: the restore's first read, a
    ///   read to the end of the feed, the records still listing, a provider loss's evidence
    ///   upload, or a raise of the block floor to send again. The call makes none of these
    ///   itself. Nothing ended, though the call may have reconciled already, which is safe to
    ///   repeat; call again after the next `receive`, show nothing.
    ///
    /// It asks the user nothing, also when the wallet can't verify its history, as after more
    /// than 30 days away: the end of reconcile mode ends that too (Dispatch spec 8.3).
    ///
    /// A payment record sealed under a scope key this wallet doesn't hold doesn't hold the
    /// end: that payment alone stays refused, as `value_awaits_key`, until the key comes.
    ///
    /// Transport, store and service failures stay errors, never `Later`, and so does a
    /// stopped wallet's refusal: an alarm, this app removed or having left, the account gone,
    /// a recovery the provider requires, or a pause. [`WalletError::RetryLater`] also says that
    /// the next reads may not be enough, as while the signer still has to store the current
    /// scope key, or where no read this wallet owes explains the refusal: nothing ended and
    /// there is nothing to ask, so call again after a later `receive`.
    pub async fn finish_reconciliation(&self) -> Result<ReconciliationFinish, WalletError> {
        let flights = self.rail().flights().clone();
        self.with_wallet(move |app| {
            Box::pin(async move {
                crate::swap_requests::ready_outbox(app).await?;
                let end = app.finish_reconcile().await?;
                flights.settle_kept(app.app_id());
                crate::swap_requests::end_restored(app).await?;
                Ok(end.into())
            })
        })
        .await
    }

    /// Finish `swap` reconciliation by itself (`specs/swap/spec.md` Section 9.3; Dispatch spec
    /// 12.4). The host's own restore steps come first: it read `swap.swaps` and the swaps'
    /// claims and marked uncertain any own attempt missing from its journal, through
    /// `swap_records`, `swap_read_record` and `swap_held`. The call first judges the state as
    /// `finish_reconciliation` does; only when nothing holds the end does it end `swap`'s part
    /// of reconcile mode with no confirmation, and then settle the messages the restore held,
    /// as Section 9.3 says: each `swap.commit` from before the restore is withdrawn, if the
    /// restore or a load didn't withdraw it already (`withdraw_swap_commits`), and so is each
    /// held `swap.status_request` and `swap.list_request` that Section 6 doesn't keep open,
    /// such as one for a compacted record. The next flush sends the other held requests, with
    /// the reply grant written first only where a record read then shows a swap that still
    /// needs the provider, and never for one the user blocked.
    ///
    /// - `Done`: `swap`'s part is over and its held messages are settled; show nothing. Until
    ///   the host has seen it, it calls again, even once reconcile mode is over: a call
    ///   stopped between the end and the messages finishes them then.
    /// - `Later`: only this wallet's next reads are missing: the restore's first read, a
    ///   read to the end of the feed, a listing, or a provider loss's evidence upload.
    ///   Nothing changed; call again after the next `receive`.
    ///
    /// Its errors are `finish_reconciliation`'s, [`WalletError::RetryLater`] included, also
    /// while the wallet has no current key of `swap`. A `swap.swaps` record sealed under a key
    /// it doesn't hold doesn't hold the end: it shows no swap that needs its provider, so a
    /// status request the restore held for it goes with no reply grant. A wallet that doesn't
    /// run `swap` refuses the call as invalid input.
    pub async fn finish_swap_reconciliation(&self) -> Result<ReconciliationFinish, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                require_swap(app)?;
                // The one judge of every protocol's end, before anything changes (Paykit spec
                // 7.3; Dispatch spec 12.4).
                if app.protocol_reconcile_held("swap").await? {
                    return Ok(ReconciliationFinish::Later);
                }
                let end = app.end_protocol_reconcile(swap_protocol::PROTOCOL).await?;
                // What the restore held goes only once the client agreed to the end. A call
                // stopped here leaves it held, and the next one, which finds `swap`'s part
                // ended, settles it.
                if matches!(end, paykit_sdk::ReconcileFinish::Done(_)) {
                    settle_swap_held(app).await?;
                }
                Ok(end.into())
            })
        })
        .await
    }
}

/// The swap's own restore steps (`specs/swap/spec.md` Section 9.3): each `swap.commit` from
/// before the restore is withdrawn, and each held request withdrawn or left
/// to the next flush ([`crate::swap_requests::settle_requests`]). They go by what the restore
/// still holds of the swap's messages, so they run again harmlessly.
pub(crate) async fn settle_swap_held(app: &mut paykit_sdk::Paykit) -> Result<(), WalletError> {
    withdraw_swap_commits(app).await?;
    crate::swap_requests::settle_requests(app).await?;
    crate::swap_requests::end_restored(app).await?;
    Ok(())
}

/// A wallet that doesn't run `swap` refuses the swap's calls as invalid input.
fn require_swap(app: &paykit_sdk::Paykit) -> Result<(), WalletError> {
    if app.app().protocols().contains(swap_protocol::PROTOCOL) {
        Ok(())
    } else {
        Err(WalletError::invalid("swap"))
    }
}

/// What a reconciliation's finish answers (Paykit spec 7.3; Dispatch spec 12.4).
#[derive(uniffi::Enum)]
pub enum ReconciliationFinish {
    /// This protocol's part of reconcile mode is over, or there was nothing to finish. Ask
    /// nothing. `report` is the reconciliation Paykit's finish ran, if any: its payments in
    /// doubt stay held, each on its own, until the user decides it
    /// (`resolveConfirmedAttempt`), when they choose to.
    Done {
        /// The reconciliation's report; `None` for the swap's finish and when nothing ran.
        report: Option<WalletReconciliation>,
    },
    /// Only this wallet's next receives are missing. Nothing ended: call again after the next
    /// `receive`, and show nothing. Where those reads may not be enough the call returns
    /// [`WalletError::RetryLater`] instead.
    Later,
}

impl From<paykit_sdk::ReconcileFinish> for ReconciliationFinish {
    fn from(finish: paykit_sdk::ReconcileFinish) -> Self {
        match finish {
            paykit_sdk::ReconcileFinish::Done(report) => Self::Done {
                report: report.map(Into::into),
            },
            paykit_sdk::ReconcileFinish::Later => Self::Later,
        }
    }
}

impl From<paykit_sdk::ReconcileReport> for WalletReconciliation {
    fn from(r: paykit_sdk::ReconcileReport) -> Self {
        Self {
            resolved: r.resolved.into_iter().map(Into::into).collect(),
            doubtful: r.doubtful.into_iter().map(Into::into).collect(),
            payer_skipped: r.payer_skipped,
        }
    }
}

/// Withdraw the `swap.commit`s a restore carried: a restored app never funds a swap committed
/// before its restore (`specs/swap/spec.md` Section 9.3). The restore runs it right after it
/// restored, and each load, each flush and the swap's end again, in case it stopped before.
/// Until its work is done the swap keeps `RESTORED_KEY`, and every queued commit came from the
/// backup, held or not. After that only a commit the restore holds goes, since reconcile mode
/// also follows a feed gap or a provider loss with no restore, whose commits Section 9.3 keeps.
/// The requests the backup brought are marked with it ([`crate::swap_requests`]).
pub(crate) async fn withdraw_swap_commits(
    app: &mut paykit_sdk::Paykit,
) -> Result<(), paykit_sdk::PaykitError> {
    use swap_protocol::{client, PROTOCOL};
    let swap = app.app_mut();
    let restored = swap
        .protocol_get(PROTOCOL, client::RESTORED_KEY)
        .await?
        .is_some();
    for queued in swap.queued_messages(PROTOCOL).await? {
        if queued.kind == "swap.commit" && (restored || queued.restore_held) {
            swap.withdraw_message(PROTOCOL, &queued.msg_id).await?;
        }
    }
    if restored {
        let mut done = crate::swap_requests::restored_writes(app).await?;
        done.push(client::end_restore());
        app.app_mut().protocol_commit(PROTOCOL, &done).await?;
    }
    Ok(())
}
