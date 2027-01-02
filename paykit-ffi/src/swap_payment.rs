//! Paying a Paykit attempt with a swap (`specs/v0.2/capabilities-and-routing.md` Section 4.2):
//! open the attempt before the commit, fund the swap only on its own record's evidence, and
//! fail the attempt only on proof that nothing was funded. The host names the attempt; which
//! swap it is, and every deadline, comes from what these calls keep and the swap's record.

use crate::error::{
    own_failure, SWAP_NOT_FUNDABLE, SWAP_QUOTE_USED, SWAP_RECORD_UNREADABLE, SWAP_RESOLVED,
};
use crate::swap::{
    disputed, fresh_at, funding_deadline_ms, funding_evidence, has_record, later, other_identity,
    quote_of, reconciling, refuse_blocked, refused_now, runs_swap, signed_quote, takes_quote,
    target, write_record,
};
use crate::swap_requests::{deleted, may_lack, pair_doubted, trusted_record};
use crate::{
    fixed, Amount, BillingPeriod, NativeWallet, PaymentDecision, PaymentOptions, PaymentOutcome,
    PaymentResult, RequestId, SwapWrite, WalletError,
};
use paykit_lib::{periods::PeriodRef, AttemptId, PaymentAmount};
use paykit_sdk::{
    orphan_floor_s, CommitOutcome, HistoryWork, NotNowReason, PayOptions, PayOutcome, Paykit,
    PaykitError, PaymentView, Rail, RailDeclaration, Refusal, RequestRef, Stage, StagedAttempt,
    UnrequestedPayment, PRE_HANDOFF_BUDGET_MS,
};
use pubky_dispatch_client::app::{
    KeptBatchDrop, KeptBatchStatus, LocalWrite, RecordContent, SharedRecord,
};
use pubky_dispatch_core::enc::{b64, hash, pubky_id, unb64};
use pubky_dispatch_core::message::{Message, Sender};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use swap_protocol::kinds::{self, Chained, Commit, Contract, Dir, Kind, Quote, RefusalCode};
use swap_protocol::record::{KeptMessage, SwapRecord};
use swap_protocol::PROTOCOL;

/// The seconds a block is counted at in an attempt's horizon: one and a half times the mean.
const HORIZON_BLOCK_S: u64 = 900;
/// The seconds a block is counted at in an invoice's remaining life (swap spec Section 5).
const INVOICE_BLOCK_S: u64 = 600;
/// A satoshi in a [`paykit_lib::Decimal`]'s scaled units of 10^-18.
const SAT_SCALED: u128 = 10_000_000_000;

/// The payment a swap makes.
#[derive(uniffi::Enum)]
pub enum SwapPayment {
    /// A one-time request, as `pay_request` pays it.
    Request {
        /// The request.
        id: RequestId,
        /// The user's choices.
        options: PaymentOptions,
    },
    /// A Billing Period the user pays by hand, as `pay_period` pays it.
    Period {
        /// The recurring request.
        id: RequestId,
        /// The period.
        period: BillingPeriod,
        /// The user's choices.
        options: PaymentOptions,
    },
    /// A payment without a request, as `pay_without_request` makes it.
    WithoutRequest {
        /// The payee.
        payee: Vec<u8>,
        /// The amount.
        amount: Amount,
        /// The user's choices.
        options: PaymentOptions,
    },
}

/// How [`NativeWallet::swap_open_payment`] went.
#[derive(uniffi::Record)]
pub struct SwapOpening {
    /// The payment's result: `Pending` for an attempt that waits for its swap.
    pub result: PaymentResult,
    /// That attempt, with what the swap's record names of it; `None` when none waits.
    pub attempt: Option<SwapAttempt>,
}

/// The attempt a swap pays, for the record's `paykit` member (`specs/swap/spec.md` Section 6).
#[derive(uniffi::Record)]
pub struct SwapAttempt {
    /// `attempt_id`.
    pub attempt_id: String,
    /// `claim_key`.
    pub claim_key: String,
    /// The payee's Payment Endpoint Payload for the endpoint the quote delivers to: the
    /// address a reverse swap's `pay_to` names, or what the payee's invoice comes from.
    pub payload: String,
}

/// The lockup of a submarine swap, built and signed by the host and not yet broadcast.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct SwapLockup {
    /// Its txid, in lowercase hex.
    pub txid: String,
    /// When the payee's invoice expires, in Unix seconds, as the host decoded it.
    pub invoice_expires_at_s: u64,
}

/// How a call that ends an attempt's wait ended.
#[derive(uniffi::Enum)]
pub enum SwapFunding {
    /// The payment method was called to fund the swap: `outcome` is the payment's, `Pending`
    /// until the swap completes, and also when the wallet stopped before it could tell.
    Funded {
        /// The payment's outcome.
        outcome: PaymentOutcome,
    },
    /// Nothing was funded and nothing will be: the attempt ended, and a record that holds the
    /// swap's contract holds `unfunded`. `outcome` is `Pending` while the attempt's end still
    /// has to reach its claim, which `resume_payments` finishes.
    Unfunded {
        /// The payment's outcome.
        outcome: PaymentOutcome,
    },
    /// The write would change a member of the record set once: nothing was funded by this call.
    /// Stop acting on the swap and tell the user.
    Conflict {
        /// The member.
        member: String,
    },
}

/// The swap an attempt was opened for, kept in swap's local state under [`attempt_key`].
#[derive(Serialize, Deserialize)]
struct Link {
    /// The provider's identity, base64url.
    provider: String,
    quote_id: String,
    /// The quote's hash, base64url: the terms the attempt's horizon was computed from.
    quote: String,
}

const ATTEMPT: &[u8] = b"attempt/";
const COMMITTING: &[u8] = b"committing/";
const COMMITTED: &[u8] = b"committed/";

fn attempt_key(attempt: &AttemptId) -> Vec<u8> {
    [ATTEMPT, attempt.to_text().as_bytes()].concat()
}

/// Where the batch that writes an attempt's commit is named while it may still land.
pub(crate) fn marker_key(attempt: &AttemptId) -> Vec<u8> {
    [COMMITTING, attempt.to_text().as_bytes()].concat()
}

/// Where the hash of the commit written for an attempt is kept, once its batch applied: it
/// names the attempt's swap in a record rebuilt from the provider's listing, which names no
/// attempt (swap spec Section 9.3). While it is kept, a missing contract proves nothing on a
/// record a provider loss may have overtaken.
fn committed_key(attempt: &AttemptId) -> Vec<u8> {
    [COMMITTED, attempt.to_text().as_bytes()].concat()
}

/// What the batch that writes the commit `hash` for `attempt` leaves here once it applied.
pub(crate) fn landed(attempt: &AttemptId, hash: &[u8; 32]) -> [LocalWrite; 2] {
    [
        LocalWrite::Delete {
            key: marker_key(attempt),
        },
        LocalWrite::Put {
            key: committed_key(attempt),
            value: hash.to_vec(),
        },
    ]
}

