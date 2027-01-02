//! The values a page gets, and those its payment method gets: plain data that a worker can post to its
//! page.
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
pub mod method;
pub mod notice;
pub mod payee;
pub mod payment;
pub mod peer;
pub mod receipt;
pub mod receive;
pub mod refusal;
pub mod request;

use paykit_lib::periods::PeriodRef;
use paykit_lib::Rate;
use paykit_sdk::{ActivityList, PaymentAmount, PaymentEndpointIdentifier, RequestRef};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::input::{bytes_text, pubky_id_text, WholeNumber};

/// A function that names the case of an enum as the enum does, and the list of every name it gives.
/// Of an enum that may grow, the last arm names the cases this version doesn't know.
macro_rules! case_names {
    (
        $(#[$doc:meta])*
        $visibility:vis fn $function:ident($source:ident) in $names:ident {
            $($case:ident,)+ $(_ => $unknown:literal,)?
        }
    ) => {
        $(#[$doc])*
        $visibility fn $function(value: $source) -> &'static str {
            match value {
                $($source::$case { .. } => stringify!($case),)+
                $(_ => $unknown,)?
            }
        }

        /// The names that the function above gives.
        #[cfg(all(test, not(target_arch = "wasm32")))]
        pub(super) const $names: &[&str] = &[$(stringify!($case),)+ $($unknown,)?];
    };
}
use case_names;

/// An amount of an asset, as the SDK's decimal text.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

/// How much of the rate's asset one unit of another costs.
impl From<&Rate> for AmountView {
    fn from(rate: &Rate) -> Self {
        Self {
            asset: rate.asset().as_str().to_owned(),
            value: rate.value().as_str().to_owned(),
        }
    }
}

/// What one read of the user's activity records found (Paykit spec 6).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityListView<T> {
    /// The entries.
    pub entries: Vec<T>,
    /// How many records the wallet can't open, whatever they hold.
    pub left_out: WholeNumber,
    /// How many payments have their records at the user's Homeserver and not here, whatever was
    /// asked for. This package can't load them.
    pub not_loaded: WholeNumber,
    /// Whether the wallet has listed all the records. While `false`, entries may be missing or old:
    /// nothing here says then that something isn't paid or doesn't exist. Reading the feed ends it.
    pub complete: bool,
}

impl<T> ActivityListView<T> {
    /// The view of `list`, each entry as `view` shows it.
    fn new<E>(list: ActivityList<E>, view: impl FnMut(E) -> T) -> Self {
        Self {
            left_out: list.left_out.into(),
            not_loaded: list.not_loaded.into(),
            complete: list.complete,
            entries: list.entries.into_iter().map(view).collect(),
        }
    }
}

/// A Payment Request, by its payee and its request hash (Paykit wire 1.5). The page passes it back
/// as it is to name the request ([`request_id`](crate::input::request_id)).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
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

/// An object that others wrote, or a payment method's proof, as JSON text. Given as an object, its
/// integers above 2^53 would be rounded in JavaScript.
pub(crate) fn json_text(object: Map<String, Value>) -> String {
    Value::Object(object).to_string()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
