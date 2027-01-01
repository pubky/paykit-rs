//! What a payment came to ([`PaymentResult`]).

use paykit_sdk::app_records::PublicAppFailure;
use paykit_sdk::{PayOutcome, PayResult};

use crate::error::WalletError;

/// The answer of a call that pays, as the SDK gives it or as the driver learned it later
/// ([`Driver::pay`](crate::driver::Driver::pay)).
#[derive(Debug)]
#[must_use = "a payment's outcome or error, and the failed apps to tell the user of"]
pub struct PaymentResult {
    /// The payment's outcome, or what refused or stopped it before money could move.
    pub outcome: Result<PayOutcome, WalletError>,
    /// The payee's apps whose public endpoints couldn't be used in this call's read
    /// ([`PayResult::public_failures`]). The text of a reason can quote what a server said: never
    /// show it.
    pub public_failures: Vec<PublicAppFailure>,
}

impl PaymentResult {
    /// The answer of a payment refused with `error` before the wallet made it.
    pub(crate) fn refused(error: WalletError) -> Self {
        Self {
            outcome: Err(error),
            public_failures: Vec::new(),
        }
    }
}

impl From<PayResult> for PaymentResult {
    fn from(result: PayResult) -> Self {
        Self {
            outcome: result.outcome.map_err(WalletError::from),
            public_failures: result.public_failures,
        }
    }
}

/// Whether `outcome` tells the payment as made, recorded or not.
pub(crate) fn is_paid(outcome: &PayOutcome) -> bool {
    matches!(
        outcome,
        PayOutcome::Paid { .. }
            | PayOutcome::PaidUnreported { .. }
            | PayOutcome::PaidOutcomeUnwritten { .. }
            | PayOutcome::RecordHeld { .. }
            | PayOutcome::RecordDivergent { .. }
    )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
