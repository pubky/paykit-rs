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
        self.with_wallet(move |app| Box::pin(async move { Ok(app.reconcile().await?.into()) }))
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
        self.with_wallet(|app| {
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
    /// on: make it again.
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
    /// The swap's steps settle what the restore held of its messages, as Section 9.3 says:
    /// each held `swap.status_request` and `swap.list_request` is released without its reply
    /// grant, which only a record showing a funded swap in progress brings back, and each
    /// `swap.commit` the restore held is withdrawn, if the restore or a load in reconcile
    /// mode didn't withdraw it already (`withdraw_swap_commits`); one it didn't hold that
    /// both stores owed stays if the restore stopped before withdrawing it. Every step is
    /// safe to run again: a call stopped before its last write leaves reconcile mode on, and
    /// is made again. Outside reconcile mode, with nothing the restore held, it changes
    /// nothing. While the restore question is open (`RestoreQuestionOpen`) or a provider
    /// loss's evidence upload is owed it is refused before it changes anything. A wallet
    /// that doesn't run `swap` refuses it as invalid input.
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
    /// Paykit's part of reconcile mode with no confirmation when nothing is in doubt. Call it
    /// after each `receive` while a restore is unfinished:
    ///
    /// - `Done`: Paykit's part is over; show nothing. Payments resume once every protocol
    ///   the wallet runs has finished (a wallet that runs `swap` also calls
    ///   [`Self::finish_swap_reconciliation`]).
    /// - `Later`: the checks aren't done yet. Nothing ended; call again after a later
    ///   `receive` and show nothing.
    /// - `NeedsUser`: a payment in doubt, the restore question still open, or continuity that
    ///   can't be verified. Show it as a reconciliation is shown today, then finish with the
    ///   user's answer: [`Self::end_confirmed_reconciliation`].
    ///
    /// Transport, store and service failures stay errors, never `Later`.
    pub async fn finish_reconciliation(&self) -> Result<ReconciliationFinish, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.finish_reconcile().await?.into()) })
        })
        .await
    }

    /// Finish `swap` reconciliation by itself where nothing needs the user (`specs/swap/spec.md`
    /// Section 9.3; Dispatch spec 12.4). The host's own restore steps come first, as for
    /// [`Self::end_swap_reconciliation`]: it read `swap.swaps` and the swaps' claims and
    /// marked uncertain any own attempt missing from its journal. The call then settles the
    /// messages the restore held, as `end_swap_reconciliation` does, and ends `swap`'s part
    /// of reconcile mode with no confirmation:
    ///
    /// - `Done`: `swap`'s part is over; show nothing.
    /// - `Later`: the restore's own checks, or a provider loss's evidence upload, aren't done
    ///   yet. Nothing ended; call again after a later `receive`. What it settled of the held
    ///   messages stays settled.
    /// - `NeedsUser`: the restore question is open, or the continuity can't be verified; it
    ///   carries no report. Finish with the user's answer: `end_swap_reconciliation`.
    ///
    /// A wallet that doesn't run `swap` refuses it as invalid input.
    pub async fn finish_swap_reconciliation(&self) -> Result<ReconciliationFinish, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                require_swap(app)?;
                let guard = match swap_end_guard(app).await {
                    Ok(guard) => guard,
                    Err(error) => return swap_finish_refused(app, error),
                };
                match guard {
                    SwapGuard::QuestionOpen => return Ok(swap_needs_user(app, true)),
                    SwapGuard::UploadOwed => return Ok(ReconciliationFinish::Later),
                    SwapGuard::Clear => {}
                }
                if let Err(error) = settle_swap_held(app).await {
                    return swap_finish_refused(app, error);
                }
                match app
                    .app_mut()
                    .end_reconcile_for(swap_protocol::PROTOCOL)
                    .await
                {
                    Ok(_) => Ok(ReconciliationFinish::Done),
                    Err(error) => swap_finish_refused(app, error.into()),
                }
            })
        })
        .await
    }
}

/// The confirmed end of a wallet that runs Paykit and `swap` (Dispatch spec 8.3, 12.4 step
/// 2.4): the user's confirmation ends reconcile mode for every protocol at once, so both
/// protocols' own steps run first, in one operation, and the end is its last write.
async fn confirmed_end_with_swap(app: &mut paykit_sdk::Paykit) -> Result<(), WalletError> {
    use pubky_dispatch_client::app::{AppError, Refusal};
    match swap_end_guard(app).await? {
        SwapGuard::Clear => {}
        SwapGuard::QuestionOpen => return Err(WalletError::RestoreQuestionOpen),
        SwapGuard::UploadOwed => {
            return Err(AppError::Refused(Refusal::NotNow(
                "a provider loss's evidence upload is owed".into(),
            ))
            .into())
        }
    }
    app.prepare_end_reconcile().await?;
    settle_swap_held(app).await?;
    app.end_reconcile_every_protocol(paykit_sdk::UserConfirmed::new())
        .await?;
    Ok(())
}

/// Whether a wallet that runs `swap` may run its end steps now ([`swap_end_guard`]).
enum SwapGuard {
    /// The steps may run.
    Clear,
    /// The restore question is open: nothing was changed.
    QuestionOpen,
    /// A provider loss's evidence upload is owed, which goes before every other write
    /// (Dispatch spec 12.6), so the end would be refused after the steps: nothing was
    /// changed.
    UploadOwed,
}

