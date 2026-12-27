//! Payments under an Allowance for Kotlin and Swift: the executor, reservations and the ledger (Paykit spec 8.3).

use crate::{
    fixed, AllowanceHold, AllowanceUsage, DispatchAlarm, NativeWallet, PaymentResult, RequestId,
    WalletError,
};
use paykit_sdk::{ExecutorDecision, ExecutorPayOptions, PaymentEndpointIdentifier, UserConfirmed};
use std::sync::Arc;

/// Restrict the executor to one permitted endpoint after its eligibility checks.
pub(crate) fn allowance_route(
    endpoint: Option<&str>,
) -> Result<Option<ExecutorDecision>, WalletError> {
    let Some(value) = endpoint else {
        return Ok(None);
    };
    let id = PaymentEndpointIdentifier::new(value)
        .map_err(|_| WalletError::invalid("endpoint identifier"))?;
    Ok(Some(ExecutorDecision::Allow(
        ExecutorPayOptions::default().with_endpoint(id),
    )))
}

/// What confirming a resume binds, opaque to the host: pass it back unchanged with the
/// user's answer (Paykit spec 8.3, Resuming on confirmation).
#[derive(uniffi::Object)]
pub struct AllowanceResumeToken(pub(crate) paykit_sdk::AllowanceResumeOffer);

#[uniffi::export]
impl AllowanceResumeToken {
    /// The record key of the Allowance this resume is for (Paykit spec 8.3).
    pub fn record(&self) -> Vec<u8> {
        self.0.record.into()
    }
}

/// A resume the user can confirm after a restore (Paykit spec 8.3, Resuming on
/// confirmation).
#[derive(uniffi::Record)]
pub struct AllowanceResumeOffer {
    /// The Allowance record key.
    pub record: Vec<u8>,
    /// The usage the confirmation accepts: every attempt the ledger lists that isn't `done`
    /// is counted spent, for good once confirmed, and its obligation is never paid
    /// automatically again.
    pub usage: AllowanceUsage,
    /// The Allowance also waits for its own confirmation, after a restore that wasn't clean or
    /// a missed item: the prompt also says this app may not know of an end of the Allowance,
    /// and this one confirmation covers that too.
    pub confirms_allowance: bool,
    /// Pass back to `confirm_allowance_resume` once the user confirms.
    pub token: Arc<AllowanceResumeToken>,
}

/// Why no resume is offered (Paykit spec 8.3, Resuming on confirmation). The user can end
/// the Allowance and authorize a new one, and pay by hand meanwhile.
#[derive(Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ResumeUnavailable {
    /// No resume waits for the user's confirmation. This rules out only the resume
    /// prompt: the Allowance's own hold after a restore may still stand, so read the
    /// Allowance again and, where `confirmation_needed` is set, ask the user and call
    /// `confirm_allowance_executor` with the current hold.
    NotHeld,
    /// This app holds no verified executor state for the Allowance.
    NoExecutorState,
    /// The Allowance isn't active.
    Inactive,
    /// The Allowance record changed since the backup.
    GrantChanged,
    /// A provider loss came and this copy can't tell what was spent before it: it was
    /// restored and not resumed before the loss, or another copy was resumed after it.
    ProviderLoss,
    /// A recovery notice stands: the signer resolves it first.
    RecoveryNotice,
    /// A rollback alarm stands: the signer resolves it first.
    RollbackAlarm,
    /// The ledger shown isn't accepted as built on the backup's.
    LedgerNotAccepted,
    /// The wallet's complete history can't be read now: try again later.
    HistoryUnreadable,
    /// The payment method keeps no lasting history, so the Allowance can't pay
    /// automatically with it, restored or not: the user pays by hand.
    NoLastingLookups,
    /// The Allowance's usage can't be established now, so a confirmation would leave it
    /// unknown: try again later, pay by hand, or end the Allowance and authorize a new one.
    UsageNotEstablished,
    /// A reason this version of the bindings doesn't know.
    Other,
}