#[uniffi::export]
impl NativeWallet {
    /// Open the Paykit attempt a swap will pay, before its commit
    /// (`specs/v0.2/capabilities-and-routing.md` Section 4.2 item 1). `quote` is the checked
    /// quote's frame, as the swap's record keeps it. The attempt is written with the horizon
    /// the quote's terms ask for, counted from the service's time read by this call, and waits:
    /// the outcome is `Pending`, and nothing is paid.
    ///
    /// The payment goes to the endpoint the quote delivers to, `options.endpoint` when given
    /// must be that one. A submarine quote's `amount_sat` is the payment's exact amount; a
    /// reverse one's is larger, by the claim fee budget its claim spends beside the payee's
    /// exact output (`specs/swap/spec.md` Section 7.1). The payment's amount is what the
    /// method transfers, whole satoshis: where the user confirmed another transfer than asked
    /// (`options.confirmed_refusals`), that one. Another amount, or one the method couldn't
    /// tell, ends the attempt with nothing paid.
    ///
    /// Then write the attempt into the record's `paykit` and call `swap_commit`. After
    /// a crash, `payments` lists an attempt that still waits with `commit_pending`; one no
    /// commit was made for is ended with `swap_fail_payment`.
    ///
    /// Refused as invalid input for a quote that doesn't read or isn't for this wallet, and for
    /// one [`Self::swap_quote`] wouldn't answer: one that has ended, that lasts more than 300
    /// seconds from its `created_at` or was signed more than 5 minutes from the service's time,
    /// or whose timeout, confirmations or `fund_within_secs` are out of bounds
    /// (`specs/swap/spec.md` Section 5); with `dispatch_client_hold` while the wallet
    /// reconciles; with `swap_quote_used` when a record for the quote exists, which may be of a
    /// commit whose answer was lost; with `counterparty_blocked` for a provider the user blocked.
    ///
    /// While an attempt opened for the request, or for the quote, still waits for its swap, an
    /// ended quote isn't refused: `result` holds `payment_in_progress`, as for a repeat before
    /// the quote ended, and `payments` lists the attempt.
    pub async fn swap_open_payment(
        &self,
        quote: String,
        payment: SwapPayment,
    ) -> Result<SwapOpening, WalletError> {
        let quote = signed_quote(&quote).ok_or_else(|| WalletError::invalid("quote"))?;
        let (quote, created_at) = quote;
        let payment = Opening::new(payment, &quote.body.to)?;
        let rail = self.rail();
        self.once_looked_up(payment.to_look_up(), move |app| {
            Box::pin(async move {
                if !rail.has_lookup() {
                    return Err(WalletError::PaymentMethodWithoutLookup);
                }
                app.app_mut().pending_duty_events().await?;
                runs_swap(app)?;
                if app.app().reconcile_mode() {
                    return Err(reconciling());
                }
                let (payee, request, period, options) = payment.pays();
                app.look_payee_up(payee, request, period, options).await?;
                app.read_first_after_restore().await?;
                let provider = other_identity(app, &pubky_id(&quote.from))?;
                if quote.to != app.app().identity() {
                    return Err(WalletError::invalid("quote"));
                }
                refuse_blocked(app, &provider).await?;
                // The read also verifies the service's time the horizon counts from.
                if has_record(app, &target(&provider, &quote.body.quote_id)?).await? {
                    return Err(own_failure(SWAP_QUOTE_USED));
                }
                let now_ms = service_time(app)?;
                // The horizon counts from `valid_until`, which this bounds.
                let takes = takes_quote(&quote.body, created_at, now_ms);
                // Only a new attempt needs a quote to take: one that waits keeps its answer. The
                // payment call finds the one of a request itself, but not one without a request.
                let looks = !takes || matches!(payment, Opening::WithoutRequest(_));
                if looks && waits_already(app, &payment, &quote).await? {
                    let error = PaykitError::from(Refusal::PaymentInProgress).into();
                    return Ok(SwapOpening {
                        result: PaymentResult {
                            decision: PaymentDecision::Error { error },
                            public_failures: Vec::new(),
                        },
                        attempt: None,
                    });
                }
                if !takes {
                    return Err(WalletError::invalid("quote"));
                }
                let horizon = horizon_s(&quote.body, now_ms, &rail.declaration());
                let opened = Arc::new(Mutex::new(None));
                let (dir, delivers) = (quote.body.dir, quote.body.amount_sat);
                let commit = {
                    let opened = opened.clone();
                    move |staged: StagedAttempt| {
                        let paid = staged.paid.as_ref();
                        std::future::ready(if delivered(dir, delivers, paid) {
                            *opened.lock().unwrap_or_else(PoisonError::into_inner) = Some((
                                staged.attempt_id,
                                SwapAttempt {
                                    attempt_id: staged.attempt_id.to_text(),
                                    claim_key: b64(&staged.obligation),
                                    payload: staged.payload.as_str().to_owned(),
                                },
                            ));
                            CommitOutcome::Pending
                        } else {
                            CommitOutcome::Refused(
                                "the quote doesn't deliver the payment's amount".into(),
                            )
                        })
                    }
                };
                let result = match payment {
                    Opening::Request(id, options) => {
                        let options = options.with_orphan_after_s(horizon);
                        app.pay_request_staged(&id, options, commit).await
                    }
                    Opening::Period(id, period, options) => {
                        let options = options.with_orphan_after_s(horizon);
                        app.pay_period_staged(&id, &period, options, commit).await
                    }
                    Opening::WithoutRequest(mut payment) => {
                        payment.options = payment.options.with_orphan_after_s(horizon);
                        app.pay_without_request_staged(payment, commit).await
                    }
                };
                let opened = opened.lock().unwrap_or_else(PoisonError::into_inner).take();
                if let Some((attempt, _)) = &opened {
                    let link = Link {
                        provider: b64(&provider),
                        quote_id: quote.body.quote_id,
                        quote: b64(&quote.hash),
                    };
                    let value =
                        serde_json::to_vec(&link).map_err(|_| WalletError::invalid("quote"))?;
                    app.app_mut()
                        .protocol_commit(
                            PROTOCOL,
                            &[LocalWrite::Put {
                                key: attempt_key(attempt),
                                value,
                            }],
                        )
                        .await?;
                }
                Ok(SwapOpening {
                    result: result.into(),
                    attempt: opened.map(|(_, attempt)| attempt),
                })
            })
        })
        .await
    }

