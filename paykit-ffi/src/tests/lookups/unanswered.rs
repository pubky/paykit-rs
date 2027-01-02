//! While the wallet's own Dispatch gives no answer, `receive` asks beside the wallet whether it
//! answers again, and the wallet is free for its other calls (Dispatch spec 8.2).

use super::*;
use crate::tests::{removed_app::told, statement::reopen_faulty, storage::connect};
use pubky_dispatch_client::{
    app::UPKEEP_READ_MS,
    store::Fault,
    transport::{FirstSend, Request, Response, TimeoutClass, Transport},
};
use pubky_dispatch_core::records::{IdentityDoc, IDENTITY_PATH};

const FEED: &str = "GET feed";
const OPS: &str = "POST ops";
/// A read that the Dispatch holds for a while, as the question and a wait of the host are.
const WAIT: &str = "GET feed wait";

/// What becomes of the wallet's requests.
#[derive(Clone, Copy, PartialEq)]
enum Line {
    Answers,
    /// Each one waits until this ends.
    Silent,
    /// Each one ends at its time limit.
    TimesOut,
    /// Those to other accounts end at their time limit.
    OthersTimeOut,
    /// None can connect.
    Offline,
    /// The transport may not connect to the address.
    Refused,
    /// Each one is answered with this HTTP status.
    Refuses(u16),
}

/// A host's transport whose Dispatch can stop answering.
struct Way {
    inner: Arc<dyn Transport>,
    own: String,
    line: watch::Sender<Line>,
    limit: Duration,
    /// The requests to the wallet's own account, in their order.
    asked: Mutex<Vec<String>>,
}

impl Way {
    /// The answer to `request` when it isn't left to the Dispatch.
    async fn answer(&self, request: &Request) -> Result<Option<Response>, TransportError> {
        let mut path = request.path_and_query.split(['/', '?']).skip(2);
        let own = path.next() == Some(&self.own);
        if let (true, Some(route)) = (own, path.next()) {
            let waits = request.path_and_query.contains("wait=");
            let waits = if waits { " wait" } else { "" };
            let request = format!("{} {route}{waits}", request.method);
            self.asked.lock().unwrap().push(request);
        }
        let mut line = self.line.subscribe();
        let line = *line.wait_for(|line| *line != Line::Silent).await.unwrap();
        match line {
            Line::TimesOut => {}
            Line::OthersTimeOut if !own => {}
            Line::Offline => return Err(TransportError::Connect("offline".into())),
            Line::Refused => return Err(TransportError::Refused("address".into())),
            Line::Refuses(status) => {
                return Ok(Some(Response {
                    status,
                    headers: Vec::new(),
                    body: Vec::new(),
                }))
            }
            _ => return Ok(None),
        }
        tokio::time::sleep(self.limit).await;
        Err(TransportError::Timeout)
    }

    /// The requests since the last look.
    fn taken(&self) -> Vec<String> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }

    /// Where the question stands among the requests since the last look, which bring a read.
    #[track_caller]
    fn questions(&self) -> Vec<usize> {
        let asked = self.taken();
        assert!(asked.iter().any(|made| made == FEED), "{asked:?}");
        let made = asked.iter().enumerate();
        made.filter(|(_, made)| *made == WAIT)
            .map(|(at, _)| at)
            .collect()
    }

    #[track_caller]
    fn asked_for<'a>(&'a self, request: &'a str) -> impl Future<Output = ()> + 'a {
        soon(async move {
            while !self
                .asked
                .lock()
                .unwrap()
                .iter()
                .any(|made| made == request)
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    }
}

impl Transport for Way {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            match self.answer(&request).await? {
                Some(answer) => Ok(answer),
                None => self.inner.send(request).await,
            }
        })
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(async move {
            match self.answer(&request).await? {
                Some(answer) => Ok(answer),
                None => self.inner.send_before(request, first).await,
            }
        })
    }

    fn limit_ms(&self, _: TimeoutClass) -> Option<u64> {
        self.limit.as_millis().try_into().ok()
    }
}

struct Open {
    wallet: Arc<NativeWallet>,
    way: Arc<Way>,
    host: Arc<crate::WalletHost>,
    app_id: Vec<u8>,
    root: tempfile::TempDir,
}