impl From<paykit_sdk::ResumeUnavailable> for ResumeUnavailable {
    fn from(why: paykit_sdk::ResumeUnavailable) -> Self {
        use paykit_sdk::ResumeUnavailable as R;
        match why {
            R::NotHeld => Self::NotHeld,
            R::NoExecutorState => Self::NoExecutorState,
            R::Inactive => Self::Inactive,
            R::GrantChanged => Self::GrantChanged,
            R::ProviderLoss => Self::ProviderLoss,
            R::RecoveryNotice => Self::RecoveryNotice,
            R::RollbackAlarm => Self::RollbackAlarm,
            R::LedgerNotAccepted => Self::LedgerNotAccepted,
            R::HistoryUnreadable => Self::HistoryUnreadable,
            R::NoLastingLookups => Self::NoLastingLookups,
            R::UsageNotEstablished => Self::UsageNotEstablished,
            _ => Self::Other,
        }
    }
}

/// Whether a resume is offered after a restore (Paykit spec 8.3, Resuming on confirmation).
#[derive(uniffi::Enum)]
pub enum AllowanceResume {
    /// Show the figures and ask the user to confirm them.
    Offered {
        /// The resume to confirm.
        offer: AllowanceResumeOffer,
    },
    /// None is offered now, for the reason named.
    NotOffered {
        /// Why.
        reason: ResumeUnavailable,
    },
}

impl From<paykit_sdk::AllowanceResume> for AllowanceResume {
    fn from(resume: paykit_sdk::AllowanceResume) -> Self {
        match resume {
            paykit_sdk::AllowanceResume::Offered(offer) => Self::Offered {
                offer: AllowanceResumeOffer {
                    record: offer.record.into(),
                    usage: AllowanceUsage::from(&offer.usage),
                    confirms_allowance: offer.confirms_allowance,
                    token: Arc::new(AllowanceResumeToken(*offer)),
                },
            },
            paykit_sdk::AllowanceResume::NotOffered(why) => Self::NotOffered { reason: why.into() },
            _ => Self::NotOffered {
                reason: ResumeUnavailable::Other,
            },
        }
    }
}

/// The outcome of `confirm_allowance_resume` (Paykit spec 8.3, Resuming on confirmation).
#[derive(uniffi::Enum)]
pub enum ResumeOutcome {
    /// Taken: the Allowance pays automatically again under every other check.
    Resumed,
    /// Nothing kept: something the offer binds changed. Show what stands now and ask again
    /// if it is an offer.
    Changed {
        /// What stands now.
        now: AllowanceResume,
    },
}

fn confirmed(user_confirmed: bool) -> Result<UserConfirmed, WalletError> {
    user_confirmed
        .then(UserConfirmed::new)
        .ok_or_else(|| WalletError::invalid("user_confirmed"))
}

#[uniffi::export]
impl NativeWallet {
    /// Pay an eligible one-time request under this app's accepted Allowance. The current
    /// grant, ledger, terms and complete payment-method history must authorize it. A missing
    /// payment lookup fails before journaling. The result carries the payment outcome or
    /// refusal. The opening claim, reservation and request association share one batch
    /// (Paykit spec 8.3). An endpoint restricts this payment to that identifier within the
    /// request and Allowance terms. If none matches, no other endpoint is used. While the
    /// Allowance or its ledger can't be read for now, it fails with nothing opened or paid
    /// (`RetryLater`, mostly `dispatch_unavailable`): make the same call after the next receive.
    /// Where only the last check before the payment starts can't read them, the attempt stays
    /// `Pending` instead, for `resume_payments` to settle.
    pub async fn pay_under_allowance(
        &self,
        id: RequestId,
        allowance: Vec<u8>,
        endpoint: Option<String>,
    ) -> Result<PaymentResult, WalletError> {
        let request = id.try_into()?;
        let allowance = fixed(allowance, "allowance")?;
        let route = allowance_route(endpoint.as_deref())?;
        let rail = self.rail();
        self.pay_with_wallet(move |app| {
            Box::pin(async move {
                if !rail.has_lookup() {
                    return Err(WalletError::PaymentMethodWithoutLookup);
                }
                let result = match route {
                    Some(choice) => {
                        app.pay_under_allowance_with(&request, &allowance, |_| {
                            std::future::ready(choice)
                        })
                        .await
                    }
                    None => app.pay_under_allowance(&request, &allowance).await,
                };
                Ok(result.into())
            })
        })
        .await
    }

