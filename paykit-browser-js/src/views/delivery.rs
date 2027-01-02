//! Where a message this app sent stands (Dispatch spec 11).

use paykit_sdk::MessageDelivery;
use pubky_dispatch_core::http::ErrorCode;
use serde::Serialize;

use crate::input::{bytes_text, WholeNumber};

/// Where a sent message stands. Times are in Unix milliseconds, and `tries` counts the deliveries
/// tried.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum MessageDeliveryView {
    /// The signed batch that queues it waits for the Dispatch.
    Kept {
        /// The batch's ID.
        batch_id: String,
    },
    /// It is queued, and is tried again.
    Queued {
        /// How often it was tried.
        tries: WholeNumber,
        /// The code of the last failure, `unknown` for one this version doesn't know.
        last_error: Option<&'static str>,
    },
    /// It waits for the recipient to let the user write to them.
    WaitingForAdmission {
        /// When the recipient's Dispatch first refused it.
        since_ms: WholeNumber,
        /// How often it was tried.
        tries: WholeNumber,
    },
    /// It waits for this app's certificate to be renewed.
    CertificateNotCurrent {
        /// When a Dispatch first refused the certificate.
        since_ms: WholeNumber,
        /// How often it was tried.
        tries: WholeNumber,
    },
    /// The recipient's inbox accepted it.
    Accepted {
        /// When.
        accepted_at_ms: WholeNumber,
    },
    /// It was refused, given up or never queued. An accepted message can come as this when the
    /// answer was lost, so look at the request or the record before sending another.
    Failed {
        /// The code of the failure, `unknown` for one this version doesn't know.
        reason: &'static str,
        /// When.
        failed_at_ms: WholeNumber,
    },
    /// A state this version doesn't know.
    Other,
}

impl From<MessageDelivery> for MessageDeliveryView {
    fn from(delivery: MessageDelivery) -> Self {
        match delivery {
            MessageDelivery::Kept { batch_id } => Self::Kept {
                batch_id: bytes_text(&batch_id),
            },
            MessageDelivery::Queued { tries, last_error } => Self::Queued {
                tries: tries.into(),
                last_error: last_error.as_deref().map(delivery_code),
            },
            MessageDelivery::WaitingForAdmission { since_ms, tries } => Self::WaitingForAdmission {
                since_ms: since_ms.into(),
                tries: tries.into(),
            },
            MessageDelivery::CertificateNotCurrent { since_ms, tries } => {
                Self::CertificateNotCurrent {
                    since_ms: since_ms.into(),
                    tries: tries.into(),
                }
            }
            MessageDelivery::Accepted { accepted_at_ms } => Self::Accepted {
                accepted_at_ms: accepted_at_ms.into(),
            },
            MessageDelivery::Failed {
                reason,
                failed_at_ms,
            } => Self::Failed {
                reason: delivery_code(&reason),
                failed_at_ms: failed_at_ms.into(),
            },
            _ => Self::Other,
        }
    }
}

/// The code of a delivery failure. The client keeps a failure only as text, which can hold what the
/// service said after its error code (`<status> <name>`, Dispatch wire 7.6), so no text of it is
/// passed on: one that names no code this version knows is `unknown`.
fn delivery_code(error: &str) -> &'static str {
    match error {
        "the batch carrying it was dropped" => "batch_dropped",
        "not sealed" => "not_sealed",
        "timed out" => "timeout",
        _ => {
            let error = error
                .strip_prefix("the batch carrying it was refused: ")
                .unwrap_or(error);
            let header = error.split_once(':').map_or(error, |(header, _)| header);
            let checked = |name: &str, status: &str| {
                ErrorCode::parse(name)
                    .filter(|code| Some(code.status()) == status.parse::<u16>().ok())
            };
            // `<status> <name> before the body was read (status <status>)`: both statuses
            // name the same answer.
            if let Some((answer, status)) = header
                .strip_suffix(')')
                .and_then(|s| s.split_once(" before the body was read (status "))
            {
                return answer
                    .split_once(' ')
                    .filter(|(named, _)| *named == status)
                    .and_then(|(_, name)| checked(name, status))
                    .map_or("unknown", ErrorCode::as_str);
            }
            let code = match header.split_once(' ') {
                Some((status, name)) => checked(name, status),
                None => ErrorCode::parse(header),
            };
            code.map_or("unknown", ErrorCode::as_str)
        }
    }
}