    /// Fund the swap that pays `attempt_id`, once its record holds the contract
    /// (`specs/v0.2/capabilities-and-routing.md` Section 4.2 items 2 and 3): the host has
    /// verified the contract, its lockup and its hold invoice. `lockup` is the signed lockup of
    /// a submarine swap, `None` for a reverse one.
    ///
    /// The call reads the record from the Dispatch, writes that funding starts, refused by the
    /// Dispatch once the funding deadline has passed, and only after that write committed runs
    /// every check of a payment anew and calls the payment method's `pay` with the attempt ID.
    /// `pay` then pays the hold invoice, or broadcasts exactly the lockup named here.
    ///
    /// The deadline, and a submarine invoice's life, are judged once more after those checks,
    /// right before `pay`.
    ///
    /// Past the deadline, or with too little of a submarine invoice's life left, or when the
    /// payment was cancelled or can't be made any more, the record gets `unfunded` and the
    /// attempt ends: `Unfunded`. So it does, with nothing written, on a compacted record. An
    /// error never means that money moved: the attempt still waits, or it ended and the next
    /// call says so. Call again. Funding never goes twice: an attempt already handed off is
    /// refused, and `resume_payments` finishes it. So is one a restore brought back.
    ///
    /// `RetryLater` while the record holds no contract yet, the payment is held before its
    /// handoff, its swap's record holds conflicting copies, which any newer write
    /// to it settles, or the attempt ended and that record awaits its recovery.
    ///
    /// `NeedsUser` with `swap_not_fundable` for a record that can't be funded on any more, such
    /// as one from before a provider loss: this call funded nothing, but the swap may have been
    /// funded before, and `swap_fail_payment` ends its attempt past the funding deadline, on a
    /// disputed record only as it says there; with
    /// `swap_record_unreadable` for a record this version can't read, which needs an update of
    /// the app; and with `dispatch_client_hold` while the wallet reconciles.
    pub async fn swap_fund_payment(
        &self,
        attempt_id: String,
        lockup: Option<SwapLockup>,
    ) -> Result<SwapFunding, WalletError> {
        let attempt =
            AttemptId::parse(&attempt_id).map_err(|_| WalletError::invalid("attempt_id"))?;
        let funding = self.with_payment(move |app| {
            Box::pin(async move {
                let link = ready(app, &attempt)
                    .await?
                    .ok_or_else(|| WalletError::invalid("attempt_id"))?;
                if let Some(ended) = already_ended(app, &attempt, Some(&link)).await? {
                    return Ok(ended);
                }
                let read = read_swap(app, &link)
                    .await?
                    .ok_or_else(|| later("the swap has no record yet"))?;
                let record = &read.record;
                if !pays(app, record, &attempt).await? {
                    // Its own record is lost with its provider until it is rebuilt.
                    if committed(app, &attempt).await?.is_some() {
                        return Err(later(AWAITS_RECOVERY));
                    }
                    return Err(WalletError::invalid("attempt_id"));
                }
                if record.compacted.is_some() {
                    return fail_for_good(app, &attempt, COMPACTED).await;
                }
                if record.contract.is_none() {
                    return Err(later("the swap's record holds no contract yet"));
                }
                if let Some(refused) = dispute_bars_funding(record) {
                    return Err(refused);
                }
                if read.unfunded() {
                    return stop(
                        app,
                        &attempt,
                        &read,
                        "the swap was recorded unfunded",
                        dispute_bars_funding,
                    )
                    .await;
                }
                let deadline =
                    funding_deadline_ms(record).ok_or_else(|| WalletError::invalid("record"))?;
                // Whether funding may still start goes by the latest time verified, not by the
                // earlier one that a record's missing members are judged at.
                let now_ms = service_time(app)?;
                if now_ms >= deadline {
                    return stop(app, &attempt, &read, PAST_DEADLINE, dispute_bars_funding).await;
                }
                // Another app's swap, or one a provider loss may have overtaken, is never
                // funded here (swap spec Section 6, "One funder").
                if read.upload || !fundable(record) {
                    return Err(own_failure(SWAP_NOT_FUNDABLE));
                }
                let quote = contract_quote(app, record)?;
                // When the handoff is too late: the funding deadline, or a submarine invoice
                // with too little life left from then on, if sooner (swap spec Section 5).
                let mut fund_before_ms = deadline;
                let mut mine = record.clone();
                match (record.dir, lockup) {
                    (Dir::Reverse, None) => mine.funding_started = true,
                    (Dir::Submarine, Some(lockup)) => {
                        if !is_txid(&lockup.txid)
                            || record
                                .observed
                                .funding_txid
                                .as_ref()
                                .is_some_and(|kept| *kept != lockup.txid)
                        {
                            return Err(WalletError::invalid("txid"));
                        }
                        let needed_s = quote.required_confirmations.saturating_add(6);
                        let needed_s = INVOICE_BLOCK_S
                            .saturating_mul(needed_s)
                            .saturating_add(quote.fund_within_secs);
                        let too_late_ms = lockup
                            .invoice_expires_at_s
                            .saturating_mul(1000)
                            .saturating_sub(needed_s.saturating_mul(1000))
                            .saturating_add(1);
                        fund_before_ms = fund_before_ms.min(too_late_ms);
                        if now_ms >= too_late_ms {
                            return stop(
                                app,
                                &attempt,
                                &read,
                                "the invoice expires too soon",
                                dispute_bars_funding,
                            )
                            .await;
                        }
                        mine.observed.funding_txid = Some(lockup.txid);
                    }
                    _ => return Err(WalletError::invalid("lockup")),
                }
                if !funding_evidence(record) {
                    match write_record(app, Some(record.clone()), mine, true).await? {
                        SwapWrite::Written { json } => {
                            let written: SwapRecord = serde_json::from_str(&json)
                                .map_err(|_| WalletError::invalid("record"))?;
                            // The write may have merged into a newer record.
                            let read = ReadSwap {
                                record: written,
                                upload: false,
                                at_ms: read.at_ms,
                            };
                            if read.unfunded() {
                                return stop(
                                    app,
                                    &attempt,
                                    &read,
                                    "recorded unfunded",
                                    dispute_bars_funding,
                                )
                                .await;
                            }
                            if !fundable(&read.record) {
                                return Err(own_failure(SWAP_NOT_FUNDABLE));
                            }
                        }
                        SwapWrite::FenceClosed => {
                            return stop(app, &attempt, &read, PAST_DEADLINE, dispute_bars_funding)
                                .await
                        }
                        SwapWrite::Conflict { member } => {
                            return Ok(SwapFunding::Conflict { member })
                        }
                        SwapWrite::AwaitsRecovery { .. } => return Err(later(AWAITS_RECOVERY)),
                    }
                }
                // The reads before the handoff take time too, so both are judged again after
                // them, right before the payment method's call.
                match app
                    .fund_staged_attempt_before(attempt, fund_before_ms)
                    .await
                {
                    Ok(PayOutcome::Resolved { .. }) => {
                        let outcome = told(&payment(app, &attempt).await?, resolved(&attempt));
                        ended(app, &attempt, Some(&link), outcome).await
                    }
                    // The journal may be out of reach once a stop of the wallet met the call:
                    // only what it shows takes back that the method was called.
                    Ok(outcome) => match payment(app, &attempt).await {
                        Ok(view) if view.never_started => {
                            ended(app, &attempt, Some(&link), told(&view, outcome.into())).await
                        }
                        // `Pending` comes from a hold before the handoff too: the method was
                        // never called, and the attempt still waits.
                        Ok(view) if view.commit_pending => {
                            Err(later("the payment is held before its handoff"))
                        }
                        // Definitively not paid: the next call tells how the attempt stands.
                        Err(error) if matches!(outcome, PayOutcome::Failed { .. }) => Err(error),
                        _ => Ok(SwapFunding::Funded {
                            outcome: outcome.into(),
                        }),
                    },
                    // A check that ended the attempt before the handoff comes as an error, and
                    // so does a hold, which leaves it waiting.
                    Err(error) => match payment(app, &attempt).await {
                        Ok(view) if view.never_started => {
                            let outcome = PaymentOutcome::Failed {
                                attempt_id: attempt.to_text(),
                                reason: fixed_reason(error),
                            };
                            ended(app, &attempt, Some(&link), told(&view, outcome)).await
                        }
                        _ => Err(error.into()),
                    },
                }
            })
        });
        match funding.await? {
            (SwapFunding::Funded { .. }, Some(outcome @ PaymentOutcome::Failed { .. })) => {
                self.failed_late(attempt, outcome).await
            }
            (SwapFunding::Funded { .. }, Some(outcome)) => Ok(SwapFunding::Funded { outcome }),
            (funding, _) => Ok(funding),
        }
    }

