//! What a swap's record answers for the Paykit attempt it pays
//! (`specs/v0.2/capabilities-and-routing.md` Section 4.2 items 5 and 6), for the host's
//! [`crate::PaymentMethod::payment`]. It is a plain function over a record read before: a
//! payment method can't call the wallet that asks it.

use crate::swap::{disputed, funding_deadline_ms, unhex};
use crate::swap_payment::{commit_of, quote_expired, refused};
use crate::swap_requests::pair_doubted;
use crate::{SwapRecordRead, WalletError};
use sha2::{Digest, Sha256};
use swap_protocol::kinds::Dir;
use swap_protocol::record::SwapRecord;

/// How the swap's lockup was spent, by a transaction the host read from the chain with at
/// least 6 confirmations.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapSpend {
    /// A claim with an output paying the record's `paykit.pay_to`, its exact address and
    /// amount, once checked against the payee's endpoint.
    PaidPayee,
    /// A claim with no such output.
    PaidOther,
    /// A refund: the provider's on a reverse swap, the owner's on a submarine one.
    Refunded,
}

/// What the host knows of a swap beside its record. Set a member only on evidence read as it
/// says; all unset is always safe.
#[derive(uniffi::Record, Clone, Default)]
pub struct SwapFacts {
    /// A submarine swap's preimage, lowercase hex, from a status or the provider's claim on
    /// chain, where the record doesn't hold it yet. Checked against the commit's payment hash.
    #[uniffi(default = None)]
    pub preimage: Option<String>,
    /// The confirmed spend of the lockup.
    #[uniffi(default = None)]
    pub spend: Option<SwapSpend>,
    /// A read of the swap's claim, made after the record's `failed_back` was seen committed,
    /// shows no open, `unknown` or possibly broadcast attempt (`specs/swap/spec.md` Section 6,
    /// "Record before revealing").
    #[uniffi(default = false)]
    pub no_claim_broadcast: bool,
    /// The txid of a reverse lockup that a conflicting transaction with 6 confirmations
    /// invalidated: as the record's `observed.funding_txid`, it counts as never seen
    /// (`specs/swap/spec.md` Section 6, "Final, then compacted"). Another txid there stands.
    #[uniffi(default = None)]
    pub invalidated_funding_txid: Option<String>,
    /// The wallet accounted for any earlier funding of a swap the user resolved, by every
    /// check of routing Section 4.2 item 5: the tip is past the latest timeout the quote
    /// allows; for a submarine swap, the invoice expired and the on-chain history since the
    /// quote has no spend it can't place; for a reverse swap, the Lightning history has no
    /// payment of the commit's payment hash, failed back or not, and neither chain nor mempool
    /// has an output paying `paykit.pay_to` since the quote. Where the record holds a contract,
    /// a payment that failed back is no bar, and the wallet also shows that nothing was ever
    /// locked (`specs/swap/spec.md` Section 6, "Several devices").
    #[uniffi(default = false)]
    pub earlier_funding_ruled_out: bool,
    /// [`swap_payment_outcome`] answered [`SwapPaymentOutcome::Failed`] for this attempt
    /// before, as the host kept it: a contract recovered later doesn't change that answer on a
    /// swap the user resolved, only evidence of payment does.
    #[uniffi(default = false)]
    pub answered_failed: bool,
}

/// What a swap answers for a Paykit attempt.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapPaymentOutcome {
    /// The payee was paid: answer `Paid` with the ordinary proof of the payee's endpoint, of
    /// the claim's output on a reverse swap, of the preimage on a submarine one.
    Paid,
    /// The swap may have been funded, and nothing yet shows how it ends: answer `Pending`.
    Pending,
    /// Nothing was funded, or nothing can pay the payee any more: answer `Failed`.
    Failed,
    /// Not known now: fail the lookup with [`crate::MethodError::Unknown`], never null nor
    /// `Pending`, which would release the payee's acceptance for a swap that may not exist.
    Unavailable,
    /// The swap doesn't pay this attempt.
    NotThisPayment,
}

