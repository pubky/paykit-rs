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
    /// Return the outcomes and payments still in doubt (Paykit spec 7.3).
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
    /// already have paid. A paid decision also updates the payer's activity record.
    /// If the claim has lost the attempt, only an open restored handoff can still be
    /// resolved as paid or failed. Call it only with the user's answer (Paykit spec 7.2, 7.3).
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

    /// End reconciliation after the user reviewed the restored wallet and confirmed
    /// (Dispatch spec 8.3, 12.4 step 2.4). It runs Paykit's own end steps, then ends
    /// reconcile mode, with the user's confirmation where the client refuses a protocol's
    /// own end for now, as while the continuity is unverified or after a restore whose own
    /// checks aren't done yet. Paykit's restore-held messages aren't among those steps: a
    /// later `receive` decides them.
    ///
    /// In a wallet that runs `swap` it is the same one operation as
    /// [`Self::end_swap_reconciliation`]: Paykit's steps, then the swap's, then the end of
    /// reconcile mode for both, so either call alone finishes both, and the host's own swap
    /// steps come before either. A call stopped before its last write leaves reconcile mode
    /// on: make it again. While the restore question is open it is refused
    /// (`RestoreQuestionOpen`), even once reconcile mode ended.
    pub async fn end_confirmed_reconciliation(&self) -> Result<(), WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                if app.app().protocols().contains(swap_protocol::PROTOCOL) {
                    return confirmed_end_with_swap(app).await;
                }
                Ok(app.end_reconcile(paykit_sdk::UserConfirmed::new()).await?)
            })
        })
        .await
    }

    /// End reconciliation in a wallet that runs `swap`, once the host has done that
    /// protocol's restore steps and the user confirmed: it read `swap.swaps` and the swaps'
    /// claims and marked uncertain any own attempt missing from its journal
    /// (`specs/swap/spec.md` Section 9.3), through `swap_records`, `swap_read_record` and
    /// `swap_held`. It is the same one operation as [`Self::end_confirmed_reconciliation`]:
    /// Paykit's own end steps, then the swap's, then the end of reconcile mode for both, with
    /// the user's confirmation where the client refuses a protocol's own end for now. Either
    /// call alone finishes both.
    ///
    /// The swap's steps settle what the restore held of its messages, as Section 9.3 says: each
    /// `swap.commit` from before the restore is withdrawn, if the restore or a load didn't
    /// withdraw it already (`withdraw_swap_commits`), and so is each held `swap.status_request`
    /// and `swap.list_request` that Section 6 doesn't keep open, such as one for a compacted
    /// record. The next flush sends the other held requests, with the reply grant written first
    /// only where a record read then shows a swap that still needs the provider, and never for one
    /// the user blocked. Every step is safe to run again: a call stopped before its last write
    /// leaves reconcile mode on, and is made again. Outside reconcile mode, with nothing the
    /// restore held, it changes nothing. While the restore question is open
    /// (`RestoreQuestionOpen`) or a provider loss's evidence upload is owed it is refused before
    /// it changes anything. A wallet that doesn't run `swap` refuses it as invalid input.
    pub async fn end_swap_reconciliation(&self) -> Result<(), WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                if !app.app().protocols().contains(swap_protocol::PROTOCOL) {
                    return Err(WalletError::invalid("swap"));
                }
                confirmed_end_with_swap(app).await
            })
        })
        .await
    }

    /// Finish Paykit's reconciliation by itself where nothing needs the user (Paykit spec
    /// 7.3; Dispatch spec 12.4). It reconciles, as [`Self::reconcile`] does, and ends
    /// Paykit's part of reconcile mode with no confirmation. Call it after each `receive`
    /// while a restore is unfinished:
    ///
    /// - `Done`: Paykit's part is over; ask nothing. Payments resume once every protocol the
    ///   wallet runs has finished (a wallet that runs `swap` also calls
    ///   [`Self::finish_swap_reconciliation`]). Payments in doubt don't hold it: each stays
    ///   held on its own until the user decides it. The report it carries lists them, for
    ///   information, a one-time request's row and a Billing Period's view show their own
    ///   (`MayBePaid`, `may_be_paid`), and [`Self::reconcile`] lists the ones in doubt again.
    /// - `Later`: only this wallet's next reads are missing: the restore's first read, a
    ///   read to the end of the feed, the records still listing, or a provider loss's
    ///   evidence upload. The call makes none of these reads itself. Nothing ended; call
    ///   again after the next `receive`, show nothing.
    /// - `NeedsUser`: the restore question, unverified continuity, a record sealed under a
    ///   key not held, or checks the client says only the user's decision ends. Show it. The
    ///   restore question is answered first ([`Self::confirm_restored_registrations`]), as the
    ///   confirmed end refuses while it is open; answer anything else with the confirmed end:
    ///   [`Self::end_confirmed_reconciliation`].
    ///
    /// Transport, store and service failures stay errors, never `Later`, and so does a
    /// stopped wallet's refusal: an alarm, this app removed or having left, the account gone,
    /// or a recovery the provider requires. [`WalletError::RetryLater`] also says that the
    /// next reads may not be enough, as while the signer still has to store a scope key or
    /// the own directory entry doesn't verify: nothing ended and there is nothing to ask, so
    /// call again after a later `receive`.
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

    /// Finish `swap` reconciliation by itself where nothing needs the user (`specs/swap/spec.md`
    /// Section 9.3; Dispatch spec 12.4). The host's own restore steps come first, as for
    /// [`Self::end_swap_reconciliation`]: it read `swap.swaps` and the swaps' claims and
    /// marked uncertain any own attempt missing from its journal. The call first judges the
    /// state as `finish_reconciliation` does; only when nothing holds the end does it end
    /// `swap`'s part of reconcile mode with no confirmation, and then settle the messages the
    /// restore held, as `end_swap_reconciliation` does:
    ///
    /// - `Done`: `swap`'s part is over and its held messages are settled; show nothing. Until
    ///   the host has seen it, it calls again, even once reconcile mode is over: a call
    ///   stopped between the end and the messages finishes them then.
    /// - `Later`: only this wallet's next reads are missing: the restore's first read, a
    ///   read to the end of the feed, a listing, or a provider loss's evidence upload.
    ///   Nothing changed; call again after the next `receive`.
    /// - `NeedsUser`: the restore question, unverified continuity, the certificate lacking
    ///   `swap` or its key, a `swap.swaps` record sealed under a key not held, or checks the
    ///   client says only the user's decision ends. It carries no report. Nothing ended;
    ///   answer it as `finish_reconciliation`'s, with `end_swap_reconciliation` as the
    ///   confirmed end.
    ///
    /// Its errors are `finish_reconciliation`'s, [`WalletError::RetryLater`] included. A
    /// wallet that doesn't run `swap` refuses it as invalid input.
    pub async fn finish_swap_reconciliation(&self) -> Result<ReconciliationFinish, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                require_swap(app)?;
                // The one judge of every protocol's end, before anything changes (Paykit spec
                // 7.3; Dispatch spec 12.4).
                if let Some(held) = app
                    .protocol_reconcile_held("swap", swap_protocol::collection::SWAPS)
                    .await?
                {
                    return Ok(held.into());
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

/// The confirmed end of a wallet that runs Paykit and `swap` (Dispatch spec 8.3, 12.4 step
/// 2.4): the user's confirmation ends reconcile mode for every protocol at once, so both
/// protocols' own steps run first, in one operation, and the end is its last write.
async fn confirmed_end_with_swap(app: &mut paykit_sdk::Paykit) -> Result<(), WalletError> {
    use pubky_dispatch_client::app::{AppError, RecoveryStep, Refusal};
    // Reload what a failed commit may have left stale before reading anything.
    app.app_mut().pending_duty_events().await?;
    // The first read after the restore settles the restore question and the receive key
    // before anything ends reconcile mode (Dispatch spec 12.4).
    app.read_first_after_restore().await?;
    if !app.app().restore_question().is_empty() {
        return Err(WalletError::RestoreQuestionOpen);
    }
    // A provider loss's evidence upload goes before every other write (Dispatch spec 12.6),
    // so the end would be refused after the steps: refuse first.
    let upload_owed = app
        .app()
        .recovery_info()
        .await?
        .is_some_and(|info| info.step <= RecoveryStep::Upload);
    if upload_owed {
        return Err(AppError::Refused(Refusal::NotNow(
            "a provider loss's evidence upload is owed".into(),
        ))
        .into());
    }
    app.prepare_end_reconcile().await?;
    settle_swap_held(app).await?;
    app.end_reconcile_every_protocol(paykit_sdk::UserConfirmed::new())
        .await?;
    crate::swap_requests::end_restored(app).await?;
    Ok(())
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
    /// Only this wallet's next reads are missing. Nothing ended: call again after the next
    /// `receive`, and show nothing. Where those reads may not be enough the call returns
    /// [`WalletError::RetryLater`] instead.
    Later,
    /// Something only the user can decide. Reconcile mode goes on, though Paykit's own steps
    /// before the end may have run, which the confirmed call runs again: show it, then finish
    /// with the user's answer through that call, an open restore question answered first.
    NeedsUser {
        /// What to show.
        needs: ReconciliationNeeds,
    },
}

/// Why a `NeedsUser` finish needs the user (Dispatch spec 8.3, 12.4), for the status the host
/// shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ReconciliationCause {
    /// The restore question is open: ask it first (`confirmRestoredRegistrations`).
    RestoreQuestion,
    /// The continuity can't be verified: only the user's decision ends reconcile mode.
    ContinuityUnverified,
    /// A payment record is sealed under a scope key this wallet doesn't hold, so what it says
    /// of a payment can't be read.
    RecordAwaitsKey,
    /// The restore's own checks aren't done although the wallet read everything there is:
    /// only the user's decision ends reconcile mode.
    ChecksUnfinished,
    /// The wallet's certificate lacks `swap`, or the wallet holds no current key of it.
    SwapKeyNotHeld,
    /// A `swap.swaps` record is sealed under a scope key this wallet doesn't hold.
    SwapRecordAwaitsKey,
    /// A cause these bindings don't know.
    Unknown,
}

