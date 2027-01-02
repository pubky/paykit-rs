use super::*;
use crate::runtime::is_over;

const OWN: [u8; 32] = [7; 32];
const LIMIT_MS: u64 = 9;

/// A transport that answers the same each time, and a request to another person's Dispatch with the
/// status 299.
struct Answers(Result<u16, TransportError>);

fn response(status: u16) -> Response {
    Response {
        status,
        headers: Vec::new(),
        body: Vec::new(),
    }
}

impl Transport for Answers {
    fn send(&self, _: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async { self.0.clone().map(response) })
    }

    fn send_to_another(&self, _: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async { Ok(response(299)) })
    }

    fn limit_ms(&self, _: TimeoutClass) -> Option<u64> {
        Some(LIMIT_MS)
    }

    /// Over at once for [`LIMIT_MS`], and never for another time.
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            if ms != LIMIT_MS {
                std::future::pending::<()>().await;
            }
        })
    }
}

fn request(path: String) -> Request {
    Request {
        method: "GET".into(),
        origin: "https://dispatch.example".into(),
        path_and_query: path,
        headers: Vec::new(),
        body: Vec::new(),
        timeout: TimeoutClass::Ordinary,
    }
}

fn feed_of(identity: &[u8; 32]) -> String {
    format!("/v1/{}/feed?limit=1", pubky_id_text(identity))
}

/// The transport of `OWN`'s wallet over `answer`, whose last request ended in `noted`.
fn own(answer: Result<u16, TransportError>, noted: Option<TransportError>) -> Arc<OwnDispatch> {
    let dispatch = OwnDispatch::over(Arc::new(Answers(answer)));
    dispatch.belongs_to(&OWN);
    *dispatch.noted() = noted;
    dispatch
}

/// What is noted once a request to the own account ended in `answer`, after one that ended in
/// `noted`.
async fn noted_after(
    answer: Result<u16, TransportError>,
    noted: Option<TransportError>,
) -> Option<TransportError> {
    let dispatch = own(answer.clone(), noted);
    let given = dispatch.send(request(feed_of(&OWN))).await;
    assert_eq!(given, answer.map(response));
    dispatch.unanswered()
}

#[tokio::test]
async fn test_own_dispatch_takes_what_came_back_for_an_answer() {
    for answer in [
        Ok(200),
        Ok(429),
        Ok(503),
        Err(TransportError::TooLarge(1)),
        Err(TransportError::UnreadableSignedHeader { status: 200 }),
    ] {
        let noted = noted_after(answer.clone(), Some(TransportError::Timeout)).await;
        assert_eq!(noted, None, "{answer:?}");
    }
}

#[tokio::test]
async fn test_own_dispatch_notes_the_last_request_that_nothing_answered() {
    for error in [
        TransportError::Connect("offline".into()),
        TransportError::Timeout,
        TransportError::Other("closed".into()),
        TransportError::Refused("address".into()),
        TransportError::InvalidRequest("header".into()),
    ] {
        for before in [None, Some(TransportError::Other("earlier".into()))] {
            let noted = noted_after(Err(error.clone()), before).await;
            assert_eq!(noted, Some(error.clone()));
        }
    }
}

#[tokio::test]
async fn test_own_dispatch_request_its_deadline_kept_here_changes_nothing() {
    for error in [
        TransportError::FirstSendUnavailable,
        TransportError::FirstSendExpired,
    ] {
        for before in [None, Some(TransportError::Timeout)] {
            let noted = noted_after(Err(error.clone()), before.clone()).await;
            assert_eq!(noted, before, "{error:?}");
        }
    }
}

#[tokio::test]
async fn test_own_dispatch_notes_nothing_of_other_accounts() {
    let dispatch = own(Err(TransportError::Timeout), None);
    for path in [feed_of(&[8; 32]), "/v1/time".to_owned()] {
        dispatch.send(request(path)).await.unwrap_err();
        assert_eq!(dispatch.unanswered(), None);
    }
    // An answer of another is none of the own Dispatch.
    let dispatch = own(Ok(200), Some(TransportError::Timeout));
    dispatch.send(request(feed_of(&[8; 32]))).await.unwrap();
    let another = dispatch.send_to_another(request(feed_of(&OWN))).await;
    assert_eq!(another.unwrap().status, 299);
    assert_eq!(dispatch.unanswered(), Some(TransportError::Timeout));
}

#[test]
fn test_own_dispatch_identity_look_is_due_every_ten_minutes() {
    let dispatch = own(Ok(200), None);
    let looks = [
        (5, true),
        (5, false),
        (4 + DOC_CACHE_MS, false),
        // The refused ones don't count.
        (5 + DOC_CACHE_MS, true),
        (4 + 2 * DOC_CACHE_MS, false),
        (5 + 2 * DOC_CACHE_MS, true),
    ];
    for (now_ms, due) in looks {
        assert_eq!(dispatch.identity_look_due(now_ms), due, "{now_ms}");
    }
}

#[tokio::test]
async fn test_own_dispatch_notes_nothing_before_the_wallet_has_its_driver() {
    let dispatch = OwnDispatch::over(Arc::new(Answers(Err(TransportError::Timeout))));
    dispatch.send(request(feed_of(&OWN))).await.unwrap_err();
    assert_eq!(dispatch.unanswered(), None);
}

#[tokio::test]
async fn test_own_dispatch_has_the_limits_and_the_timer_of_its_transport() {
    let dispatch = own(Ok(200), None);
    assert_eq!(dispatch.limit_ms(TimeoutClass::Bulk), Some(LIMIT_MS));
    dispatch.sleep(LIMIT_MS).await;
    let mut longer = dispatch.sleep(LIMIT_MS + 1);
    assert!(!is_over(&mut longer).await);
}