    /// End the wait of `attempt_id` with nothing funded, on proof read from the Dispatch
    /// (`specs/v0.2/capabilities-and-routing.md` Section 4.2 item 2), never on the host's word:
    /// no commit was made for the attempt; the record holds a refusal that shows the commit
    /// made no swap; the quote expired with no contract in the record; the contract's funding
    /// deadline passed; or the record was compacted, long after the swap's end.
    ///
    /// `RetryLater` without such proof: the provider may still answer, the swap may still be
    /// funded, or its record awaits its recovery after a provider loss or holds conflicting
    /// copies, which any newer write to it settles, also once the attempt ended. A `disputed`
    /// record's funding deadline is no proof either: its attempt waits until the user resolves
    /// the swap (`user_resolved`).
    ///
    /// `NeedsUser` with `swap_resolved` for a swap that the user resolved whose record holds no
    /// contract, or is disputed and holds a recovered one or shows a claim, the payee's
    /// preimage or a reverse swap's lockup: the attempt stays open,
    /// and with `swap_record_unreadable` for a record this version can't read,
    /// which needs an update of the app. An attempt handed off, or one a restore brought back,
    /// is refused.
    pub async fn swap_fail_payment(&self, attempt_id: String) -> Result<SwapFunding, WalletError> {
        let attempt =
            AttemptId::parse(&attempt_id).map_err(|_| WalletError::invalid("attempt_id"))?;
        self.with_wallet(move |app| {
            Box::pin(async move {
                let link = ready(app, &attempt).await?;
                if let Some(ended) = already_ended(app, &attempt, link.as_ref()).await? {
                    return Ok(ended);
                }
                // A commit goes out only for an attempt with its swap kept: without it, a crash
                // came before any commit.
                let Some(link) = link else {
                    return fail(app, &attempt, NO_COMMIT).await;
                };
                if commit_may_land(app, &attempt).await? {
                    return Err(later("the commit's write may still land"));
                }
                let read = read_swap(app, &link).await?;
                let ours = match &read {
                    Some(read) => pays(app, &read.record, &attempt).await?,
                    None => false,
                };
                let read = match read {
                    Some(read) if ours => read,
                    // The attempt's own record is lost with its provider until it is rebuilt,
                    // also while the record there names another attempt.
                    _ if committed(app, &attempt).await?.is_some() => {
                        return Err(later(AWAITS_RECOVERY))
                    }
                    _ => return fail_for_good(app, &attempt, NO_COMMIT).await,
                };
                let record = &read.record;
                if record.compacted.is_some() {
                    return fail_for_good(app, &attempt, COMPACTED).await;
                }
                let now_ms = verified(read.at_ms)?;
                if read.unfunded() {
                    return stop(
                        app,
                        &attempt,
                        &read,
                        "the swap was recorded unfunded",
                        dispute_left_open,
                    )
                    .await;
                }
                if record.contract.is_some() {
                    if funding_deadline_ms(record).is_some_and(|deadline| now_ms >= deadline) {
                        return stop(app, &attempt, &read, PAST_DEADLINE, dispute_left_open).await;
                    }
                    return Err(later("the swap may still be funded"));
                }
                if refused(record) {
                    return fail_for_good(app, &attempt, "the provider refused the commit").await;
                }
                // Missing members prove nothing on a record a provider loss may have overtaken.
                if record.user_resolved {
                    return Err(own_failure(SWAP_RESOLVED));
                }
                if read.upload || record.uploaded {
                    return Err(later(AWAITS_RECOVERY));
                }
                if quote_expired(record, now_ms)? {
                    return fail_for_good(app, &attempt, "the quote expired with no contract")
                        .await;
                }
                Err(later("the provider may still answer the commit"))
            })
        })
        .await
    }
}

impl NativeWallet {
    /// The answer for `attempt`, handed to the payment method and recorded `failed` once the
    /// wallet had gone on: as [`Self::swap_fund_payment`] answers the same said at once.
    async fn failed_late(
        &self,
        attempt: AttemptId,
        outcome: PaymentOutcome,
    ) -> Result<SwapFunding, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                let link = ready(app, &attempt).await?;
                let view = payment(app, &attempt).await?;
                if !view.never_started {
                    return Ok(SwapFunding::Funded { outcome });
                }
                ended(app, &attempt, link.as_ref(), told(&view, outcome)).await
            })
        })
        .await
    }
}

const PAST_DEADLINE: &str = "the time to fund the contract has passed";
const NO_COMMIT: &str = "no commit was made for the attempt";
/// A swap is compacted only 30 days after its end, past every deadline, and is final for good
/// (swap spec Section 6, "Final, then compacted").
const COMPACTED: &str = "the swap ended long ago";
const AWAITS_RECOVERY: &str = "the swap's record waits for its recovery";
const AWAITS_THE_USER: &str = "the swap's record is disputed until the user resolves it";

/// A [`SwapPayment`], checked against the endpoint the quote delivers to.
#[derive(Clone)]
enum Opening {
    Request(RequestRef, PayOptions),
    Period(RequestRef, PeriodRef, PayOptions),
    WithoutRequest(UnrequestedPayment),
}

impl Opening {
    /// What to read before the payment is judged: nothing for one without a request.
    fn to_look_up(&self) -> Option<HistoryWork> {
        match self {
            Self::Request(request, _) => Some(HistoryWork::before(*request, None)),
            Self::Period(request, period, _) => Some(HistoryWork::before(*request, Some(*period))),
            Self::WithoutRequest(_) => None,
        }
    }

    /// Whom it pays, for which request and period, with which options.
    fn pays(
        &self,
    ) -> (
        &[u8; 32],
        Option<&RequestRef>,
        Option<&PeriodRef>,
        &PayOptions,
    ) {
        match self {
            Self::Request(id, options) => (&id.payee, Some(id), None, options),
            Self::Period(id, period, options) => (&id.payee, Some(id), Some(period), options),
            Self::WithoutRequest(payment) => (&payment.payee, None, None, &payment.options),
        }
    }

    fn new(payment: SwapPayment, endpoint: &str) -> Result<Self, WalletError> {
        let delivered = |mut options: PaymentOptions| {
            if options.endpoint.get_or_insert_with(|| endpoint.into()) != endpoint {
                return Err(WalletError::invalid("endpoint identifier"));
            }
            Ok(options)
        };
        Ok(match payment {
            SwapPayment::Request { id, options } => {
                Self::Request(id.try_into()?, delivered(options)?.try_into()?)
            }
            SwapPayment::Period {
                id,
                period,
                options,
            } => Self::Period(
                id.try_into()?,
                period.try_into()?,
                delivered(options)?.try_into()?,
            ),
            SwapPayment::WithoutRequest {
                payee,
                amount,
                options,
            } => {
                let payee = fixed(payee, "payee identity")?;
                let amount =
                    PaymentAmount::try_from(amount).map_err(|_| WalletError::invalid("amount"))?;
                Self::WithoutRequest(
                    UnrequestedPayment::new(payee, amount)
                        .with_options(delivered(options)?.try_into()?),
                )
            }
        })
    }
}

