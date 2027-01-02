//! What an enrollment gives the page to go on with ([`crate::enrollment`]).

use serde::Serialize;

use crate::enrollment::{EnrollmentInfo, EnrollmentRequest};
use crate::input::bytes_text;

/// What a page needs to open the user's sign-in request.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollmentInfoView {
    /// The App ID.
    pub app_id: String,
    /// The Homeserver capabilities to ask for ([`EnrollmentInfo::capabilities`]).
    pub capabilities: String,
}

impl From<EnrollmentInfo> for EnrollmentInfoView {
    fn from(info: EnrollmentInfo) -> Self {
        Self {
            app_id: bytes_text(&info.app_id),
            capabilities: info.capabilities,
        }
    }
}

/// The signed app request to deliver with the sign-in.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollmentRequestView {
    /// The App ID.
    pub app_id: String,
    /// The hash of the signed request, which the approval names.
    pub request_hash: String,
    /// The bytes of the signed request.
    pub signed_request: String,
}

impl From<EnrollmentRequest> for EnrollmentRequestView {
    fn from(request: EnrollmentRequest) -> Self {
        Self {
            app_id: bytes_text(&request.app_id),
            request_hash: bytes_text(&request.request_hash),
            signed_request: bytes_text(&request.signed_request),
        }
    }
}
