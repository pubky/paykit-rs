//! Requests made while the wallet's own Dispatch doesn't answer: each is saved at once, and all
//! go by themselves once it answers (Dispatch spec 8.2, 11).

use super::*;
use pubky_dispatch_client::transport::{FirstSend, Request, Response, Transport};

const REQUEST: &str = "paykit.payment_request";

/// Three requests in one stall, to different contacts of whom one is silent too. The first is
/// tried before it answers, the others only saved, though the wallet tries the saved ones
/// meanwhile. Once the Dispatch answers, the two who can be reached get theirs, once each, with
/// no call of the host, and the silent one is still asked.
async fn requests_in_a_stall_go_by_themselves(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, silent) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    let (other, mut other_payer) = Box::pin(contact_named(world, &host, &wallet, "other")).await?;
    let tries = tries_to_any(world, &[peer, other]);

    world.unreachable("POST", "/ops");
    let first = soon(ask(&wallet, peer, "first")).await??;
    world.hold_back("POST", "/ops");
    let second = soon(ask(&wallet, silent, "second")).await??;
    // The wallet tries the saved ones now, and gets no answer. A call doesn't wait for that.
    held_back(world).await;
    let third = soon(ask(&wallet, other, "third")).await??;
    for sent in [&first, &second, &third] {
        let delivery = &sent.delivery;
        assert!(
            matches!(delivery, MessageDelivery::Kept { .. }),
            "{delivery:?}"
        );
        let told = soon(wallet.message_delivery(sent.msg_id.clone())).await?;
        assert_eq!(told.as_ref(), Some(delivery));
    }
    homes.asked(0).await;

    world.let_go();
    received(&mut payer, REQUEST, 1).await?;
    received(&mut other_payer, REQUEST, 1).await?;
    homes.asked(1).await;
    for sent in [first, third] {
        let told = soon(wallet.message_delivery_after_try(sent.msg_id)).await?;
        assert!(
            matches!(told, Some(MessageDelivery::Accepted { .. })),
            "{told:?}"
        );
    }
    homes.gate.close();
    soon(wallet.flush()).await?;
    assert_eq!(tries.load(Ordering::SeqCst), 2, "one try for each");
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_requests_in_a_stall_go_by_themselves() {
    run(Backend::Scripted, requests_in_a_stall_go_by_themselves);
    run(Backend::Service, requests_in_a_stall_go_by_themselves);
}

/// Saved requests whose resend fails are left to the next receive: the wallet doesn't try them
/// over and over by itself.
async fn failed_resend_waits_for_a_receive(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, _, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    for _ in 0..2 {
        world.unreachable("POST", "/ops");
    }
    let mut sent = Vec::new();
    for reference in ["first", "second"] {
        sent.push(soon(ask(&wallet, peer, reference)).await??.msg_id);
    }
    // The wallet has nothing left to do once it has stood still for a while: had it tried
    // again, that one would have been answered.
    let quiet = async {
        let mut before = world.requests_sent();
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let now = world.requests_sent();
            if now == before {
                return;
            }
            before = now;
        }
    };
    soon(quiet).await;
    for msg_id in &sent {
        let told = soon(wallet.message_delivery(msg_id.clone())).await?;
        assert!(
            matches!(told, Some(MessageDelivery::Kept { .. })),
            "{told:?}"
        );
    }
    // It first asks whether the Dispatch answers again, with a wait for the feed.
    as_time_passes(world, wallet.receive()).await?;
    soon(wallet.flush()).await?;
    received(&mut payer, REQUEST, 2).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_failed_resend_of_saved_requests_waits_for_a_receive() {
    run(Backend::Scripted, failed_resend_waits_for_a_receive);
}

