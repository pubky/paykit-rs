use super::*;
use crate::runtime::is_over;
use pubky_dispatch_client::testing::{Seeds, TestIdentity};
use pubky_dispatch_core::records::{IdentityBody, IdentityPolicy, Inbox, ListedApp};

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

const APP: [u8; 16] = [3; 16];

/// The document `version` of an account at `generation`, which lists [`APP`] or doesn't.
fn document(version: u64, generation: u64, lists: bool) -> IdentityDoc {
    let identity = TestIdentity::new(&Seeds::default(), "own");
    let inbox = Inbox::new("https://dispatch.example", [9; 32]);
    let policy = IdentityPolicy::default();
    let mut body = IdentityBody::first(identity.public(), [0; 16], inbox, policy);
    (body.version, body.generation) = (version, generation);
    if lists {
        let cert = [4; 32];
        body.apps.push(ListedApp { app_id: APP, cert });
    }
    IdentityDoc::sign(identity.key(), body).unwrap()
}

fn held(doc: IdentityDoc) -> Held {
    Held { app: APP, doc }
}

#[test]
fn test_own_dispatch_held_document_lacks_a_later_generation_and_a_removal() {
    let held = held(document(5, 2, true));
    for (found, lacks) in [
        ((6, 3, true), true),
        ((6, 3, false), true),
        ((6, 2, false), true),
        ((6, 2, true), false),
        ((5, 2, true), false),
        // Another body at the version held, and older ones.
        ((5, 2, false), false),
        ((5, 3, true), false),
        ((4, 2, false), false),
        ((6, 1, false), false),
    ] {
        let (version, generation, lists) = found;
        let doc = document(version, generation, lists);
        assert_eq!(held.lacks(&doc), lacks, "{found:?}");
    }
}

#[test]
fn test_own_dispatch_look_that_finds_nothing_new_is_due_every_ten_minutes() {
    let held = held(document(5, 2, true));
    for found in [None, Some(document(6, 2, true))] {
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
            assert_eq!(dispatch.look_due(&held, now_ms), due, "{now_ms}");
            if due {
                dispatch.found(found.clone());
            }
            assert!(!dispatch.reads_on(&held, now_ms), "{now_ms}");
        }
    }
}

#[test]
fn test_own_dispatch_look_that_finds_news_lets_two_reads_go_on_at_once_and_then_one_at_a_time() {
    let before = held(document(5, 2, true));
    let dispatch = own(Ok(200), None);
    assert!(dispatch.look_due(&before, 5));
    dispatch.found(Some(document(6, 3, true)));
    let third = 7 + READ_INTERVAL_MS;
    // Later than it could be, and the time of the next begins with it.
    let fourth = third + READ_INTERVAL_MS + 9;
    let fifth = fourth + READ_INTERVAL_MS;
    let long_after = fifth + 2 * DOC_CACHE_MS;
    for (now_ms, reads_on) in [
        (5, true),
        (7, true),
        (7, false),
        (third - 1, false),
        (third, true),
        (third, false),
        (fourth, true),
        (fifth - 1, false),
        (fifth, true),
        (long_after, true),
        (long_after, false),
    ] {
        // Not even ten minutes after the last one.
        assert!(!dispatch.look_due(&before, now_ms), "{now_ms}");
        assert_eq!(dispatch.reads_on(&before, now_ms), reads_on, "{now_ms}");
    }
    // It ends once the wallet holds the document, or a later one.
    let now_ms = long_after + READ_INTERVAL_MS;
    for version in [6, 7] {
        let after = held(document(version, 3, true));
        assert!(!dispatch.reads_on(&after, now_ms), "{version}");
    }
    assert!(dispatch.look_due(&held(document(6, 3, true)), now_ms));
    // What an earlier look found doesn't count any more.
    assert!(!dispatch.reads_on(&before, now_ms));
}

/// News found later have their own two reads, whatever went on for earlier ones.
#[test]
fn test_own_dispatch_each_look_that_finds_news_lets_two_reads_go_on_at_once() {
    let dispatch = own(Ok(200), None);
    let mut now_ms = 5;
    for version in [5, 6] {
        let before = held(document(version, version, true));
        assert!(dispatch.look_due(&before, now_ms));
        dispatch.found(Some(document(version + 1, version + 1, true)));
        for reads_on in [true, true, false] {
            assert_eq!(dispatch.reads_on(&before, now_ms), reads_on, "{version}");
        }
        now_ms += DOC_CACHE_MS;
    }
}

/// Two looks, of which either may end first.
#[test]
fn test_own_dispatch_look_takes_nothing_away_from_what_another_found() {
    let before = held(document(5, 2, true));
    let news = || Some(document(7, 3, true));
    for other in [None, Some(document(5, 2, true)), Some(document(6, 3, true))] {
        for news_last in [true, false] {
            let dispatch = own(Ok(200), None);
            assert!(dispatch.look_due(&before, 5));
            assert!(dispatch.look_due(&before, 5 + DOC_CACHE_MS));
            let ends = [news(), other.clone()];
            let ends = if news_last {
                ends.into_iter().rev().collect::<Vec<_>>()
            } else {
                ends.into()
            };
            ends.into_iter().for_each(|doc| dispatch.found(doc));
            assert!(dispatch.look().found == news(), "news last: {news_last}");
            assert!(dispatch.reads_on(&before, 5 + DOC_CACHE_MS));
        }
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