impl From<paykit_sdk::ReconcileWait> for ReconciliationCause {
    fn from(cause: paykit_sdk::ReconcileWait) -> Self {
        use paykit_sdk::ReconcileWait as W;
        match cause {
            W::RestoreQuestion => Self::RestoreQuestion,
            W::ContinuityUnverified => Self::ContinuityUnverified,
            W::RecordAwaitsKey => Self::RecordAwaitsKey,
            W::ClientHolds => Self::ChecksUnfinished,
            W::ProtocolKeyNotHeld => Self::SwapKeyNotHeld,
            W::ProtocolRecordAwaitsKey => Self::SwapRecordAwaitsKey,
            _ => Self::Unknown,
        }
    }
}

/// What a `NeedsUser` finish asks the user about.
#[derive(uniffi::Record)]
pub struct ReconciliationNeeds {
    /// Why it needs the user.
    pub cause: ReconciliationCause,
    /// The reconciliation's report, with the payments in doubt. `None` when the restore
    /// question stopped it before it ran, and for the swap's finish.
    pub report: Option<WalletReconciliation>,
    /// The restore question is open: ask it first (`confirmRestoredRegistrations`).
    pub restore_question: bool,
    /// The continuity can't be verified: only the user's decision ends reconcile mode.
    pub continuity_unverified: bool,
}

impl From<paykit_sdk::ReconcileFinish> for ReconciliationFinish {
    fn from(finish: paykit_sdk::ReconcileFinish) -> Self {
        match finish {
            paykit_sdk::ReconcileFinish::Done(report) => Self::Done {
                report: report.map(Into::into),
            },
            paykit_sdk::ReconcileFinish::Later => Self::Later,
            paykit_sdk::ReconcileFinish::NeedsUser(needs) => Self::NeedsUser {
                needs: ReconciliationNeeds {
                    cause: needs.cause.into(),
                    report: needs.report.map(Into::into),
                    restore_question: needs.restore_question,
                    continuity_unverified: needs.continuity_unverified,
                },
            },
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