/// What the swap of `read` answers for `attempt_id`, with the `facts` the host holds beside it
/// (`specs/v0.2/capabilities-and-routing.md` Section 4.2 items 5 and 6). It calls nothing, so
/// a payment method can use it in [`crate::PaymentMethod::payment`]. Read the record with
/// [`crate::NativeWallet::swap_read_record`]: only such a read tells the time, without which a
/// deadline never counts as passed. Pass the newest read you have, and read again when a status
/// arrives and after each write: an older one can miss evidence that undoes a `Failed`.
///
/// # Errors
///
/// `InvalidInput` for a record that doesn't parse, or is of another version: answer as for
/// `Unavailable`.
#[uniffi::export]
pub fn swap_payment_outcome(
    attempt_id: String,
    read: SwapRecordRead,
    facts: SwapFacts,
) -> Result<SwapPaymentOutcome, WalletError> {
    use SwapPaymentOutcome::{Failed, NotThisPayment, Paid, Pending, Unavailable};

    if read.doubtful || read.not_taken || read.flagged {
        return Ok(Unavailable);
    }
    let now_ms = read.service_time_ms;
    let record = crate::swap::known_record(read.json.as_bytes())
        .ok_or_else(|| WalletError::invalid("record"))?;
    let record = &record;
    // Another copy may show, or have shown, what this one lacks. A compacted one is final
    // whatever the others say, and an upload of it is as good.
    let doubted = record.compacted.is_none() && (read.divergent || disputed(record));
    let upload = record.compacted.is_none() && read.upload_current;
    match &record.paykit {
        Some(link) if link.attempt_id.as_ref() == Some(&attempt_id) => {}
        // Another of the conflicting copies may name the attempt.
        _ if read.divergent && doubted => return Ok(Unavailable),
        // Disputed, or rebuilt after a provider loss, it may be the swap of any attempt until
        // the user marks it as paying none. Any other names its attempt from its first write on.
        None if record.recovered == Some(true) || disputed(record) => return Ok(Unavailable),
        _ => return Ok(NotThisPayment),
    }

    // Evidence of payment decides whatever else the record holds.
    let paid = match record.dir {
        Dir::Reverse => facts.spend == Some(SwapSpend::PaidPayee),
        Dir::Submarine => [&record.preimage, &facts.preimage]
            .into_iter()
            .flatten()
            .any(|preimage| pays_invoice(record, preimage)),
    };
    if paid {
        return Ok(Paid);
    }
    if record.user_resolved && facts.answered_failed {
        return Ok(Failed);
    }

    // The chain shows that the lockup didn't pay the payee.
    let spent_elsewhere = record.dir == Dir::Reverse
        && matches!(
            facts.spend,
            Some(SwapSpend::Refunded | SwapSpend::PaidOther)
        );
    // Nothing a doubted record says ends the payment: only the chain or the user does.
    if doubted {
        let ended = spent_elsewhere || record.user_resolved && facts.earlier_funding_ruled_out;
        return Ok(match (ended, record.holds_contract()) {
            (true, _) => Failed,
            (false, true) => Pending,
            (false, false) => Unavailable,
        });
    }
    // What a provider loss may have cut from the record proves nothing.
    let proves_absence = !upload && !record.uploaded && record.recovered != Some(true);
    if !record.holds_contract() {
        // Final with no contract: refused, or past its quote. The chain shows the end of one whose
        // contract a provider loss cut.
        if record.compacted.is_some() || refused(record) || spent_elsewhere {
            return Ok(Failed);
        }
        let no_swap = if record.user_resolved {
            facts.earlier_funding_ruled_out
        } else {
            proves_absence
                && match now_ms {
                    Some(now_ms) => quote_expired(record, now_ms)?,
                    None => false,
                }
        };
        return Ok(if no_swap { Failed } else { Unavailable });
    }

    // A spend seen of the lockup disproves `unfunded`.
    // Set with `timed_out`, it no longer says that nothing can pay the payee once the record
    // shows, or may have lost, evidence of a funding: its flags stay when the swap reopens.
    let mut seen = record.clone();
    if record.dir == Dir::Reverse
        && facts.invalidated_funding_txid.is_some()
        && seen.observed.funding_txid == facts.invalidated_funding_txid
    {
        seen.observed.funding_txid = None;
    }
    let undone = pair_doubted(&seen, upload) || facts.spend.is_some();
    if record.unfunded && !undone {
        return Ok(Failed);
    }
    // An owner's refund is no failure of a submarine swap: the provider may have paid the
    // invoice and missed its own claim.
    if record.dir == Dir::Reverse {
        // Compacted, it is final, which it became only with no claim broadcast.
        let failed_back = record.failed_back
            && record.observed.claim_txid.is_none()
            && proves_absence
            && (record.compacted.is_some() || facts.no_claim_broadcast);
        if spent_elsewhere || failed_back {
            return Ok(Failed);
        }
    }
    // A compacted swap with a contract and none of the ends above was funded, and only the chain
    // tells how it ended.
    if record.compacted.is_some()
        || facts.spend.is_some()
        || record.observed.claim_txid.is_some()
        || record.funding_may_have_started(upload)
    {
        return Ok(Pending);
    }
    let deadline = funding_deadline_ms(record).ok_or_else(|| WalletError::invalid("record"))?;
    Ok(if now_ms.is_some_and(|now_ms| now_ms >= deadline) {
        Failed
    } else {
        Unavailable
    })
}

/// Whether `preimage` is the one of the payee's invoice, whose payment hash the commit names.
fn pays_invoice(record: &SwapRecord, preimage: &str) -> bool {
    let hash = match &record.compacted {
        Some(compacted) => Some(compacted.payment_hash.clone()),
        None => commit_of(record).map(|commit| commit.body.payment_hash),
    };
    let hash = hash.as_deref().and_then(unhex);
    let preimage = unhex(preimage).map(|preimage| <[u8; 32]>::from(Sha256::digest(preimage)));
    hash.is_some() && hash == preimage
}