/// A wallet that read its feed to the end, over a [`Way`] whose requests end after `limit`.
async fn open(world: &World, limit: Duration) -> TestResult<Open> {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        request: true,
        ..Default::default()
    };
    let enrolled = enrolled_wallet(world, root.path(), account.clone(), scopes, None);
    let (_, wallet, app_id, _) = Box::pin(enrolled).await?;
    let own = pubky_id(&crate::fixed(wallet.identity().await?, "identity")?);
    wallet.shutdown().await?;
    let mut host = Arc::into_inner(configured_host(world, root.path(), account, None)).unwrap();
    let way = Arc::new(Way {
        inner: host.transport.clone(),
        own,
        line: watch::Sender::new(Line::Answers),
        limit,
        asked: Mutex::default(),
    });
    host.transport = way.clone();
    let host = Arc::new(host);
    let wallet = host.load(app_id.clone()).await?;
    while Box::pin(wallet.receive()).await?.more {}
    Ok(Open {
        wallet,
        way,
        host,
        app_id,
        root,
    })
}

fn receive_beside(wallet: &Arc<NativeWallet>) -> Reading {
    let wallet = wallet.clone();
    tokio::spawn(async move { wallet.receive().await })
}

const LIMIT: Duration = Duration::from_millis(50);

type Reading = JoinHandle<Result<crate::WalletReceiveReport, WalletError>>;

/// A stall after the wallet met its shop and a payer: the first receive got no answer, the
/// second one asks whether there is one, and a request to the payer is on its first try.
struct Stall {
    open: Open,
    seller: Paykit,
    payer: Paykit,
    reading: Reading,
    asking: JoinHandle<Result<SentRequest, WalletError>>,
}

const REFERENCE: &str = "in the stall";

async fn stall(world: &World) -> TestResult<Stall> {
    let open = Box::pin(open(world, LIMIT)).await?;
    let (wallet, way) = (&open.wallet, &open.way);
    let mut seller = Box::pin(shop(world, &open.host, wallet)).await?;
    Box::pin(requested(&mut seller, wallet, "before")).await?;
    let (peer, payer) = Box::pin(contact(world, &open.host, wallet)).await?;
    while soon(wallet.receive()).await?.more {}

    way.line.send_replace(Line::TimesOut);
    for asked in [FEED, WAIT] {
        way.taken();
        let read = soon(wallet.receive()).await;
        told(read, "outcome_unknown", "transport_no_answer");
        assert_eq!(way.taken(), [asked]);
    }

    way.line.send_replace(Line::Silent);
    let reading = receive_beside(wallet);
    way.asked_for(WAIT).await;
    let asking = ask(wallet, peer, REFERENCE);
    way.asked_for(OPS).await;
    assert!(!reading.is_finished() && !asking.is_finished());
    Ok(Stall {
        open,
        seller,
        payer,
        reading,
        asking,
    })
}