/// The checks before a wallet that runs `swap` runs its end steps: after the first read
/// since the restore, which settles the restore question and the receive key before
/// anything ends reconcile mode (Dispatch spec 12.4), the question and an owed evidence
/// upload stop it before anything changes.
async fn swap_end_guard(
    app: &mut paykit_sdk::Paykit,
) -> Result<SwapGuard, paykit_sdk::PaykitError> {
    use pubky_dispatch_client::app::RecoveryStep;
    // Reload what a failed commit may have left stale before reading anything.
    app.app_mut().pending_duty_events().await?;
    app.read_first_after_restore().await?;
    if !app.app().restore_question().is_empty() {
        return Ok(SwapGuard::QuestionOpen);
    }
    let upload_owed = app
        .app()
        .recovery_info()
        .await?
        .is_some_and(|info| info.step <= RecoveryStep::Upload);
    Ok(if upload_owed {
        SwapGuard::UploadOwed
    } else {
        SwapGuard::Clear
    })
}

/// The swap's own restore steps (`specs/swap/spec.md` Section 9.3): each `swap.commit` the
/// restore held is withdrawn, and each held `swap.status_request` and `swap.list_request`
/// is released without its reply grant. They go by what the restore still holds of the
/// swap's messages, so they run again harmlessly.
pub(crate) async fn settle_swap_held(
    app: &mut paykit_sdk::Paykit,
) -> Result<(), paykit_sdk::PaykitError> {
    withdraw_swap_commits(app, false).await?;
    let swap = app.app_mut();
    let held = swap.restore_held_messages(swap_protocol::PROTOCOL).await?;
    for queued in swap.queued_messages(swap_protocol::PROTOCOL).await? {
        let request = matches!(
            queued.kind.as_str(),
            "swap.status_request" | "swap.list_request"
        );
        if request && held.contains(&queued.msg_id) {
            swap.release_restore_hold(
                swap_protocol::PROTOCOL,
                &queued.msg_id,
                pubky_dispatch_client::app::ReplyGrantOnRelease::Withheld,
            )
            .await?;
        }
    }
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

/// The answer of [`NativeWallet::finish_swap_reconciliation`] for `error`: a refusal for
/// now is `Later`, or the user's when it comes of the continuity or the restore question;
/// anything else stays an error.
fn swap_finish_refused(
    app: &paykit_sdk::Paykit,
    error: paykit_sdk::PaykitError,
) -> Result<ReconciliationFinish, WalletError> {
    use paykit_sdk::PaykitError;
    use pubky_dispatch_client::app::{AppError, Refusal};
    match &error {
        PaykitError::Refused(paykit_sdk::Refusal::NotNow(_)) => Ok(ReconciliationFinish::Later),
        PaykitError::Client(AppError::Refused(Refusal::RestoreQuestionOpen)) => {
            Ok(swap_needs_user(app, true))
        }
        PaykitError::Client(AppError::Refused(Refusal::NotNow(_))) => {
            Ok(if app.app().chain_gap() {
                swap_needs_user(app, false)
            } else {
                ReconciliationFinish::Later
            })
        }
        _ => Err(error.into()),
    }
}

/// `NeedsUser` for the swap's end, as the client stands now: it carries no report.
fn swap_needs_user(app: &paykit_sdk::Paykit, restore_question: bool) -> ReconciliationFinish {
    ReconciliationFinish::NeedsUser {
        needs: ReconciliationNeeds {
            report: None,
            restore_question: restore_question || !app.app().restore_question().is_empty(),
            continuity_unverified: app.app().chain_gap(),
        },
    }
}

/// What a reconciliation's finish answers (Paykit spec 7.3; Dispatch spec 12.4).
#[derive(uniffi::Enum)]
pub enum ReconciliationFinish {
    /// This protocol's part of reconcile mode is over, or there was nothing to finish. Show
    /// nothing.
    Done,
    /// The checks aren't done yet. Nothing ended: call again after a later `receive`, and
    /// show nothing.
    Later,
    /// Something only the user can decide. Nothing ended: show it, then finish with the
    /// user's answer through the confirmed call.
    NeedsUser {
        /// What to show.
        needs: ReconciliationNeeds,
    },
}

/// What a `NeedsUser` finish asks the user about.
#[derive(uniffi::Record)]
pub struct ReconciliationNeeds {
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
            paykit_sdk::ReconcileFinish::Done => Self::Done,
            paykit_sdk::ReconcileFinish::Later => Self::Later,
            paykit_sdk::ReconcileFinish::NeedsUser(needs) => Self::NeedsUser {
                needs: ReconciliationNeeds {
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
/// before its restore (`specs/swap/spec.md` Section 9.3). The restore runs it with `all` set,
/// right after it restored, when every queued commit came from the backup, held or not. Each
/// load in reconcile mode, and the swap's confirmed end, run it again without `all`, in case
/// the restore stopped before it: then only the commits the restore held, since reconcile mode also follows a feed gap or a
/// provider loss with no restore, whose commits Section 9.3 keeps. A commit the restore
/// didn't hold that both stores still owed is left by a restore stopped before this ran.
pub(crate) async fn withdraw_swap_commits(
    app: &mut paykit_sdk::Paykit,
    all: bool,
) -> Result<(), paykit_sdk::PaykitError> {
    let swap = app.app_mut();
    for queued in swap.queued_messages(swap_protocol::PROTOCOL).await? {
        if queued.kind == "swap.commit" && (all || queued.restore_held) {
            swap.withdraw_message(swap_protocol::PROTOCOL, &queued.msg_id)
                .await?;
        }
    }
    Ok(())
}
