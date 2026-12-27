//! A call that reads for long before it writes, which the host can end while it only reads: the
//! proposals, answers and end of an Allowance, the confirmation of its resume, and a payment by
//! hand ([`Paykit::calls_give_way_to`]).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use pubky_dispatch_client::app::{AppError, ReadsGiveWay, WaitingCalls};
use pubky_dispatch_client::error::TransportError;

use crate::error::{PaykitError, Refusal, Result};
use crate::paykit::Paykit;

/// The reads of one call. The call holds it and [`Paykit`] only points to it, so a call dropped
/// at any point leaves nothing for the next one.
pub(crate) struct Reading {
    calls: WaitingCalls,
    stretch: Mutex<Stretch>,
}

/// How far a call that the host can end has got. Its reads give way while the value is held.
enum Stretch {
    /// It has saved nothing: ended here, it was never made.
    Reading { _give_way: ReadsGiveWay },
    /// It saves or sends something of its own, or its payment runs. Only the batch of a proposal or
    /// of an end gives way then, and it is kept ([`Paykit::may_end`]).
    Writing,
    /// The payment method's answer is journaled (Paykit spec 7.2). What is still to be written
    /// of it goes at a resume too, so the host can end the wait for that.
    Reporting { _give_way: ReadsGiveWay },
}

impl Reading {
    fn stretch(&self) -> MutexGuard<'_, Stretch> {
        self.stretch.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What a call holds from [`Paykit::begin_reads`] on; nothing for a host that ends no call.
#[must_use = "the reads give way only while this is held"]
pub(crate) struct Reads(Option<Arc<Reading>>);

impl Reads {
    /// What the call answers. Once the host ended it while it only read, that is
    /// [`crate::NotNowReason::WaitEnded`], whatever the call made of the reads that failed for it.
    /// Only what stops the wallet as a whole is told as it is, and so is every answer of a call
    /// that wrote.
    pub(crate) fn told<T>(self, told: Result<T>) -> Result<T> {
        let ended = self.0.is_some_and(|reading| {
            matches!(*reading.stretch(), Stretch::Reading { .. }) && reading.calls.any()
        });
        told.map_err(|error| {
            if ended && error.kept_batch().is_none() && !crate::pay::stops_resume(&error) {
                Refusal::NotNow(crate::NotNowReason::WaitEnded).into()
            } else {
                error
            }
        })
    }

    /// What the reads of [`Paykit::begin_reads_after_write`] answer. One the host ended is told as
    /// a record's read without an answer is ([`crate::requests::read_failure`]): the call wrote
    /// already, so it is never told as one that wasn't made.
    pub(crate) fn told_after_write<T>(self, told: Result<T>) -> Result<T> {
        told.map_err(|error| match error {
            PaykitError::Client(error) if crate::outbound::gave_way(&error) => {
                Refusal::DispatchUnavailable(error.to_string()).into()
            }
            error => error,
        })
    }
}

impl Paykit {
    /// Let the host end these calls while the own Dispatch doesn't answer them, by a count in
    /// `calls` that it holds until the call has returned, with [`Paykit::payee_turn`] over all its
    /// turns: [`Paykit::propose_allowance`],
    /// [`Paykit::propose_executable_allowance`], [`Paykit::accept_allowance`],
    /// [`Paykit::accept_executable_allowance`], [`Paykit::reject_allowance`],
    /// [`Paykit::end_allowance`], [`Paykit::confirm_allowance_resume`], [`Paykit::pay_request`],
    /// [`Paykit::pay_period`] and [`Paykit::pay_without_request`]. Each reads before it writes.
    ///
    /// - While it only reads, it ends at once with [`Refusal::NotNow`]
    ///   ([`crate::NotNowReason::WaitEnded`]): nothing is saved, nothing goes out later, and the
    ///   same call can be made again at once. Two things stand all the same: a rejection or a
    ///   withdrawal may have taken back an approval of automatic payments given for that
    ///   Allowance earlier, which it does once it knows the records and before it reads on, and
    ///   an earlier answer to the same proposal, or an earlier confirmation of the same resume,
    ///   that is on its way already isn't recalled.
    /// - A proposal that is saved already returns [`crate::MessageDelivery::Kept`] and goes by
    ///   itself, once.
    /// - The end of an accepted Allowance is kept before it is written, and then counts here
    ///   whatever becomes of the call, as [`Paykit::end_allowance`] says. Its batch is saved: the
    ///   call returns, and the end goes by itself, once. Ended at a read between the two, the call
    ///   fails as where this gets no answer, and a later receive writes the end.
    /// - An acceptance, a rejection, a withdrawal or a resume after a provider loss that writes
    ///   already isn't ended: it returns its own answer, which for a resume refused there is what
    ///   stands now ([`crate::ResumeOutcome::Changed`]). The same answer made again after it
    ///   failed in its write is saved already, so it counts as writing from the start.
    /// - A confirmation of a resume that is kept already stays kept. Only the Allowance's own
    ///   confirmation, which follows it, ends, and after a provider loss the reads of what the
    ///   batch wrote. Either fails with [`Refusal::DispatchUnavailable`], as where those reads get
    ///   no answer.
    ///
    /// - A payment ends only until its attempt is journaled: nothing is paid then, not later
    ///   and not offline either, and the same payment can be made again at once. A request for a
    ///   newer Private Payment List that it queued goes out all the same. From the journal on the
    ///   payment runs until the method's answer to it is journaled (Paykit spec 7.2).
    /// - What is left then is to write that answer, which can be ended again: a payment made is
    ///   told at once as [`crate::PayOutcome::PaidOutcomeUnwritten`], a failed one with the error
    ///   of a request without an answer, and [`Paykit::resume_payments`] writes the rest. Only the
    ///   recording of a payment made offline goes on once it is being sent. A count held since
    ///   before the method answered ends this stretch at its start, so a host that wants it to
    ///   mean nothing drops it when its method answers.
    /// - Staged and automatic payments, those under an Allowance and [`Paykit::resume_payments`]
    ///   never end.
    ///
    /// Only what the own Dispatch owes is ended: a Homeserver, another identity's Dispatch and
    /// the payment method have time limits of their own. No other call counts as one of these,
    /// so the host shares `calls` with nothing else.
    pub fn calls_give_way_to(&mut self, calls: &WaitingCalls) {
        self.calls_give_way_to = Some(calls.clone());
    }

