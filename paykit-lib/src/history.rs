//! Records moved to the Homeserver (Paykit spec 6.1; Paykit wire 5.11): when what a record is
//! about is old enough that its record may have been moved, so that its absence at the
//! Dispatch no longer says it was never written.
//!
//! The date comes from signed data alone: a request's or a Private Payment List's signed
//! `created_at`, and for a Billing Period [`billing_period_date`]. A payment without a
//! request has none: its payer never creates its record twice, and for the payee the mark of
//! its settlement decides.

use crate::bodies::PaymentRequest;
use crate::error::Result;
use crate::periods::{automatic_window_end, PeriodRef};

/// How long after its date a record stays at the Dispatch at least, in milliseconds: 30 days,
/// as long as a kept batch or a kept message may still be sent again (Paykit spec 6.1, "When
/// it moves"; Paykit wire 5.11).
pub const MOVED_AFTER_MS: u64 = 2_592_000_000;

/// Whether a subject dated `date` is old, so its record may have been moved: exactly when 30
/// days have passed since on the later of the device clock and the highest service time
/// verified, in Unix milliseconds (Paykit spec 6.1; Paykit wire 5.11). A date whose 30 days
/// end past 64 bits is never old.
///
/// The service time is one verified no earlier than the answer that showed the record absent:
/// the service took the record's delete only once the 30 days had passed on its own clock, so
/// a device clock that is behind never makes a moved subject look new. One that is ahead makes
/// a subject look old too soon, which only holds back.
pub fn old(date: u64, device_time: u64, service_time: Option<u64>) -> bool {
    date.checked_add(MOVED_AFTER_MS)
        .is_some_and(|from| from <= device_time.max(service_time.unwrap_or(0)))
}

/// Whether the `deadline` of a subject shows that its record was never moved, however old the
/// subject is (Paykit spec 6.1, "Not here"; Paykit wire 5.11): a record is moved only once 30
/// days have passed since its deadline too, by the clocks of [`old`]. So while an attempt can
/// still be made its record is never one that moved, and the claim decides the payment, as it
/// does for a record that is here. A subject without a deadline shows nothing.
pub fn kept_by_deadline(
    deadline: Option<u64>,
    device_time: u64,
    service_time: Option<u64>,
) -> bool {
    deadline.is_some_and(|deadline| !old(deadline, device_time, service_time))
}

/// The date of `period` of the recurring `request`: the end of the time in which it can be
/// paid automatically ([`automatic_window_end`]; Paykit spec 6.1).
///
/// # Errors
///
/// [`crate::Error::Invalid`] if the period isn't one of the request's, or for a payment
/// deadline past 64 bits ([`PaymentRequest::attempt_deadline`]).
pub fn billing_period_date(request: &PaymentRequest, period: &PeriodRef) -> Result<u64> {
    let named = request.named_period(period)?;
    let deadline = request.attempt_deadline(Some(&named))?;
    Ok(automatic_window_end(period, deadline))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const DATE: u64 = 1_767_225_600_000;

    #[test]
    fn test_history_old_from_thirty_days_after_the_date() {
        let from = DATE + MOVED_AFTER_MS;
        assert!(old(DATE, from, None));
        assert!(!old(DATE, from - 1, None));
        assert!(!old(DATE, DATE, None));
        // A subject dated ahead of both clocks isn't old.
        assert!(!old(from, DATE, Some(DATE)));
    }

    #[test]
    fn test_history_old_by_the_later_clock() {
        let from = DATE + MOVED_AFTER_MS;
        // A device clock behind never makes a subject new again.
        assert!(old(DATE, 0, Some(from)));
        assert!(!old(DATE, 0, Some(from - 1)));
        assert!(old(DATE, from, Some(DATE)));
        assert!(!old(DATE, from - 1, Some(from - 1)));
    }

    #[test]
    fn test_history_kept_by_a_deadline_until_it_is_old_too() {
        let from = DATE + MOVED_AFTER_MS;
        assert!(kept_by_deadline(Some(DATE), from - 1, None));
        assert!(!kept_by_deadline(Some(DATE), from, None));
        // By the later clock.
        assert!(!kept_by_deadline(Some(DATE), 0, Some(from)));
        assert!(!kept_by_deadline(Some(DATE), from, Some(DATE)));
        assert!(kept_by_deadline(Some(u64::MAX), u64::MAX, None));
    }

    #[test]
    fn test_history_not_kept_without_a_deadline() {
        assert!(!kept_by_deadline(None, DATE, None));
    }

    #[test]
    fn test_history_old_never_past_64_bits() {
        assert!(!old(u64::MAX, u64::MAX, Some(u64::MAX)));
        assert!(!old(u64::MAX - MOVED_AFTER_MS + 1, u64::MAX, None));
        assert!(old(u64::MAX - MOVED_AFTER_MS, u64::MAX, None));
    }

    /// A monthly request from [`DATE`] with the payment deadline `seconds` after each start.
    fn monthly(seconds: Option<u64>) -> PaymentRequest {
        let mut body = json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": "invoice-7",
            "proposal_expires_at": null,
            "recurrence": { "every": 1, "unit": "month", "anchor": "2026-01-01T00:00:00.000Z",
                "starts_at": "2026-01-01T00:00:00.000Z", "ends_at": null }
        });
        if let Some(seconds) = seconds {
            body["payment_deadline"] = json!({ "type": "period_start", "seconds": seconds });
        }
        PaymentRequest::from_body(body.as_object().unwrap()).unwrap()
    }

    #[test]
    fn test_history_billing_period_date_is_the_end_of_its_automatic_window() {
        let february = PeriodRef {
            starts_at: DATE + 31 * 86_400_000,
            ends_at: DATE + 59 * 86_400_000,
        };
        // Without a payment deadline: the period's end.
        assert_eq!(
            billing_period_date(&monthly(None), &february).unwrap(),
            february.ends_at
        );
        // With one inside the period: the first millisecond no attempt is taken any more.
        assert_eq!(
            billing_period_date(&monthly(Some(3_600)), &february).unwrap(),
            february.starts_at + 3_600_001
        );
        // One after the period's end doesn't make the window longer.
        assert_eq!(
            billing_period_date(&monthly(Some(60 * 86_400)), &february).unwrap(),
            february.ends_at
        );
    }

    #[test]
    fn test_history_billing_period_date_refuses_another_period() {
        let other = PeriodRef {
            starts_at: DATE + 1,
            ends_at: DATE + 86_400_000,
        };
        assert!(billing_period_date(&monthly(None), &other).is_err());
    }
}
