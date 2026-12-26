//! Request records that note paid Billing Periods, and what they are refused for (Paykit spec 6.1
//! "Paid periods", Paykit wire 5.3).

use paykit_lib::records::{ActivityRecord, ActivitySide, StoredMessage};
use paykit_lib::Body;
use serde_json::{json, Value};

use super::{
    activity, base_key, bases, read_with_unknown, reader, stored_message, written, ActivityCase,
    LaterWriteCase, WrittenCase,
};
use crate::common::{pubky, Keys, ALICE};

/// The starts of the recurring request's periods from January to April.
const JANUARY: u64 = 1_769_817_600;
const FEBRUARY: u64 = 1_772_236_800;
const MARCH: u64 = 1_774_915_200;
const APRIL: u64 = 1_777_507_200;

/// `record` with the periods starting at `starts` noted, as the app that moves their records
/// writes it.
fn noting(record: &ActivityRecord, starts: &[u64]) -> ActivityRecord {
    let mut record = record.clone();
    let request = record.request.as_ref().map(StoredMessage::body);
    let Some(Body::PaymentRequest(request)) = request else {
        panic!("a request")
    };
    let recurrence = request.recurrence.unwrap();
    for start in starts {
        assert!(record.paid_periods.add(&recurrence, *start));
    }
    record
}

/// The value of `record` with `paid_periods` as given.
fn with_ranges(record: &ActivityRecord, ranges: &[(u64, u64)]) -> Vec<u8> {
    let mut value: Value = serde_json::from_slice(&record.to_json().unwrap()).unwrap();
    let ranges = ranges
        .iter()
        .map(|(first, last)| json!({ "first": first, "last": last }));
    value["paid_periods"] = ranges.collect();
    serde_json::to_vec(&value).unwrap()
}

/// Bob's record of the recurring request.
fn payees_subscription(keys: &Keys) -> ActivityRecord {
    ActivityRecord {
        request: Some(stored_message(keys, "payment_request_recurring")),
        ..activity(ActivitySide::Payee, pubky(ALICE))
    }
}

/// Records that note paid periods: alice's and bob's of the recurring request, and one whose
/// ranges follow each other without a gap, which a reader takes too.
pub(super) fn accepted(keys: &Keys) -> Vec<ActivityCase> {
    let payers = bases(keys).payer_request;
    let payees = payees_subscription(keys);
    let apart = with_ranges(&payers, &[(JANUARY, JANUARY), (FEBRUARY, FEBRUARY)]);
    let apart = ActivityRecord::read(&apart, &reader(&payers), ActivitySide::Payer).unwrap();
    let (payers_key, payees_key) = (base_key(keys, &payers), base_key(keys, &payees));
    vec![
        (
            "a payer's request record noting paid periods, in a range for each run of them",
            noting(&payers, &[APRIL, FEBRUARY, JANUARY]),
            payers_key,
        ),
        (
            "a payee's request record noting a credited period",
            noting(&payees, &[JANUARY]),
            payees_key,
        ),
        (
            "a request record noting two periods that follow each other in a range each",
            apart,
            payers_key,
        ),
    ]
}

/// The member where no record has it, and out of shape.
pub(super) fn refused(keys: &Keys) -> Vec<WrittenCase> {
    let b = bases(keys);
    let one_time = ActivityRecord {
        request: Some(stored_message(keys, "payment_request")),
        ..activity(ActivitySide::Payer, b.payer_request.counterparty)
    };
    let january = (JANUARY, JANUARY);
    let cases: [(_, &ActivityRecord, &[(u64, u64)]); 5] = [
        (
            "paid_periods in the request record of a one-time request",
            &one_time,
            &[january],
        ),
        ("paid_periods in a period record", &b.period, &[january]),
        (
            "paid_periods with a range that ends before it starts",
            &b.payer_request,
            &[(FEBRUARY, JANUARY)],
        ),
        (
            "paid_periods with ranges that share a period",
            &b.payer_request,
            &[(JANUARY, FEBRUARY), (FEBRUARY, APRIL)],
        ),
        (
            "paid_periods not ascending",
            &b.payer_request,
            &[(APRIL, APRIL), january],
        ),
    ];
    cases
        .into_iter()
        .map(|(name, record, ranges)| {
            let value = with_ranges(record, ranges);
            (name, record.side, value, base_key(keys, record))
        })
        .collect()
}

/// Later writes of a record seen to note a period: one that notes the period after it too, and
/// one, from a copy without the note, that doesn't note it.
pub(super) fn later_writes(keys: &Keys) -> (LaterWriteCase, LaterWriteCase) {
    let base = bases(keys).payer_request;
    let key = base_key(keys, &base);
    let seen = noting(&base, &[JANUARY]);
    (
        (
            "a write noting the paid period after the one seen",
            true,
            seen.clone(),
            noting(&seen, &[FEBRUARY]),
            key,
        ),
        (
            "a write that doesn't note a paid period seen",
            false,
            seen,
            noting(&base, &[FEBRUARY]),
            key,
        ),
    )
}

/// A range keeps a member that this version doesn't know when the record is written again, also as
/// it grows at either end. Of two that become one, the earlier keeps its own (Paykit wire 5).
#[test]
fn test_paid_periods_ranges_keep_unknown_members() {
    let base = bases(&Keys::from_seeds()).payer_request;
    let read = read_with_unknown(
        &noting(&base, &[JANUARY, APRIL]),
        &[
            ("/paid_periods/0", "later", json!({ "of": "January" })),
            ("/paid_periods/1", "later", json!("April")),
        ],
    );
    let january =
        |last: u64| json!({ "first": JANUARY, "last": last, "later": { "of": "January" } });
    let april = |first: u64| json!({ "first": first, "last": APRIL, "later": "April" });
    for (add, ranges) in [
        (&[][..], json!([january(JANUARY), april(APRIL)])),
        (&[FEBRUARY], json!([january(FEBRUARY), april(APRIL)])),
        (&[MARCH], json!([january(JANUARY), april(MARCH)])),
        (&[FEBRUARY, MARCH], json!([january(APRIL)])),
    ] {
        let mut record = noting(&read, add);
        record.status = Some("accepted".into());
        assert_eq!(written(&record)["paid_periods"], ranges, "{add:?}");
    }
    // A new range has none, and one that it moves keeps its own.
    let member = [("/paid_periods/0", "later", json!("April"))];
    let read = read_with_unknown(&noting(&base, &[APRIL]), &member);
    let new = json!({ "first": JANUARY, "last": JANUARY });
    assert_eq!(
        written(&noting(&read, &[JANUARY]))["paid_periods"],
        json!([new, april(APRIL)])
    );
}