/// The app is killed while the request is on its first try: it was saved, and the wallet opened
/// next sends it.
async fn request_in_a_stall_survives_a_kill(world: &World) -> TestResult {
    let mut stall = Box::pin(stall(world)).await?;
    let left = tempfile::tempdir()?;
    let copy = left.path().join("wallet.sqlite");
    connect(&stall.open.root.path().join("wallet.sqlite"))
        .execute("VACUUM INTO ?1", [copy.to_str().ok_or("path")?])?;
    stall.open.way.line.send_replace(Line::TimesOut);
    assert!(soon(stall.reading).await?.is_err());
    let _ = soon(stall.asking).await?;
    soon(stall.open.wallet.shutdown()).await?;

    let account = Arc::new(Account::open(left.path(), world.clock().clone()));
    let host = configured_host(world, left.path(), account, None);
    let wallet = soon(host.load(stall.open.app_id)).await?;
    while soon(wallet.receive()).await?.more {}
    let sent = soon(wallet.payee_activity()).await?.entries;
    let references: Vec<_> = sent.iter().map(|sent| &sent.payment_reference).collect();
    assert_eq!(references, [&Some(REFERENCE.to_owned())]);
    soon(wallet.flush()).await?;
    received(&mut stall.payer, "paykit.payment_request", 1).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_receive_in_a_stall_leaves_a_request_saved_for_the_next_start() {
    run(Backend::Scripted, request_in_a_stall_survives_a_kill);
    run(Backend::Service, request_in_a_stall_survives_a_kill);
}

/// Once the Dispatch answers, the receive that asked reads what came meanwhile, the request goes
/// once, and the receives after that ask nothing more than before.
async fn stall_ends(world: &World) -> TestResult {
    let Stall {
        open:
            Open {
                wallet,
                way,
                root: _root,
                ..
            },
        mut seller,
        mut payer,
        mut reading,
        asking,
    } = Box::pin(stall(world)).await?;
    let buyer = crate::fixed(wallet.identity().await?, "identity")?;
    let sent = seller.send_request(buyer, draft("meanwhile").try_into()?);
    let sent = Box::pin(sent).await?.msg_id;
    way.line.send_replace(Line::Answers);
    let mut applied = Vec::new();
    loop {
        let report = soon(reading).await??;
        applied.extend(report.applied);
        if !report.more {
            break;
        }
        reading = receive_beside(&wallet);
    }
    assert_eq!(applied, [sent]);
    soon(asking).await??;
    received(&mut payer, "paykit.payment_request", 1).await?;
    while soon(wallet.receive()).await?.more {}
    way.taken();
    soon(wallet.receive()).await?;
    assert_eq!(way.taken(), [FEED]);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_receive_after_a_stall_reads_everything() {
    run(Backend::Scripted, stall_ends);
    run(Backend::Service, stall_ends);
}

/// A second request ends the wait of the first one, whose time limit is far away: both are saved
/// then, also for the wallet opened next. A call that only reads ends no wait. The next receive
/// first asks whether the Dispatch answers, and after the stall each request goes once.
async fn second_request_ends_the_first_wait(world: &World) -> TestResult {
    let open = Box::pin(open(world, Duration::from_secs(3_600))).await?;
    let (wallet, way) = (&open.wallet, &open.way);
    let (peer, mut payer) = Box::pin(contact(world, &open.host, wallet)).await?;
    while soon(wallet.receive()).await?.more {}
    let tries = tries_to_any(world, &[peer]);
    way.line.send_replace(Line::Silent);
    way.taken();
    let first = ask(wallet, peer, "first");
    way.asked_for(OPS).await;
    let reads = wallet.clone();
    let reading = tokio::spawn(async move { reads.payee_activity().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!first.is_finished() && !reading.is_finished());

    let second = soon(ask(wallet, peer, "second")).await??;
    let first = soon(first).await??;
    soon(reading).await??;
    for sent in [&first, &second] {
        let delivery = &sent.delivery;
        assert!(
            matches!(delivery, crate::MessageDelivery::Kept { .. }),
            "{delivery:?}"
        );
    }
    let left = tempfile::tempdir()?;
    let copy = left.path().join("wallet.sqlite");
    connect(&open.root.path().join("wallet.sqlite"))
        .execute("VACUUM INTO ?1", [copy.to_str().ok_or("path")?])?;
    let account = Arc::new(Account::open(left.path(), world.clock().clone()));
    let host = configured_host(world, left.path(), account, None);
    let killed = soon(host.load(open.app_id.clone())).await?;
    for sent in [&first, &second] {
        let told = soon(killed.message_delivery(sent.msg_id.clone())).await?;
        assert_eq!(told.as_ref(), Some(&sent.delivery));
    }
    soon(killed.shutdown()).await?;

    way.taken();
    let reading = receive_beside(wallet);
    way.asked_for(WAIT).await;
    way.line.send_replace(Line::Answers);
    as_time_passes(world, reading).await??;
    received(&mut payer, "paykit.payment_request", 2).await?;
    for sent in [first, second] {
        let told = soon(wallet.message_delivery_after_try(sent.msg_id)).await?;
        assert!(
            matches!(told, Some(crate::MessageDelivery::Accepted { .. })),
            "{told:?}"
        );
    }
    assert_eq!(tries.load(Ordering::SeqCst), 2, "one try for each");
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_second_request_in_a_stall_ends_the_first_ones_wait() {
    run(Backend::Scripted, second_request_ends_the_first_wait);
    run(Backend::Service, second_request_ends_the_first_wait);
}

/// A request the Dispatch answers with a `503` is saved too, but it was an answer: the next
/// receive reads at once.
async fn refused_request_was_answered(world: &World) -> TestResult {
    let open = Box::pin(open(world, LIMIT)).await?;
    let (wallet, way) = (&open.wallet, &open.way);
    let (peer, _payer) = Box::pin(contact(world, &open.host, wallet)).await?;
    while soon(wallet.receive()).await?.more {}
    way.line.send_replace(Line::Refuses(503));
    let sent = soon(ask(wallet, peer, "refused")).await??;
    let delivery = &sent.delivery;
    assert!(
        matches!(delivery, crate::MessageDelivery::Kept { .. }),
        "{delivery:?}"
    );
    way.line.send_replace(Line::Answers);
    way.taken();
    soon(wallet.receive()).await?;
    assert_eq!(way.questions(), [0; 0]);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_receive_after_a_refused_request_asks_nothing_first() {
    run(Backend::Scripted, refused_request_was_answered);
    run(Backend::Service, refused_request_was_answered);
}

/// The wallet sends what it saved, gets no answer, and a receive asks beside it whether there is
/// one: a further request is saved at once all the same. After the stall each goes once, with no
/// call of the host for it.
async fn saved_requests_wait_for_no_question(world: &World) -> TestResult {
    let Open {
        wallet,
        way,
        host,
        root: _root,
        ..
    } = Box::pin(open(world, LIMIT)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    let tries = tries_to_any(world, &[peer]);
    way.line.send_replace(Line::TimesOut);
    let first = soon(ask(&wallet, peer, "first")).await??;
    way.line.send_replace(Line::Silent);
    way.taken();
    let second = soon(ask(&wallet, peer, "second")).await??;
    // Before it sends a batch again that may have arrived, the wallet reads the service's time.
    way.asked_for(FEED).await;
    way.taken();
    let reading = receive_beside(&wallet);
    // The question's first step ends the send, which begins again beside the question.
    way.asked_for(WAIT).await;
    way.asked_for(FEED).await;
    let third = soon(ask(&wallet, peer, "third")).await??;
    assert!(!reading.is_finished());
    for sent in [&first, &second, &third] {
        let delivery = &sent.delivery;
        assert!(
            matches!(delivery, crate::MessageDelivery::Kept { .. }),
            "{delivery:?}"
        );
    }

    way.line.send_replace(Line::Answers);
    as_time_passes(world, reading).await??;
    received(&mut payer, "paykit.payment_request", 3).await?;
    for sent in [first, second, third] {
        let told = soon(wallet.message_delivery_after_try(sent.msg_id)).await?;
        assert!(
            matches!(told, Some(crate::MessageDelivery::Accepted { .. })),
            "{told:?}"
        );
    }
    assert_eq!(tries.load(Ordering::SeqCst), 3, "one try for each");
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_receive_in_a_stall_holds_up_no_saved_request() {
    run(Backend::Scripted, saved_requests_wait_for_no_question);
    run(Backend::Service, saved_requests_wait_for_no_question);
}

/// While the Dispatch answers, a receive makes the one request it needs, also after a wait that
/// says to read though nothing came.
async fn answered_reads_ask_nothing_more(world: &World) -> TestResult {
    let Open {
        wallet,
        way,
        root: _root,
        ..
    } = Box::pin(open(world, Duration::from_secs(60))).await?;
    way.taken();
    soon(wallet.receive()).await?;
    assert!(matches!(
        as_time_passes(world, wallet.feed_wait(1)).await?,
        FeedWake::Quiet
    ));
    world.advance_ms(UPKEEP_READ_MS);
    let wake = as_time_passes(world, wallet.feed_wait(1)).await?;
    assert!(matches!(wake, FeedWake::ReadNow));
    assert_eq!(way.taken(), [FEED, WAIT, WAIT]);
    soon(wallet.receive()).await?;
    assert_eq!(way.questions(), [0; 0]);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_receive_asks_nothing_more_while_the_dispatch_answers() {
    run(Backend::Scripted, answered_reads_ask_nothing_more);
    run(Backend::Service, answered_reads_ask_nothing_more);
}

/// A wait for the feed that ran out of time, and one that couldn't connect, leave the next
/// receive to ask first.
async fn unanswered_waits_count_too(world: &World) -> TestResult {
    let Open {
        wallet,
        way,
        root: _root,
        ..
    } = Box::pin(open(world, LIMIT)).await?;
    for connects in [true, false] {
        if connects {
            way.line.send_replace(Line::TimesOut);
        } else {
            world.unreachable("GET", "/feed");
        }
        let wake = as_time_passes(world, wallet.feed_wait(1)).await?;
        assert!(matches!(wake, FeedWake::ReadNow));
        way.line.send_replace(Line::Answers);
        way.taken();
        as_time_passes(world, wallet.receive()).await?;
        assert_eq!(way.questions(), [0]);
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_receive_asks_first_after_a_wait_without_an_answer() {
    run(Backend::Scripted, unanswered_waits_count_too);
}

/// A write whose first try got no answer leaves the next receive to ask first too: the receive
/// would send the write again before it reads.
async fn unanswered_write_counts_too(world: &World) -> TestResult {
    let Open {
        wallet,
        way,
        host,
        root: _root,
        ..
    } = Box::pin(open(world, LIMIT)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    way.line.send_replace(Line::TimesOut);
    let sent = soon(ask(&wallet, peer, REFERENCE)).await??;
    assert!(matches!(sent.delivery, crate::MessageDelivery::Kept { .. }));
    way.taken();
    let read = soon(wallet.receive()).await;
    told(read, "outcome_unknown", "transport_no_answer");
    assert_eq!(way.taken(), [WAIT]);

    way.line.send_replace(Line::Answers);
    as_time_passes(world, wallet.receive()).await?;
    assert_eq!(way.questions(), [0]);
    // The write goes with the read, and its message after it with no flush.
    received(&mut payer, "paykit.payment_request", 1).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_receive_asks_first_after_a_write_without_an_answer() {
    run(Backend::Scripted, unanswered_write_counts_too);
}

/// Without a connection each receive fails at once, as the first one does. The first one with a
/// connection again reads.
async fn offline_receives_fail_at_once(world: &World) -> TestResult {
    // Longer than the test waits for a call: none may come near a time limit.
    let limit = Duration::from_secs(600);
    let Open {
        wallet,
        way,
        root: _root,
        ..
    } = Box::pin(open(world, limit)).await?;
    way.line.send_replace(Line::Offline);
    for asked in [FEED, WAIT, WAIT] {
        way.taken();
        told(soon(wallet.receive()).await, "retry_later", "transport");
        assert_eq!(way.taken(), [asked]);
    }
    way.line.send_replace(Line::Answers);
    as_time_passes(world, wallet.receive()).await?;
    assert_eq!(way.questions(), [0]);
    soon(wallet.receive()).await?;
    assert_eq!(way.questions(), [0; 0]);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_receive_offline_fails_at_once_and_reads_once_online() {
    run(Backend::Scripted, offline_receives_fail_at_once);
}

/// The error of a receive that asked is that of its question, which a read would have ended in,
/// whatever an earlier request ended in.
async fn questions_tell_their_own_error(world: &World) -> TestResult {
    let Open {
        wallet,
        way,
        root: _root,
        ..
    } = Box::pin(open(world, LIMIT)).await?;
    for (line, case, code) in [
        (Line::Offline, "retry_later", "transport"),
        (Line::TimesOut, "outcome_unknown", "transport_no_answer"),
        (Line::Refused, "not_sent", "transport_refused"),
    ] {
        way.line.send_replace(line);
        for (earlier, asked) in [
            (None, FEED),
            (Some(TransportError::FirstSendExpired), WAIT),
            (Some(TransportError::Other("earlier".into())), WAIT),
        ] {
            wallet.transport.unanswered.send_replace(earlier);
            way.taken();
            told(soon(wallet.receive()).await, case, code);
            assert_eq!(way.taken(), [asked]);
        }
    }
    Ok(())
}

#[test]
fn test_receive_tells_the_error_of_its_own_question() {
    run(Backend::Scripted, questions_tell_their_own_error);
}

/// A contact whose Dispatch gives no answer makes no receive of the wallet ask first.
async fn silent_contact_counts_for_nothing(world: &World) -> TestResult {
    let Open {
        wallet,
        way,
        host,
        root: _root,
        ..
    } = Box::pin(open(world, LIMIT)).await?;
    let (peer, _) = Box::pin(contact(world, &host, &wallet)).await?;
    while soon(wallet.receive()).await?.more {}
    way.line.send_replace(Line::OthersTimeOut);
    let tries = tries_of(&wallet, soon(ask(&wallet, peer, REFERENCE)).await??.msg_id).await?;
    assert!(tries > 0);
    way.taken();
    soon(wallet.receive()).await?;
    assert_eq!(way.questions(), [0; 0]);
    wallet.shutdown().await?;
    Ok(())
}

/// How often the queued message `msg_id` was tried, once its try has ended.
async fn tries_of(wallet: &NativeWallet, msg_id: String) -> TestResult<u64> {
    soon(wallet.flush()).await?;
    match soon(wallet.message_delivery(msg_id)).await? {
        Some(crate::MessageDelivery::Queued { tries, .. }) => Ok(tries),
        other => Err(format!("{other:?}").into()),
    }
}

#[test]
fn test_receive_asks_nothing_more_for_a_silent_contact() {
    run(Backend::Scripted, silent_contact_counts_for_nothing);
}

/// An answer that is an error is an answer: the receive reads, and tells what it did before.
async fn refusals_are_answers(world: &World) -> TestResult {
    let Open {
        wallet,
        way,
        root: _root,
        ..
    } = Box::pin(open(world, LIMIT)).await?;
    for status in [429, 500, 503, 403] {
        way.line.send_replace(Line::Refuses(status));
        way.taken();
        let before = soon(wallet.receive()).await.map(|report| report.stopped);
        let read = way.taken();
        assert!(!read.iter().any(|made| made == WAIT), "{read:?}");

        way.line.send_replace(Line::TimesOut);
        assert!(soon(wallet.receive()).await.is_err());
        way.line.send_replace(Line::Refuses(status));
        way.taken();
        let now = soon(wallet.receive()).await.map(|report| report.stopped);
        assert_eq!(format!("{now:?}"), format!("{before:?}"));
        assert_eq!(way.taken(), [vec![WAIT.to_owned()], read].concat());
        assert!(wallet.transport.unanswered.borrow().is_none());
    }
    Ok(())
}

#[test]
fn test_receive_takes_a_refusal_for_an_answer() {
    run(Backend::Scripted, refusals_are_answers);
}

/// The user signs out, or the app closes the wallet, while a receive asks: it ends with the
/// wallet.
async fn closing_ends_the_question(world: &World, signs_out: bool) -> TestResult {
    let Open {
        wallet,
        way,
        root: _root,
        ..
    } = Box::pin(open(world, LIMIT)).await?;
    way.line.send_replace(Line::TimesOut);
    assert!(soon(wallet.receive()).await.is_err());
    way.line.send_replace(Line::Silent);
    way.taken();
    let reading = receive_beside(&wallet);
    way.asked_for(WAIT).await;
    if signs_out {
        soon(wallet.clone().leave_dispatch(1_000)).await?;
    } else {
        soon(wallet.shutdown()).await?;
    }
    assert!(matches!(soon(reading).await?, Err(WalletError::Closed)));
    Ok(())
}

#[test]
fn test_receive_ends_its_question_with_the_wallet() {
    for signs_out in [true, false] {
        run(Backend::Scripted, async move |world: &World| {
            closing_ends_the_question(world, signs_out).await
        });
    }
}

/// Another copy of the wallet took over: a receive says so as before, and asks nothing. What one
/// of them got no answer to is nothing to the other, though both use the same transport.
async fn paused_wallet_answers_as_before(world: &World) -> TestResult {
    let Open {
        wallet,
        way,
        app_id,
        root: _root,
        ..
    } = Box::pin(open(world, LIMIT)).await?;
    let (other, backup) = (tempfile::tempdir()?, wallet.backup().await?);
    let account = Arc::new(Account::open(other.path(), world.clock().clone()));
    let mut host = Arc::into_inner(configured_host(world, other.path(), account, None)).unwrap();
    host.transport = way.clone();
    let copy = host.restore(app_id, backup).await?;
    while soon(copy.receive()).await?.more {}
    assert!(soon(wallet.receive()).await?.stopped);
    assert!(wallet.paused().await?.is_some());
    let before = soon(wallet.receive()).await.map(|report| report.stopped);

    let unanswered = Some(TransportError::Timeout);
    wallet.transport.unanswered.send_replace(unanswered);
    assert!(copy.transport.unanswered.borrow().is_none());
    way.line.send_replace(Line::Silent);
    way.taken();
    let now = soon(wallet.receive()).await.map(|report| report.stopped);
    assert_eq!(format!("{now:?}"), format!("{before:?}"));
    assert_eq!(way.taken(), [""; 0]);
    copy.shutdown().await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_receive_in_a_paused_wallet_asks_nothing() {
    run(Backend::Scripted, paused_wallet_answers_as_before);
}

/// A failed read has the wallet load its state again, and without that there is no wait to make:
/// the receive asks nothing and loads the state as before.
async fn state_that_fails_to_load_asks_nothing(world: &World) -> TestResult {
    let Open {
        wallet,
        way,
        host,
        root: _root,
        ..
    } = Box::pin(open(world, LIMIT)).await?;
    let (wallet, store) = reopen_faulty(&host, wallet, Fault::None).await?;
    soon(wallet.receive()).await?;
    way.line.send_replace(Line::TimesOut);
    assert!(soon(wallet.receive()).await.is_err());
    way.line.send_replace(Line::Answers);
    way.taken();
    store.fail_scan(b"scope/", 0);
    soon(wallet.receive()).await?;
    assert_eq!(way.questions(), [0; 0]);
    // The wallet's shutdown waits for its store.
    drop(store);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_receive_asks_nothing_when_its_state_fails_to_load() {
    run(Backend::Scripted, state_that_fails_to_load_asks_nothing);
}

/// A restore whose first read got no answer asks too, and reads once the Dispatch answers.
async fn restore_reads_once_answered(world: &World) -> TestResult {
    let Open {
        wallet,
        way,
        app_id,
        root: _root,
        ..
    } = Box::pin(open(world, LIMIT)).await?;
    let (other, backup) = (tempfile::tempdir()?, wallet.backup().await?);
    wallet.shutdown().await?;
    let account = Arc::new(Account::open(other.path(), world.clock().clone()));
    let mut host = Arc::into_inner(configured_host(world, other.path(), account, None)).unwrap();
    host.transport = way.clone();
    let restored = host.restore(app_id, backup).await?;
    way.line.send_replace(Line::TimesOut);
    assert!(soon(restored.receive()).await.is_err());
    way.taken();
    assert!(soon(restored.receive()).await.is_err());
    assert_eq!(way.taken(), [WAIT]);
    way.line.send_replace(Line::Answers);
    while as_time_passes(world, restored.receive()).await?.more {}
    assert!(soon(restored.payee_activity()).await?.entries.is_empty());
    assert_eq!(restored.paused().await?, None);
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_receive_after_a_restore_reads_once_answered() {
    run(Backend::Scripted, restore_reads_once_answered);
}

/// The Homeserver shows the account at a later generation: what the Dispatch it left doesn't
/// answer keeps no read back, which then goes on at the Dispatch that document names.
async fn account_that_left_reads_on(world: &World) -> TestResult {
    let Open {
        wallet,
        way,
        root: _root,
        ..
    } = Box::pin(open(world, LIMIT)).await?;
    way.line.send_replace(Line::TimesOut);
    assert!(soon(wallet.receive()).await.is_err());

    let own = wallet
        .lend(async |app| app.app().own_identity().clone())
        .await?;
    let mut body = own.next_base()?;
    body.version += 1;
    body.generation += 1;
    let identity = world.identity("buyer")?;
    let later = IdentityDoc::sign(identity.key(), body)?;
    let file = serde_json::to_vec(later.signed())?;
    world.files().put(identity.public(), IDENTITY_PATH, file);
    way.taken();
    assert!(soon(wallet.receive()).await.is_err());
    assert_eq!(way.taken(), [WAIT, FEED, "GET directory"]);
    Ok(())
}

#[test]
fn test_receive_waits_for_no_dispatch_the_account_left() {
    run(Backend::Scripted, account_that_left_reads_on);
}