    /// Complete this app's previously authorized first grant and record consent once it
    /// applies. Retry after a lost reply, including after reopening. A repeated call checks
    /// the current grant and ledger. A later consent hold requires confirmation. After a
    /// provider loss it answers `AllowanceNotResumedAfterRestore` until the user confirms a
    /// resume (`allowance_resume`), and where none is offered (Paykit spec 8.3).
    pub async fn resume_allowance_executor(&self, record: Vec<u8>) -> Result<(), WalletError> {
        let record = fixed(record, "record")?;
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.resume_allowance_executor(&record).await?) })
        })
        .await
    }

    /// Renew this app's previously approved execution after the user confirms the displayed
    /// counterparty, terms and executor under this exact hold. A newer hold requires fresh
    /// confirmation. If the ledger cannot yet be verified, retry with the same confirmed hold.
    /// After a provider loss the user confirms a resume instead (`confirm_allowance_resume`),
    /// which covers this confirmation too (Paykit spec 8.3).
    pub async fn confirm_allowance_executor(
        &self,
        hold: Arc<AllowanceHold>,
        user_confirmed: bool,
    ) -> Result<(), WalletError> {
        let consent = confirmed(user_confirmed)?;
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.confirm_allowance_executor(&hold.0, consent).await?) })
        })
        .await
    }

    /// Whether this app, restored or after a provider loss, can resume automatic payment under
    /// the Allowance at `record` on its user's confirmation, with the figures to show, or why
    /// not. Reads its own `identity.json`, the Allowance record and its ledger afresh (Paykit
    /// spec 8.3, Resuming on confirmation). It writes only what any read of the Allowance writes:
    /// the clean-up of ledger preparations found refused or never sent, a rollback alarm, and the
    /// end of a resume confirmed since the restore that it finds behind the ledger, so the
    /// Allowance's view names a resume needed again. Beside a complete history with no resume
    /// confirmed since the restore, it first checks Resuming the same executor: an ordinary
    /// recording read of the ledger, which can change the stored executor checkpoint and keep the
    /// payments it sees made. The read of the checkpoint a confirmation would keep keeps only
    /// that an obligation is settled, where it reads its claim so.
    /// Where the offer would also confirm the Allowance, it refuses as
    /// `confirm_allowance_executor` refuses from local state, such as `PayerPassOwed` before the
    /// first reconcile after the restore.
    pub async fn allowance_resume(&self, record: Vec<u8>) -> Result<AllowanceResume, WalletError> {
        let record = fixed(record, "record")?;
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.allowance_resume(&record).await?.into()) })
        })
        .await
    }

    /// Take the user's confirmation of a resume offer, passing its `token` unchanged. Every
    /// condition is read again; if anything the offer binds changed, nothing is kept and
    /// the answer is `Changed` with what stands now. Where the offer `confirms_allowance`,
    /// the same confirmation lifts the Allowance's hold after the restore. After a provider
    /// loss it writes the grant and the ledger again: after a lost answer, call it again with
    /// the same `token` (Paykit spec 8.3, Resuming on confirmation, After provider loss).
    pub async fn confirm_allowance_resume(
        &self,
        token: Arc<AllowanceResumeToken>,
        user_confirmed: bool,
    ) -> Result<ResumeOutcome, WalletError> {
        let consent = confirmed(user_confirmed)?;
        let own = self.transport.clone();
        self.with_wallet(move |app| {
            Box::pin(async move {
                let call = app.confirm_allowance_resume(&token.0, consent);
                let call = async { Ok(call.await?) };
                let outcome = crate::wallet::endable(&own, call, |_| false).await?;
                Ok(match outcome {
                    paykit_sdk::ResumeOutcome::Resumed => ResumeOutcome::Resumed,
                    paykit_sdk::ResumeOutcome::Changed(now) => {
                        ResumeOutcome::Changed { now: now.into() }
                    }
                    // An outcome these bindings don't know is never reported as a
                    // resume: the host reads what stands now and asks again.
                    _ => ResumeOutcome::Changed {
                        now: AllowanceResume::NotOffered {
                            reason: ResumeUnavailable::Other,
                        },
                    },
                })
            })
        })
        .await
    }

    /// Return the Dispatch alarm that stopped this wallet after an Allowance ledger rollback.
    /// Show that payments are paused and why (Paykit spec 8.3, Dispatch spec 10.1). The alarm
    /// survives reopening, and ends in the receive that follows the later generation the
    /// signer publishes (`AccountEvent::AlarmEnded`).
    pub async fn ledger_alarm(&self) -> Result<Option<DispatchAlarm>, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                // Local inspection reloads a failed commit without handing duties to the host.
                app.app_mut().pending_duty_events().await?;
                Ok(app.ledger_alarm().map(Into::into))
            })
        })
        .await
    }
}