/// The longest the swap can still complete or fail, in seconds from `now_ms`, as the
/// attempt's `orphan_after` (`specs/v0.2/capabilities-and-routing.md` Section 4.2 item 1).
fn horizon_s(quote: &Quote, now_ms: u64, declaration: &RailDeclaration) -> u64 {
    let margin = match quote.dir {
        Dir::Submarine => 12,
        Dir::Reverse => 156,
    };
    let blocks = quote.htlc_timeout_blocks.saturating_add(margin);
    let swap = (PRE_HANDOFF_BUDGET_MS / 1000)
        .saturating_add(quote.fund_within_secs.saturating_mul(2))
        .saturating_add(blocks.saturating_mul(HORIZON_BLOCK_S));
    // Rounded down, `now_ms` leaves the wait whole.
    quote
        .valid_until
        .saturating_sub(now_ms / 1000)
        .saturating_add(orphan_floor_s(declaration).max(swap))
}

/// Whether a quote of `amount_sat` in direction `dir` delivers `paid`, the exact amount
/// transferred, to the payee: a submarine one is the payee's invoice amount; a reverse one is
/// the lockup, which holds the claim's fee beside the payee's exact output, whole satoshis
/// (swap spec Sections 5, 7.1). An amount the method couldn't tell is never delivered.
fn delivered(dir: Dir, amount_sat: kinds::Sats, paid: Option<&PaymentAmount>) -> bool {
    let Some(amount) = paid else {
        return false;
    };
    let quoted = u128::from(amount_sat.0).saturating_mul(SAT_SCALED);
    let paid = amount.value.scaled();
    amount.asset.as_str() == "btc"
        && paid > 0
        && paid % SAT_SCALED == 0
        && match dir {
            Dir::Submarine => quoted == paid,
            Dir::Reverse => quoted > paid,
        }
}

/// Whether the funder may still fund the swap of `record`, which holds its contract: not one
/// stopped, ended or resolved, nor one a provider loss may have overtaken (swap spec Section 6).
pub(crate) fn fundable(record: &SwapRecord) -> bool {
    record.recovered == Some(false)
        && record.compacted.is_none()
        && !record.uploaded
        && !record.unfunded
        && !record.user_resolved
        && record.final_at.is_none()
}

pub(crate) fn service_time(app: &Paykit) -> Result<u64, WalletError> {
    verified(app.app().highest_service_time())
}

fn verified(time_ms: Option<u64>) -> Result<u64, WalletError> {
    time_ms.ok_or_else(|| {
        refused_now(NotNowReason::NoServiceTime(
            "no service time is verified yet",
        ))
    })
}

/// The wallet ready to act on `attempt`, with the swap it was opened for.
async fn ready(app: &mut Paykit, attempt: &AttemptId) -> Result<Option<Link>, WalletError> {
    app.app_mut().pending_duty_events().await?;
    runs_swap(app)?;
    app.read_first_after_restore().await?;
    link_of(app, attempt).await
}

async fn link_of(app: &Paykit, attempt: &AttemptId) -> Result<Option<Link>, WalletError> {
    app.app()
        .protocol_get(PROTOCOL, &attempt_key(attempt))
        .await?
        .map(|value| serde_json::from_slice(&value).map_err(|_| crate::swap::corrupt()))
        .transpose()
}

async fn payment(app: &Paykit, attempt: &AttemptId) -> Result<PaymentView, WalletError> {
    app.payment(attempt)
        .await?
        .ok_or_else(|| WalletError::invalid("attempt_id"))
}

