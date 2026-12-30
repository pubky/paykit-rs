//! A call that waits while the wallet reads what came while it was away goes before the next
//! message, and the read goes on afterwards (Dispatch spec 8.2).

use super::*;

/// A wallet that was away while a shop asked it for payments.
struct Behind {
    wallet: Arc<NativeWallet>,
    homes: Arc<Homes>,
    host: Arc<crate::WalletHost>,
    silent: [u8; 32],
    /// The shop's messages the wallet hasn't read, in order.
    sent: Vec<String>,
    _root: tempfile::TempDir,
}

type Read = JoinHandle<Result<crate::WalletReceiveReport, WalletError>>;

impl Behind {
    async fn new(world: &World, count: usize) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let account = Arc::new(Account::open(root.path(), world.clock().clone()));
        let (wallet, homes, host, silent) = Box::pin(opened(world, root.path(), account)).await?;
        let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
        Box::pin(requested(&mut seller, &wallet, "before")).await?;
        while soon(wallet.receive()).await?.more {}
        let buyer = crate::fixed(wallet.identity().await?, "identity")?;
        let mut sent = Vec::new();
        for n in 0..count {
            let draft = draft(&format!("away {n}")).try_into()?;
            sent.push(Box::pin(seller.send_request(buyer, draft)).await?.msg_id);
        }
        Ok(Self {
            wallet,
            homes,
            host,
            silent,
            sent,
            _root: root,
        })
    }

    /// Start a read, and return once it handles its first message, held until
    /// [`World::let_go`].
    async fn reading(&self, world: &World) -> Read {
        world.hold_back_after(("GET", "/feed"), "POST", "/ops");
        self.held(world).await
    }

    /// As [`Behind::reading`], for a read that goes on with the page the one before it stopped
    /// inside: it handles a message before it asks for the feed.
    async fn reading_on(&self, world: &World) -> Read {
        world.hold_back("POST", "/ops");
        self.held(world).await
    }

    async fn held(&self, world: &World) -> Read {
        let wallet = self.wallet.clone();
        let read = tokio::spawn(async move { wallet.receive().await });
        soon(async {
            while world.held_back_now() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        read
    }

    /// Read on until nothing is left, a call behind each read when `calls`. Returns the
    /// messages in the order they came.
    async fn read_on(&self, calls: bool) -> TestResult<Vec<String>> {
        let mut applied = Vec::new();
        // Each read goes on by one item at least, also one that shows the wallet's own record.
        for _ in 0..8 * self.sent.len() {
            let mut read = Box::pin(self.wallet.receive());
            assert!(!ended(&mut read).await);
            if calls {
                soon(self.wallet.payments()).await?;
            }
            let report = soon(read).await?;
            applied.extend(report.applied);
            if !report.more {
                return Ok(applied);
            }
        }
        panic!("the reads don't come to the end: {applied:?}");
    }
}

/// A call that adds `name` to `ran` when it has the wallet.
fn call<'a>(
    wallet: &'a NativeWallet,
    ran: &Arc<Mutex<Vec<&'static str>>>,
    name: &'static str,
) -> Pin<Box<dyn Future<Output = Result<(), WalletError>> + 'a>> {
    let ran = ran.clone();
    Box::pin(wallet.with_wallet(move |_| {
        Box::pin(async move {
            ran.lock().unwrap().push(name);
            Ok(())
        })
    }))
}

