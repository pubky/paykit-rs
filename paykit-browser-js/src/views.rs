//! The values a page gets: plain data that a worker can post to its page.
//!
//! Each shape is a struct or an enum that `serde` writes as JSON, in the encodings of
//! [`input`](crate::input), and `js`, on `wasm32-unknown-unknown` only, makes a JavaScript value of
//! that JSON. Names and fields are
//! those of the Swift and Kotlin bindings (`paykit-ffi`), in lowerCamelCase. A value that comes in
//! several cases names its case in `kind`, and a case this version doesn't know is `Other`.
//!
//! The shapes hold what the page is to show, such as who sent a message, so none has a `Debug`
//! that could carry it into a log. None holds a secret or the text of a server's answer.

pub mod delivery;
pub mod enrollment;
pub mod error;
pub mod event;
pub mod feed;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub mod js;
pub mod notice;
pub mod peer;
pub mod receive;
pub mod refusal;

use paykit_lib::periods::PeriodRef;
use paykit_sdk::{PaymentAmount, PaymentEndpointIdentifier, RequestRef};
use serde::Serialize;

use crate::input::{bytes_text, pubky_id_text, WholeNumber};

/// The name of a case of an enum that may grow: that of the case in the SDK, or `Other`.
macro_rules! case_name {
    ($value:expr, $source:ident { $($case:ident),+ $(,)? }) => {
        match $value {
            $($source::$case { .. } => stringify!($case),)+
            _ => "Other",
        }
    };
}
use case_name;

/// An amount of an asset, as the SDK's decimal text.
#[derive(Serialize)]
pub struct AmountView {
    /// The asset.
    pub asset: String,
    /// The amount in whole units of the asset.
    pub value: String,
}

impl From<&PaymentAmount> for AmountView {
    fn from(amount: &PaymentAmount) -> Self {
        Self {
            asset: amount.asset.as_str().to_owned(),
            value: amount.value.as_str().to_owned(),
        }
    }
}

/// A Payment Request, by its payee and its request hash (Paykit wire 1.5).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestIdView {
    /// The payee's Pubky ID.
    pub payee: String,
    /// The request hash.
    pub request_hash: String,
}

impl From<RequestRef> for RequestIdView {
    fn from(request: RequestRef) -> Self {
        Self {
            payee: pubky_id_text(&request.payee),
            request_hash: bytes_text(&request.request_hash),
        }
    }
}

/// A Billing Period, by its two times in Unix milliseconds (Paykit wire 4.4).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingPeriodView {
    /// When it starts.
    pub starts_at: WholeNumber,
    /// When it ends.
    pub ends_at: WholeNumber,
}

impl From<PeriodRef> for BillingPeriodView {
    fn from(period: PeriodRef) -> Self {
        Self {
            starts_at: period.starts_at.into(),
            ends_at: period.ends_at.into(),
        }
    }
}

/// The texts of Payment Endpoint Identifiers.
fn identifiers(endpoints: &[PaymentEndpointIdentifier]) -> Vec<String> {
    endpoints.iter().map(|id| id.as_str().to_owned()).collect()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