    /// From here on the call only reads, until [`Self::begin_write`].
    pub(crate) fn begin_reads(&mut self) -> Reads {
        let reading = self.calls_give_way_to.as_ref().map(|calls| {
            Arc::new(Reading {
                calls: calls.clone(),
                stretch: Mutex::new(Stretch::Reading {
                    _give_way: self.app.reads_give_way_to(calls),
                }),
            })
        });
        self.reading = reading.as_ref().map(Arc::downgrade).unwrap_or_default();
        Reads(reading)
    }

    /// As [`Self::begin_reads`], for what the call only reads after its write. One the host ended
    /// during that write goes on to its end instead, as the write does.
    pub(crate) fn begin_reads_after_write(&mut self) -> Reads {
        if self
            .calls_give_way_to
            .as_ref()
            .is_some_and(WaitingCalls::any)
        {
            return Reads(None);
        }
        self.begin_reads()
    }

    /// The call under way is about to save or send something: from here on it was made, and only a
    /// batch that asks for it gives way ([`Self::may_end`]).
    /// [`Self::submit`] does this for every batch, so only a call that writes in another way
    /// first does it itself. It does nothing in a call that the host can't end.
    ///
    /// # Errors
    ///
    /// [`TransportError::GaveWay`] when the host ended the call before: nothing may be written.
    pub(crate) fn begin_write(&self) -> std::result::Result<(), AppError> {
        let Some(reading) = self.reading.upgrade() else {
            return Ok(());
        };
        let mut stretch = reading.stretch();
        if let Stretch::Reading { .. } = *stretch {
            if reading.calls.any() {
                return Err(TransportError::GaveWay.into());
            }
            *stretch = Stretch::Writing;
        }
        Ok(())
    }

    /// The payment method's answer to the call's own payment is journaled: the host can end the
    /// call again, which then answers with what is known. It does nothing in a call that the host
    /// can't end.
    pub(crate) fn begin_report(&self) {
        let Some(reading) = self.reading.upgrade() else {
            return;
        };
        let mut stretch = reading.stretch();
        if let Stretch::Writing = *stretch {
            *stretch = Stretch::Reporting {
                _give_way: self.app.reads_give_way_to(&reading.calls),
            };
        }
    }

    /// The calls that the outcome of the call's own payment gives way to, once it is only to be
    /// written ([`Self::begin_report`]).
    pub(crate) fn may_end_report(&self) -> Option<WaitingCalls> {
        let reading = self.reading.upgrade()?;
        let reports = matches!(*reading.stretch(), Stretch::Reporting { .. });
        reports.then(|| reading.calls.clone())
    }

    /// The batch of an end was refused, and the end is kept: what is read for its next try can be
    /// ended again. It does nothing in a call that the host can't end.
    pub(crate) fn begin_next_try(&self) {
        if let Some(reading) = self.reading.upgrade() {
            *reading.stretch() = Stretch::Reading {
                _give_way: self.app.reads_give_way_to(&reading.calls),
            };
        }
    }