/// Two calls come while the first of five messages is handled: they run in their order before
/// the second one. The wait for the feed ends at once, and the reads bring the rest, also with
/// a call behind each.
async fn calls_go_between_two_messages(world: &World) -> TestResult {
    let b = Box::pin(Behind::new(world, 5)).await?;
    let ran = Arc::default();
    let read = b.reading(world).await;
    let mut first = call(&b.wallet, &ran, "first");
    let mut second = call(&b.wallet, &ran, "second");
    assert!(!ended(&mut first).await && !ended(&mut second).await);
    world.let_go();
    let report = soon(read).await??;
    assert!(report.more && !report.stopped);
    assert_eq!(report.applied, b.sent[..1]);
    soon(first).await?;
    soon(second).await?;
    assert_eq!(*ran.lock().unwrap(), ["first", "second"]);

    assert!(matches!(
        soon(b.wallet.feed_wait(25)).await?,
        FeedWake::Ready
    ));
    assert_eq!(Box::pin(b.read_on(true)).await?, b.sent[1..]);
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_waiting_calls_go_between_two_messages_in_their_order() {
    run(Backend::Scripted, calls_go_between_two_messages);
    run(Backend::Service, calls_go_between_two_messages);
}

/// A caller that no longer waits leaves its call in the queue: it counts until it has run, and
/// not after that.
async fn dropped_call_counts_until_it_ran(world: &World) -> TestResult {
    let b = Box::pin(Behind::new(world, 4)).await?;
    let ran = Arc::default();
    let read = b.reading(world).await;
    let mut dropped = call(&b.wallet, &ran, "dropped");
    assert!(!ended(&mut dropped).await);
    drop(dropped);
    world.let_go();
    let report = soon(read).await??;
    assert!(report.more);
    assert_eq!(report.applied, b.sent[..1]);
    let report = soon(b.wallet.receive()).await?;
    assert_eq!(*ran.lock().unwrap(), ["dropped"]);
    assert!(!report.more);
    assert_eq!(report.applied, b.sent[1..]);
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_waiting_calls_count_a_dropped_one_until_it_ran() {
    run(Backend::Scripted, dropped_call_counts_until_it_ran);
}

/// A shutdown waits for the message in hand alone. The call behind it finds the wallet closed,
/// and the wallet opened again reads the rest.
async fn shutdown_waits_for_one_message(world: &World) -> TestResult {
    let b = Box::pin(Behind::new(world, 4)).await?;
    let app_id = b.wallet.app_id().await?;
    let ran = Arc::default();
    let read = b.reading(world).await;
    let mut closing = Box::pin(b.wallet.shutdown());
    assert!(!ended(&mut closing).await);
    let mut late = call(&b.wallet, &ran, "late");
    assert!(!ended(&mut late).await);
    world.let_go();
    let report = soon(read).await??;
    assert!(report.more);
    assert_eq!(report.applied, b.sent[..1]);
    soon(closing).await?;
    assert!(matches!(soon(late).await, Err(WalletError::Closed)));
    assert!(ran.lock().unwrap().is_empty());

    let wallet = b.host.load(app_id).await?;
    let b = Behind { wallet, ..b };
    assert_eq!(Box::pin(b.read_on(false)).await?, b.sent[1..]);
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_waiting_calls_shutdown_waits_for_one_message() {
    run(Backend::Scripted, shutdown_waits_for_one_message);
}

/// Two reads asked for at once bring each message once, and a call behind both waits for one
/// message of each.
async fn two_reads_at_once(world: &World) -> TestResult {
    let b = Box::pin(Behind::new(world, 5)).await?;
    let read = b.reading(world).await;
    let mut second = Box::pin(b.wallet.receive());
    assert!(!ended(&mut second).await);
    let mut tap = Box::pin(b.wallet.payments());
    assert!(!ended(&mut tap).await);
    world.let_go();
    let (read, second) = (soon(read).await??, soon(second).await?);
    assert!(read.more && second.more);
    assert_eq!(read.applied, b.sent[..1]);
    assert_eq!(second.applied, b.sent[1..2]);
    soon(tap).await?;

    // Neither ends the other when no call waits.
    let read = b.reading_on(world).await;
    let mut second = Box::pin(b.wallet.receive());
    assert!(!ended(&mut second).await);
    world.let_go();
    let (read, second) = (soon(read).await??, soon(second).await?);
    assert!(!read.more && !second.more);
    assert_eq!(read.applied, b.sent[2..]);
    assert!(second.applied.is_empty());
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_waiting_calls_do_not_count_a_second_read() {
    run(Backend::Scripted, two_reads_at_once);
}

/// The turn of a contact's send that waits goes before the next read, also when that read is
/// asked for already: otherwise each read would end for it after one message.
async fn sends_go_before_the_next_read(world: &World) -> TestResult {
    let b = Box::pin(Behind::new(world, 5)).await?;
    soon(b.wallet.publish_list_to(b.silent.into(), list("lno1first"))).await?;
    let flushing = flush(&b.wallet);
    b.homes.asked(1).await;
    let read = b.reading(world).await;
    b.homes.gate.close();
    soon(async {
        while !b.wallet.call_waits() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    let mut next = Box::pin(b.wallet.receive());
    assert!(!ended(&mut next).await);
    world.let_go();
    let (read, next) = (soon(read).await??, soon(next).await?);
    assert!(read.more);
    assert_eq!(read.applied, b.sent[..1]);
    assert!(!next.more);
    assert_eq!(next.applied, b.sent[1..]);
    soon(flushing).await??;
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_waiting_calls_sends_go_before_the_next_read() {
    run(Backend::Scripted, sends_go_before_the_next_read);
}

/// After a read that ended for a call, the wait for the feed ends at once without asking the
/// feed, which may show nothing where the read left other work.
async fn feed_wait_ends_after_a_read_that_says_more(world: &World) -> TestResult {
    let b = Box::pin(Behind::new(world, 3)).await?;
    let read = b.reading(world).await;
    let mut tap = Box::pin(b.wallet.payments());
    assert!(!ended(&mut tap).await);
    world.let_go();
    assert!(soon(read).await??.more);
    soon(tap).await?;
    world.hold_back("GET", "/feed");
    let waited = tokio::time::timeout(Duration::from_secs(10), b.wallet.feed_wait(25));
    assert!(matches!(waited.await??, FeedWake::Ready));
    assert_eq!(world.held_back_now(), 0);
    world.let_go();
    assert_eq!(Box::pin(b.read_on(false)).await?, b.sent[1..]);
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_waiting_calls_feed_wait_ends_after_a_read_that_says_more() {
    run(
        Backend::Scripted,
        feed_wait_ends_after_a_read_that_says_more,
    );
}

/// A call after a read that says `more` finds that the wallet runs on another device now, and
/// pauses it: the wait for the feed says so after a pause, and never that there is more to read.
async fn feed_wait_of_a_wallet_paused_after_a_read_that_says_more(world: &World) -> TestResult {
    let b = Box::pin(Behind::new(world, 3)).await?;
    let read = b.reading(world).await;
    let mut tap = Box::pin(b.wallet.payments());
    assert!(!ended(&mut tap).await);
    world.let_go();
    assert!(soon(read).await??.more);
    soon(tap).await?;

    let other = tempfile::tempdir()?;
    let account = Arc::new(Account::open(other.path(), world.clock().clone()));
    let backup = b.wallet.backup().await?;
    let copy = configured_host(world, other.path(), account, None)
        .restore(b.wallet.app_id().await?, backup)
        .await?;
    Box::pin(copy.receive()).await?;
    let paused = b.wallet.with_wallet(|app| {
        Box::pin(async move {
            for _ in 0..8 {
                if app.app().pause().is_none() {
                    app.app_mut().receive(None).await?;
                }
            }
            assert!(app.reads_on());
            Ok(app.app().pause().is_some())
        })
    });
    assert!(paused.await?);
    assert!(matches!(
        soon(b.wallet.feed_wait(25)).await?,
        FeedWake::ReadLater
    ));
    copy.shutdown().await?;
    b.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_waiting_calls_feed_wait_of_a_wallet_paused_after_a_read_that_says_more() {
    run(
        Backend::Scripted,
        feed_wait_of_a_wallet_paused_after_a_read_that_says_more,
    );
}