/// Whether an attempt waits for its swap already: one of the request or period `payment`
/// names, or one opened for `quote`, which is all that names a payment without a request.
async fn waits_already(
    app: &Paykit,
    payment: &Opening,
    quote: &Chained<Quote>,
) -> Result<bool, WalletError> {
    let (payee, request, period, _) = payment.pays();
    let hash = b64(&quote.hash);
    for view in app.payments().await? {
        if !view.commit_pending {
            continue;
        }
        let same = request.is_some_and(|id| {
            view.payee == *payee
                && view.request_hash == Some(id.request_hash)
                && view.billing_period.as_ref() == period
        });
        let linked = link_of(app, &view.attempt_id).await?;
        if same || linked.is_some_and(|link| link.quote == hash) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn resolved(attempt: &AttemptId) -> PaymentOutcome {
    PaymentOutcome::Resolved {
        attempt_id: attempt.to_text(),
    }
}

/// What to tell of an attempt that ended with nothing started: `outcome` once its claim holds
/// that end, and `Pending` until then, as the claim still shows it open.
fn told(view: &PaymentView, outcome: PaymentOutcome) -> PaymentOutcome {
    if matches!(view.stage, Stage::Finished | Stage::Abandoned) {
        outcome
    } else {
        PaymentOutcome::Pending {
            attempt_id: view.attempt_id.to_text(),
        }
    }
}

/// Why a payment failed, in the bindings' fixed words: never text the service, the network or
/// the payment method gave.
fn fixed_reason(error: paykit_sdk::PaykitError) -> String {
    WalletError::from(error).failure().map_or_else(
        || "the payment can't be made".into(),
        |failure| failure.context(),
    )
}

/// The answer for an attempt that no longer waits: one that ended with nothing started has its
/// swap recorded unfunded, also when an earlier call stopped before it could. One handed off or
/// restored is refused, as the SDK refuses it. `None` for one that waits.
async fn already_ended(
    app: &mut Paykit,
    attempt: &AttemptId,
    link: Option<&Link>,
) -> Result<Option<SwapFunding>, WalletError> {
    let view = payment(app, attempt).await?;
    if view.commit_pending && !view.restored {
        return Ok(None);
    }
    if view.never_started && !view.restored {
        let outcome = told(&view, resolved(attempt));
        return ended(app, attempt, link, outcome).await.map(Some);
    }
    Err(paykit_sdk::PaykitError::from(paykit_sdk::Refusal::Usage(
        "Paykit spec 7.2: the attempt doesn't wait for its swap".into(),
    ))
    .into())
}

/// Record the swap that `attempt` funds as unfunded, once the wallet recorded by itself that
/// nothing was started: as its funding call would, which may be gone. Nothing for an attempt
/// that funds no swap.
pub(crate) async fn end_unfunded(app: &mut Paykit, attempt: &AttemptId) -> Result<(), WalletError> {
    if link_of(app, attempt).await?.is_some() {
        let link = ready(app, attempt).await?;
        already_ended(app, attempt, link.as_ref()).await?;
    }
    Ok(())
}

/// A swap's record, read from the Dispatch now.
struct ReadSwap {
    record: SwapRecord,
    /// Its missing members prove nothing, as [`crate::SwapRecordRead::upload_current`].
    upload: bool,
    /// The service time to judge it at, as [`fresh_at`] answers.
    at_ms: Option<u64>,
}

impl ReadSwap {
    /// Whether the record says that nothing was funded. A timeout pair doubted since says it no
    /// longer (swap spec Section 6), unless the swap is final: only the funding deadline then
    /// ends the attempt. A disputed record never says it.
    fn unfunded(&self) -> bool {
        if disputed(&self.record) {
            return false;
        }
        let is_final = self.record.final_at.is_some() && (!self.upload || self.record.uploaded);
        self.record.unfunded && (is_final || !pair_doubted(&self.record, self.upload))
    }
}

/// The record of `link`'s swap: `None` when there is none, and refused when the current write
/// isn't one the wallet can read and trust. While conflicting copies stand beside it, it proves
/// nothing: another may hold a contract, or name another attempt. A newer write settles them.
async fn read_swap(app: &mut Paykit, link: &Link) -> Result<Option<ReadSwap>, WalletError> {
    let provider: [u8; 32] = unb64(&link.provider)
        .ok()
        .and_then(|key| key.try_into().ok())
        .ok_or_else(crate::swap::corrupt)?;
    let (held, at_ms) = fresh_at(app, &target(&provider, &link.quote_id)?).await?;
    let Some(held) = held else {
        return Ok(None);
    };
    let Some(record) = settled(&held)? else {
        return Ok(None);
    };
    let upload = crate::swap::upload_current(app, &held).await?;
    Ok(Some(ReadSwap {
        record,
        upload,
        at_ms,
    }))
}

/// The record that `held` shows, by the rules of [`read_swap`]. One this version can't read
/// is the user's to see, since no wait changes it.
pub(crate) fn settled(held: &SharedRecord) -> Result<Option<SwapRecord>, WalletError> {
    if let RecordContent::Value(json) = &held.content {
        crate::swap::known_record(json).ok_or_else(|| own_failure(SWAP_RECORD_UNREADABLE))?;
    }
    if may_lack(held) {
        return Err(later(AWAITS_RECOVERY));
    }
    if deleted(held) {
        return Ok(None);
    }
    trusted_record(held)
        .map(Some)
        .ok_or_else(|| later("the swap's record can't be relied on now"))
}

/// The attempt `record` names as the one its swap pays.
fn named(record: &SwapRecord) -> Option<&str> {
    record.paykit.as_ref()?.attempt_id.as_deref()
}

/// Whether the swap of `record` pays `attempt`: the record names it, or was rebuilt after a
/// provider loss, naming no payment, and holds the very commit written for it (swap spec
/// Section 9.3, "Swaps with no record").
async fn pays(app: &Paykit, record: &SwapRecord, attempt: &AttemptId) -> Result<bool, WalletError> {
    if let Some(named) = named(record) {
        return Ok(named == attempt.to_text());
    }
    let commit = match (&record.commit, &record.compacted) {
        (Some(kept), _) => unb64(&kept.msg).ok().map(|json| b64(&hash(&json))),
        (None, Some(compacted)) => Some(compacted.commit.clone()),
        (None, None) => None,
    };
    let own = committed(app, attempt).await?.map(|own| b64(&own));
    Ok(own.is_some() && commit == own)
}

/// The hash of the commit written for `attempt`, once its record's write applied.
async fn committed(app: &Paykit, attempt: &AttemptId) -> Result<Option<[u8; 32]>, WalletError> {
    app.app()
        .protocol_get(PROTOCOL, &committed_key(attempt))
        .await?
        .map(|hash| hash.try_into().map_err(|_| crate::swap::corrupt()))
        .transpose()
}

/// The attempts this wallet made, or may have made, a commit for that no record of `records`
/// names: the commit's write may still land or can't be told, as after a restore, or its record
/// was lost with its provider. One rebuilt since names no attempt, whatever the user marked it
/// as.
pub(crate) async fn unrecorded_attempts(
    app: &Paykit,
    records: &[SwapRecord],
) -> Result<Vec<String>, WalletError> {
    let mut out = Vec::new();
    for (key, id) in app.app().protocol_scan(PROTOCOL, COMMITTING).await? {
        let id = <[u8; 16]>::try_from(id).map_err(|_| crate::swap::corrupt())?;
        let never_applied = matches!(
            app.app().kept_batch(id).await?,
            Some(KeptBatchStatus::Dropped {
                reason: KeptBatchDrop::Refused { .. } | KeptBatchDrop::Unsent,
                ..
            })
        );
        if !never_applied {
            out.push(attempt_of(&key, COMMITTING)?.to_text());
        }
    }
    for (key, _) in app.app().protocol_scan(PROTOCOL, COMMITTED).await? {
        out.push(attempt_of(&key, COMMITTED)?.to_text());
    }
    // A backup from before the commit names the attempt it went to only here, and a provider
    // loss since may have taken the record: with none, a whole read proves no commit.
    if app.app().own_identity().body().recovery_from.is_some() {
        let restored: HashSet<_> = app
            .payments()
            .await?
            .into_iter()
            .filter(|payment| payment.restored && !payment.never_started)
            .map(|payment| payment.attempt_id)
            .collect();
        for (key, _) in app.app().protocol_scan(PROTOCOL, ATTEMPT).await? {
            let attempt = attempt_of(&key, ATTEMPT)?;
            if restored.contains(&attempt) {
                out.push(attempt.to_text());
            }
        }
    }
    out.sort();
    out.dedup();
    let named: HashSet<&str> = records.iter().filter_map(named).collect();
    out.retain(|attempt| !named.contains(attempt.as_str()));
    Ok(out)
}

/// The attempt a key under `prefix` names.
fn attempt_of(key: &[u8], prefix: &[u8]) -> Result<AttemptId, WalletError> {
    key.strip_prefix(prefix)
        .and_then(|id| std::str::from_utf8(id).ok())
        .and_then(|id| AttemptId::parse(id).ok())
        .ok_or_else(crate::swap::corrupt)
}

/// Whether the record's quote has ended, so that a live record takes no first contract any more.
pub(crate) fn quote_expired(record: &SwapRecord, now_ms: u64) -> Result<bool, WalletError> {
    let quote = record.quote.as_deref().and_then(quote_of);
    let quote = quote.ok_or_else(|| WalletError::invalid("record"))?;
    Ok(now_ms > quote.body.valid_until.saturating_mul(1000))
}

/// Fail an attempt whose commit nothing is awaited of any more, which is forgotten only once
/// the attempt ended: until then it may be all that matches the swap's record.
async fn fail_for_good(
    app: &mut Paykit,
    attempt: &AttemptId,
    reason: &str,
) -> Result<SwapFunding, WalletError> {
    let failed = fail(app, attempt, reason).await?;
    forget_commit(app, attempt).await?;
    Ok(failed)
}

/// Forget the commit of `attempt`, proven never made, to have made no swap or one long over:
/// nothing of it is awaited after a provider loss.
async fn forget_commit(app: &mut Paykit, attempt: &AttemptId) -> Result<(), WalletError> {
    let kept = [committed_key(attempt), marker_key(attempt)];
    app.app_mut()
        .protocol_commit(PROTOCOL, &kept.map(|key| LocalWrite::Delete { key }))
        .await?;
    Ok(())
}

/// The quote of a recorded contract this app may fund: the commit is this app's own, and the
/// contract answers it and fits its quote (swap spec Section 6, "One funder"; Section 5,
/// "Checking a contract").
fn contract_quote(app: &Paykit, record: &SwapRecord) -> Result<Quote, WalletError> {
    fn json(kept: Option<&KeptMessage>) -> Option<Vec<u8>> {
        unb64(&kept?.msg).ok()
    }
    let own = Sender {
        identity: app.app().identity(),
        app_id: app.app().app_id(),
    };
    let checked = || {
        let quote = quote_of(record.quote.as_deref()?)?;
        let commit = Chained::<Commit>::parse(&json(record.commit.as_ref())?).ok()?;
        let contract = Chained::<Contract>::parse(&json(record.contract.as_ref())?).ok()?;
        // A quote read back is judged by no bound ([`quote_of`]), but one to pay by is.
        quote.body.check_bounds().ok()?;
        kinds::check_contract(&contract, &commit, &quote).ok()?;
        (record.commit.as_ref()?.app_id == own.app_id_text() && commit.from == own.identity)
            .then_some(quote.body)
    };
    checked().ok_or_else(|| WalletError::invalid("contract"))
}

fn is_txid(text: &str) -> bool {
    crate::swap::unhex(text).is_some()
}

/// The commit the record keeps, the owner's own.
pub(crate) fn commit_of(record: &SwapRecord) -> Option<Chained<Commit>> {
    Chained::parse(&unb64(&record.commit.as_ref()?.msg).ok()?).ok()
}

/// Whether the record's refusal shows its commit made no swap (routing Section 4.2 item 2): a
/// refusal of the commit with a code that says so, or `not_found` to a status request. On a
/// disputed record it shows nothing: a copy that is gone may have held a contract.
pub(crate) fn refused(record: &SwapRecord) -> bool {
    if disputed(record) {
        return false;
    }
    let shown = || {
        let refusal = record.refusal.as_ref()?;
        let answer = unb64(&refusal.message.msg).ok()?;
        let answer = Message::parse(&answer, &[]).ok()?;
        let code = answer.body.get("code")?.clone();
        let code: RefusalCode = serde_json::from_value(code).ok()?;
        let (asked, shows) = match &refusal.request {
            None => (
                unb64(&record.commit.as_ref()?.msg).ok()?,
                code.made_no_swap(),
            ),
            Some(request) => {
                let json = unb64(&request.msg).ok()?;
                let request = Message::parse(&json, &[]).ok()?;
                let same = request.kind == Kind::StatusRequest.as_str()
                    && request.from.identity == commit_of(record)?.from
                    && request.body.get("quote_id").and_then(Value::as_str)
                        == Some(record.quote_id.as_str());
                (json, same && code == RefusalCode::NotFound)
            }
        };
        Some(
            shows
                && answer.kind == Kind::Refusal.as_str()
                && pubky_id(&answer.from.identity) == record.provider
                && answer.refs.first() == Some(&hash(&asked)),
        )
    };
    shown().unwrap_or(false)
}

/// Whether the batch that writes the attempt's commit is still kept to be sent again.
async fn commit_may_land(app: &Paykit, attempt: &AttemptId) -> Result<bool, WalletError> {
    let marker = app
        .app()
        .protocol_get(PROTOCOL, &marker_key(attempt))
        .await?;
    let Some(id) = marker else {
        return Ok(false);
    };
    let id = <[u8; 16]>::try_from(id).map_err(|_| crate::swap::corrupt())?;
    Ok(matches!(
        app.app().kept_batch(id).await?,
        Some(KeptBatchStatus::Kept { .. })
    ))
}

/// Check that the attempt `record` names was opened here for `quote` and still waits, and
/// return it; `None` for a swap that pays no attempt.
pub(crate) async fn commit_marker(
    app: &mut Paykit,
    record: &SwapRecord,
    quote: &Chained<Quote>,
) -> Result<Option<AttemptId>, WalletError> {
    let Some(named) = named(record) else {
        return Ok(None);
    };
    let invalid = || WalletError::invalid("paykit");
    let attempt = AttemptId::parse(named).map_err(|_| invalid())?;
    let link = link_of(app, &attempt).await?.ok_or_else(invalid)?;
    let view = payment(app, &attempt).await?;
    if link.quote != b64(&quote.hash) || !view.commit_pending || view.restored {
        return Err(invalid());
    }
    let named = record.paykit.as_ref().ok_or_else(invalid)?;
    // The user's other apps find the payment's claim by it (Section 6).
    if named.claim_key.as_deref() != Some(b64(&view.obligation).as_str()) {
        return Err(invalid());
    }
    if !delivered(quote.body.dir, quote.body.amount_sat, view.paid.as_ref()) {
        return Err(invalid());
    }
    // The claim of a reverse swap pays the payee exactly what the attempt pays (Section 7.1).
    if quote.body.dir == Dir::Reverse {
        let sats = named.pay_to.as_ref().ok_or_else(invalid)?.amount_sat;
        let paid = view.paid.as_ref().ok_or_else(invalid)?;
        if u128::from(sats.0).saturating_mul(SAT_SCALED) != paid.value.scaled() {
            return Err(invalid());
        }
    }
    if commit_may_land(app, &attempt).await? {
        return Err(later("the commit's write may still land"));
    }
    // One commit goes to a quote. Its record may be missing here, lost with its provider.
    if committed(app, &attempt).await?.is_some() {
        return Err(own_failure(SWAP_QUOTE_USED));
    }
    Ok(Some(attempt))
}

/// Free the mark of an earlier batch the Dispatch refused, checked by [`commit_marker`]: the
/// next one needs the place.
pub(crate) async fn free_marker(app: &mut Paykit, attempt: &AttemptId) -> Result<(), WalletError> {
    let key = marker_key(attempt);
    if app.app().protocol_get(PROTOCOL, &key).await?.is_some() {
        app.app_mut()
            .protocol_commit(PROTOCOL, &[LocalWrite::Delete { key }])
            .await?;
    }
    Ok(())
}

/// Fail an attempt that waits, `reason` proven.
async fn fail(
    app: &mut Paykit,
    attempt: &AttemptId,
    reason: &str,
) -> Result<SwapFunding, WalletError> {
    let outcome = app.fail_staged_attempt(*attempt, reason.into()).await?;
    Ok(SwapFunding::Unfunded {
        outcome: outcome.into(),
    })
}

/// Why the attempt of a disputed `record` can't end as unfunded, if it can't: its funding deadline
/// and `final_at` say nothing of what was funded, so only the user's word counts here (routing
/// Section 4.2 items 5 and 6), and not against a record that shows a claim, the payee's
/// preimage or a reverse swap's lockup, which the provider funds only once it was paid. On a
/// recovered contract the word may be older than the contract, which needs evidence of its own
/// then (swap spec Section 6, Several devices), and the record doesn't tell which came first.
fn dispute_left_open(record: &SwapRecord) -> Option<WalletError> {
    if !disputed(record) {
        None
    } else if !record.user_resolved {
        Some(later(AWAITS_THE_USER))
    } else if record.recovered != Some(false)
        || record.preimage.is_some()
        || record.observed.claim_txid.is_some()
        || (record.dir == Dir::Reverse && record.observed.funding_txid.is_some())
    {
        Some(own_failure(SWAP_RESOLVED))
    } else {
        None
    }
}

/// [`dispute_left_open`] as the funding call answers it: nobody funds on such a record.
fn dispute_bars_funding(record: &SwapRecord) -> Option<WalletError> {
    dispute_left_open(record).map(|_| own_failure(SWAP_NOT_FUNDABLE))
}

/// Stop before funding the swap of `read`, whose record holds its contract: `unfunded` is recorded
/// first, so a restored wallet reads it, then the attempt fails. Refused as `left_open` says on a
/// dispute left open, also one that only the write found.
async fn stop(
    app: &mut Paykit,
    attempt: &AttemptId,
    read: &ReadSwap,
    reason: &str,
    left_open: fn(&SwapRecord) -> Option<WalletError>,
) -> Result<SwapFunding, WalletError> {
    if let Some(open) = left_open(&read.record) {
        return Err(open);
    }
    let written = match record_unfunded(app, read).await? {
        Err(member) => return Ok(SwapFunding::Conflict { member }),
        Ok(written) => written,
    };
    if let Some(open) = written.as_ref().and_then(left_open) {
        return Err(open);
    }
    fail(app, attempt, reason).await
}

/// The answer for an attempt that ended with nothing started, its swap recorded unfunded when
/// its record holds a contract. `RetryLater` while the commit may still land or its record
/// waits for its recovery: a contract that comes back then needs `unfunded` from this app,
/// since no other can prove it on a recovered swap (swap spec Section 6).
async fn ended(
    app: &mut Paykit,
    attempt: &AttemptId,
    link: Option<&Link>,
    outcome: PaymentOutcome,
) -> Result<SwapFunding, WalletError> {
    let Some(link) = link else {
        return Ok(SwapFunding::Unfunded { outcome });
    };
    if commit_may_land(app, attempt).await? {
        return Err(later("the commit's write may still land"));
    }
    let awaited = match read_swap(app, link).await? {
        Some(read)
            if read.record.compacted.is_some() && pays(app, &read.record, attempt).await? =>
        {
            forget_commit(app, attempt).await?;
            false
        }
        Some(read) if pays(app, &read.record, attempt).await? => {
            let record = &read.record;
            if record.contract.is_some() {
                if let Err(member) = record_unfunded(app, &read).await? {
                    return Ok(SwapFunding::Conflict { member });
                }
                false
            } else if refused(record) {
                forget_commit(app, attempt).await?;
                false
            } else if record.user_resolved {
                false
            } else if read.upload || record.uploaded {
                true
            } else {
                // No contract is taken into a live record from the quote's end on.
                if quote_expired(record, verified(read.at_ms)?)? {
                    forget_commit(app, attempt).await?;
                }
                false
            }
        }
        _ => true,
    };
    if awaited {
        if committed(app, attempt).await?.is_some() {
            return Err(later(AWAITS_RECOVERY));
        }
        forget_commit(app, attempt).await?;
    }
    Ok(SwapFunding::Unfunded { outcome })
}

/// Set `unfunded` in the record, and return the record it wrote, if it had to; a member set once
/// in the way is the inner error. Over an upload that carries it already, the write makes the
/// record live again with it.
async fn record_unfunded(
    app: &mut Paykit,
    read: &ReadSwap,
) -> Result<Result<Option<SwapRecord>, String>, WalletError> {
    if read.record.unfunded && !read.upload {
        return Ok(Ok(None));
    }
    let record = &read.record;
    let mut mine = record.clone();
    mine.unfunded = true;
    match write_record(app, Some(record.clone()), mine, false).await? {
        SwapWrite::Written { json } => serde_json::from_str(&json)
            .map(|written| Ok(Some(written)))
            .map_err(|_| WalletError::invalid("record")),
        SwapWrite::Conflict { member } => Ok(Err(member)),
        SwapWrite::FenceClosed | SwapWrite::AwaitsRecovery { .. } => Err(later(AWAITS_RECOVERY)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(dir: Dir) -> Quote {
        Quote {
            quote_id: String::new(),
            dir,
            from: String::new(),
            to: String::new(),
            amount_sat: kinds::Sats(1),
            service_fee_sat: kinds::Sats(0),
            onchain_fee_sat: kinds::Sats(0),
            total_sat: kinds::Sats(1),
            fee_rate_sat_vb: 1,
            htlc_timeout_blocks: 144,
            required_confirmations: 1,
            fund_within_secs: 600,
            lock_profiles: Vec::new(),
            valid_until: 1_300,
        }
    }

    #[test]
    fn test_swap_payment_delivers_whole_satoshis_the_method_transfers() {
        let amount = |asset: &str, value: &str| PaymentAmount {
            asset: paykit_lib::Asset::new(asset).unwrap(),
            value: paykit_lib::Decimal::new(value).unwrap(),
        };
        let is = |dir, paid: Option<&PaymentAmount>| delivered(dir, kinds::Sats(20_000), paid);
        let exact = amount("btc", "0.0002");
        let less = amount("btc", "0.00019");
        assert!(is(Dir::Submarine, Some(&exact)) && !is(Dir::Submarine, Some(&less)));
        assert!(is(Dir::Reverse, Some(&less)) && !is(Dir::Reverse, Some(&exact)));
        for dir in [Dir::Submarine, Dir::Reverse] {
            // Nothing, a part of a satoshi, another asset, and an amount the method couldn't tell.
            assert!(!is(dir, Some(&amount("btc", "0"))));
            assert!(!is(dir, Some(&amount("btc", "0.000199995"))));
            assert!(!is(dir, Some(&amount("usdt", "0.0002"))));
            assert!(!is(dir, None));
        }
    }

    #[test]
    fn test_swap_payment_horizon_covers_the_longest_swap() {
        let quick = RailDeclaration::new(1_000, 0);
        // 300 s for the contract, 600 s before the handoff, two funding windows, the blocks.
        let submarine = horizon_s(&quote(Dir::Submarine), 1_000_999, &quick);
        assert_eq!(submarine, 300 + 600 + 1_200 + 900 * (144 + 12));
        let reverse = horizon_s(&quote(Dir::Reverse), 1_000_999, &quick);
        assert_eq!(reverse, 300 + 600 + 1_200 + 900 * (144 + 156));
        // A slower method's own floor is kept whole beside the wait.
        let slow = RailDeclaration::new(1_000_000_000, 0);
        assert_eq!(
            horizon_s(&quote(Dir::Reverse), 1_000_999, &slow),
            300 + orphan_floor_s(&slow)
        );
        // An expired quote leaves no wait, and terms past counting saturate.
        let mut far = quote(Dir::Reverse);
        assert_eq!(horizon_s(&far, 9_000_000, &quick), reverse - 300);
        far.htlc_timeout_blocks = u64::MAX;
        assert_eq!(horizon_s(&far, 0, &quick), u64::MAX);
    }
}