/// Ends once the wallet waits for a held answer.
async fn held_back(world: &World) {
    soon(async {
        while world.held_back_now() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

/// The record of the one request the wallet made.
async fn only_record(wallet: &NativeWallet) -> TestResult<Vec<u8>> {
    let sent = soon(wallet.payee_activity()).await?.entries;
    Ok(sent.first().ok_or("no request")?.record.clone())
}

/// A request whose first try gave way to a call that then writes nothing goes by itself, with
/// no further call of the host.
async fn goes_after_a_refused_call(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, _, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    soon(ask(&wallet, peer, "cancelled")).await??;
    received(&mut payer, REQUEST, 1).await?;
    let record = only_record(&wallet).await?;
    soon(wallet.cancel_sent_request(record.clone(), None)).await?;

    world.hold_back("POST", "/ops");
    let sent = ask(&wallet, peer, "in the stall");
    held_back(world).await;
    let refused = soon(wallet.cancel_sent_request(record, None)).await;
    assert!(refused.is_err(), "{refused:?}");
    let sent = soon(sent).await??;
    let delivery = &sent.delivery;
    assert!(
        matches!(delivery, MessageDelivery::Kept { .. }),
        "{delivery:?}"
    );
    world.let_go();
    received(&mut payer, REQUEST, 1).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_request_that_gave_way_to_a_refused_call_goes_by_itself() {
    run(Backend::Scripted, goes_after_a_refused_call);
    run(Backend::Service, goes_after_a_refused_call);
}

/// The way to the Dispatch. While `held`, the answers to the wallet's batches don't come back,
/// though the Dispatch applied them.
struct LateAnswers {
    inner: Arc<dyn Transport>,
    held: watch::Sender<bool>,
    applied: AtomicUsize,
}

impl LateAnswers {
    /// Whether the answer to `request` is one of a batch.
    fn of_batch(request: &Request) -> bool {
        request.method == "POST" && request.path_and_query.ends_with("/ops")
    }

    async fn come(&self) {
        if *self.held.borrow() {
            self.applied.fetch_add(1, Ordering::SeqCst);
            let _ = self.held.subscribe().wait_for(|held| !held).await;
        }
    }

    /// Ends once an answer is held.
    async fn held_back(&self) {
        soon(async {
            while self.applied.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
    }
}

impl Transport for LateAnswers {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let batch = Self::of_batch(&request);
            let answer = self.inner.send(request).await;
            if batch {
                self.come().await;
            }
            answer
        })
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(async move {
            let batch = Self::of_batch(&request);
            let answer = self.inner.send_before(request, first).await;
            if batch {
                self.come().await;
            }
            answer
        })
    }
}

/// A host that no longer waits for the first try of a request gets its answer, saved, and the
/// payer gets the request once, though the Dispatch had applied it already. That is for this
/// request alone, also when the host asks twice, or while no request is under way: one before
/// and one after it have the answer to their own try.
async fn host_stops_waiting(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, _, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    let app_id = wallet.app_id().await?;
    wallet.shutdown().await?;
    let mut host = crate::WalletHost::clone(&host);
    let answers = Arc::new(LateAnswers {
        inner: host.transport,
        held: watch::Sender::new(false),
        applied: AtomicUsize::new(0),
    });
    host.transport = answers.clone();
    let wallet = host.load(app_id).await?;
    let kept = |sent: &SentRequest| matches!(sent.delivery, MessageDelivery::Kept { .. });
    wallet.stop_waiting_for_first_try();
    let before = soon(ask(&wallet, peer, "before")).await??;
    assert!(!kept(&before), "{:?}", before.delivery);
    received(&mut payer, REQUEST, 1).await?;
    // Its delivery has ended too, so the next answer held back is that of the next request.
    soon(wallet.flush()).await?;

    answers.held.send_replace(true);
    let sent = ask(&wallet, peer, "in the stall");
    answers.held_back().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!sent.is_finished());
    wallet.stop_waiting_for_first_try();
    wallet.stop_waiting_for_first_try();
    let sent = soon(sent).await??;
    assert!(kept(&sent), "{:?}", sent.delivery);
    answers.held.send_replace(false);
    received(&mut payer, REQUEST, 1).await?;

    // Asked again once the call has answered.
    wallet.stop_waiting_for_first_try();
    let after = soon(ask(&wallet, peer, "after")).await??;
    assert!(!kept(&after), "{:?}", after.delivery);
    received(&mut payer, REQUEST, 1).await?;
    soon(wallet.flush()).await?;
    assert_eq!(soon(wallet.payee_activity()).await?.entries.len(), 3);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_host_stops_waiting_for_the_first_try_of_one_request() {
    run(Backend::Scripted, host_stops_waiting);
    run(Backend::Service, host_stops_waiting);
}

/// A cancellation and a payment under way keep their answer: a request made behind them waits
/// for it, also when the host no longer waits for a request.
async fn others_keep_their_answer(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, _, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let to_pay = Box::pin(requested(&mut seller, &wallet, "to pay")).await?;
    soon(ask(&wallet, peer, "cancelled")).await??;
    received(&mut payer, REQUEST, 1).await?;
    let record = only_record(&wallet).await?;

    world.hold_back("POST", "/ops");
    let cancels = wallet.clone();
    let cancelling = tokio::spawn(async move { cancels.cancel_sent_request(record, None).await });
    held_back(world).await;
    let behind = ask(&wallet, peer, "behind a cancellation");
    wallet.stop_waiting_for_first_try();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!cancelling.is_finished() && !behind.is_finished());
    world.let_go();
    soon(cancelling).await??;
    soon(behind).await??;

    world.hold_back("POST", "/ops");
    let paying = tokio::spawn(pay(wallet.clone(), to_pay));
    held_back(world).await;
    let behind = ask(&wallet, peer, "behind a payment");
    wallet.stop_waiting_for_first_try();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!paying.is_finished() && !behind.is_finished());
    world.let_go();
    soon(paying).await?;
    soon(behind).await??;
    received(&mut payer, REQUEST, 2).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_only_a_new_request_gives_way_to_another() {
    run(Backend::Scripted, others_keep_their_answer);
    run(Backend::Service, others_keep_their_answer);
}