    /// The calls that the first try of the call's own batch gives way to, if the host can end it.
    pub(crate) fn may_end(&self) -> Option<WaitingCalls> {
        self.reading.upgrade().map(|reading| reading.calls.clone())
    }

    /// Set the call's reads apart for a step that writes something of its own, such as a receive:
    /// that isn't the call's write. The step's reads give way all the same. The caller puts back
    /// what this returns once the step ended.
    pub(crate) fn reads_apart(&mut self) -> Weak<Reading> {
        std::mem::take(&mut self.reading)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::Dispatches;
    use paykit_lib::allowances::AllowanceTerms;
    use pubky_dispatch_client::app::OpBatch;
    use pubky_dispatch_client::testing::Fault;
    use pubky_dispatch_core::ops::OpKind;

    /// Whether the host can still end the call under way as one that only reads.
    fn only_reads(app: &Paykit, calls: &WaitingCalls) -> bool {
        let _ended = calls.add();
        app.begin_write().is_err()
    }

    /// What a step of the call writes for itself, a floor or in a receive, leaves it a call that
    /// only reads. Its own batch doesn't.
    #[tokio::test]
    async fn test_reading_ends_with_the_own_batch_of_the_call_alone() {
        let w = Dispatches::new();
        let scopes = || {
            let scopes = crate::AppScopes::new().pay().allowance().manage_contacts();
            scopes.build().unwrap()
        };
        let mut wallet = Box::pin(w.join(&w.alice, "wallet", scopes())).await;
        let mut shop = Box::pin(w.join(&w.bob, "shop", scopes())).await;
        wallet.allow_connect(&shop.identity()).await.unwrap();
        shop.allow_connect(&wallet.identity()).await.unwrap();
        let calls = WaitingCalls::default();
        wallet.calls_give_way_to(&calls);
        let batch = |byte| OpBatch::new().op(OpKind::DenyPut { pubky: [byte; 32] });

        let _reads = wallet.begin_reads();
        assert!(only_reads(&wallet, &calls));
        wallet.submit_floor(batch(8)).await.unwrap();
        assert!(only_reads(&wallet, &calls), "after a floor");

        // The shop takes its proposal back, for which the receive deletes the record.
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset": "btc", "lifetime_amount_limit": "10", "period_limits": [],
            "per_payment_amount": null, "active_from": null, "expires_at": null,
            "allowed_payment_endpoint_identifiers": null
        }));
        let role = crate::AllowanceRole::Allowee;
        let proposing = shop.propose_allowance(wallet.identity(), role, terms.unwrap());
        Box::pin(proposing).await.unwrap();
        shop.flush().await.unwrap();
        wallet.receive(None).await.unwrap();
        assert_eq!(wallet.allowances().await.unwrap().len(), 1);
        let offers = shop.allowances().await.unwrap();
        shop.end_allowance(&offers[0].record).await.unwrap();
        shop.flush().await.unwrap();
        wallet.receive(None).await.unwrap();
        assert_eq!(wallet.allowances().await.unwrap().len(), 0);
        assert!(only_reads(&wallet, &calls), "after a receive");

        wallet.submit(batch(9)).await.unwrap();
        assert!(!only_reads(&wallet, &calls), "after the call's own batch");
    }

    /// Once the payment method has answered, a stop ends the call again. Without one the outcome
    /// is still written after a batch kept ahead of it, not kept behind that one.
    #[tokio::test]
    async fn test_reading_report_goes_after_a_batch_kept_ahead() {
        let w = Dispatches::new();
        let scopes = crate::AppScopes::new().pay().manage_contacts();
        let scopes = scopes.build().unwrap();
        let mut wallet = Box::pin(w.join(&w.alice, "wallet", scopes)).await;
        let calls = WaitingCalls::default();
        wallet.calls_give_way_to(&calls);
        let batch = |byte| OpBatch::new().op(OpKind::DenyPut { pubky: [byte; 32] });

        let _reads = wallet.begin_reads();
        wallet.begin_report();
        assert!(only_reads(&wallet, &calls), "nothing is written yet");
        wallet.begin_write().unwrap();
        assert!(wallet.may_end_report().is_none());
        wallet.begin_report();
        assert!(!only_reads(&wallet, &calls));
        assert!(wallet.may_end_report().is_some());

        w.alice.dispatch().fail_next(Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
        let kept = wallet.submit(batch(8)).await.unwrap_err();
        assert!(kept.kept_batch().is_some(), "{kept:?}");
        wallet.submit(batch(9)).await.unwrap();

        let _ended = calls.add();
        let ended = wallet.submit(batch(10)).await.unwrap_err();
        assert!(crate::outbound::gave_way(ended.unkept()), "{ended:?}");
    }
}
