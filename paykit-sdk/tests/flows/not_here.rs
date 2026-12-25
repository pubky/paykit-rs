//! A record that isn't at the Dispatch in an account whose finished payments were moved to the
//! Homeserver (Paykit spec 6.1, "Not here"; Paykit wire 5.11).

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_sdk::{PayOptions, PayOutcome, Paykit, RequestRef};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};

use crate::allowances::write_record;
use crate::provider_loss::doubt_of;

/// Write the history record of `app`'s side `history`, as the own app that moved a record does.
pub(crate) async fn moved_some(app: &mut Paykit, history: Collection) {
    let target = RecordTarget::new(
        DispatchCollection::new(history.name(), history.fixed_policy()),
        &natural_key::history(&app.identity()),
    );
    let index = pubky_dispatch_core::enc::b64(&[7; 32]);
    let value = serde_json::json!({ "v": 1, "index": index });
    Box::pin(write_record(
        app,
        &target,
        Some(value.to_string().as_bytes()),
    ))
    .await;
}

pub(crate) type Paid = paykit_sdk::Result<PayOutcome>;

pub(crate) async fn pay(wallet: &mut Paykit, request: &RequestRef, options: PayOptions) -> Paid {
    Box::pin(wallet.pay_request(request, options)).await.outcome
}

pub(crate) fn is_paid(paid: &Paid) -> bool {
    matches!(paid, Ok(PayOutcome::Paid { .. }))
}

/// The doubt that the record of what alice pays was moved with a payment in it, and nothing
/// else, which `paid` was refused for.
pub(crate) fn moved_doubt(paid: &Paid) -> PayOptions {
    let doubt = doubt_of(paid);
    assert!(doubt.may_be_moved && !doubt.unverified_history && doubt.before_loss.is_none());
    PayOptions::default().with_may_be_paid_confirmed(doubt)
}
