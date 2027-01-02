//! What the feed loop gives the page ([`Driver::follow_feed`](crate::driver::Driver::follow_feed)).

use serde::Serialize;

use super::error::ErrorView;
use super::receive::ReceiveReportView;
use crate::feed::{FeedEnd, FeedRead};
use crate::refusals::Refusals;

/// What one read of the feed gave: its report, or why it failed. The other one is `null`.
#[derive(Serialize)]
pub struct FeedReadView {
    /// The report of a read that succeeded.
    pub report: Option<ReceiveReportView>,
    /// Why the read failed.
    pub error: Option<ErrorView>,
}

impl FeedReadView {
    /// The view of `read`, whose refusal `refusals` keeps if a user may confirm it.
    pub fn new(read: FeedRead, refusals: &mut Refusals) -> Self {
        let (report, error) = match read {
            Ok(summary) => (Some(ReceiveReportView::new(summary, refusals)), None),
            Err(error) => (None, Some(ErrorView::new(&error, refusals))),
        };
        Self { report, error }
    }
}

/// How the loop ended: `Stopped`, `NotTaken` or `AlreadyFollowed` ([`FeedEnd`]).
pub fn feed_end(end: FeedEnd) -> &'static str {
    match end {
        FeedEnd::Stopped => "Stopped",
        FeedEnd::NotTaken => "NotTaken",
        FeedEnd::AlreadyFollowed => "AlreadyFollowed",
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use paykit_sdk::ReceiveSummary;
    use serde_json::json;

    use super::*;
    use crate::error::WalletError;

    #[test]
    fn test_feed_read_is_a_report_or_an_error() {
        let view = |read| {
            let view = FeedReadView::new(read, &mut Refusals::default());
            serde_json::to_value(view).unwrap()
        };
        let report = ReceiveReportView::new(ReceiveSummary::default(), &mut Refusals::default());
        let read = view(Ok(ReceiveSummary::default()));
        assert_eq!(read, json!({"report": report, "error": null}));
        let error = ErrorView::new(&WalletError::NotJoined, &mut Refusals::default());
        let failed = view(Err(WalletError::NotJoined));
        assert_eq!(failed, json!({"report": null, "error": error}));
    }

    #[test]
    fn test_feed_end_names_each_case() {
        for (end, name) in [
            (FeedEnd::Stopped, "Stopped"),
            (FeedEnd::NotTaken, "NotTaken"),
            (FeedEnd::AlreadyFollowed, "AlreadyFollowed"),
        ] {
            assert_eq!(feed_end(end), name);
        }
    }
}
