//! Records of finished payments at the user's Homeserver, read by the host's calls (Paykit spec
//! 6.1).

use super::ended_payments::LocalRead;
use super::lookups::soon;
use super::method::Account;
use super::wallet::{configured_shop_seller, enrolled_payer, host_at, receive, run, Home};
use crate::runtime::HOST_CALL_LIMIT;
use crate::{
    HomeserverError, NativeWallet, PaymentDecision, PaymentOptions, PaymentResult, RefusalKind,
    RequestId, WalletError, WalletHomeserver,
};
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{Paykit, RequestDestination, RequestDraft};
use pubky_dispatch_client::app::{Collection as DispatchCollection, OpBatch, RecordTarget};
use pubky_dispatch_core::history::HistoryPointer;
use pubky_dispatch_harness::{Backend, World};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::{
    collections::BTreeMap,
    error::Error,
    sync::{Arc, Mutex},
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// A Homeserver that counts what it is asked of the history folders, and can take its time to
/// answer.
struct Watched {
    files: Home,
    asked: AtomicUsize,
    takes: Mutex<Duration>,
}

impl Watched {
    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    /// Each answer about the history folders, and about the session, takes `time` from now on, also
    /// one under way.
    fn takes(&self, time: Duration) {
        *self.takes.lock().unwrap() = time;
    }

    async fn passes(&self, path: &str) {
        if path.contains("/history/") {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.waits().await;
        }
    }

    async fn waits(&self) {
        let from = Instant::now();
        while from.elapsed() < *self.takes.lock().unwrap() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

#[async_trait::async_trait]
impl WalletHomeserver for Watched {
    async fn get(
        &self,
        id: Vec<u8>,
        path: String,
        limit_ms: u64,
    ) -> Result<Option<Vec<u8>>, HomeserverError> {
        self.passes(&path).await;
        self.files.get(id, path, limit_ms).await
    }
    async fn put(&self, id: Vec<u8>, path: String, bytes: Vec<u8>) -> Result<(), HomeserverError> {
        self.files.put(id, path, bytes).await
    }
    async fn delete(&self, id: Vec<u8>, path: String) -> Result<(), HomeserverError> {
        self.files.delete(id, path).await
    }
    async fn list(&self, id: Vec<u8>, folder: String) -> Result<Vec<String>, HomeserverError> {
        self.passes(&folder).await;
        self.files.list(id, folder).await
    }
    async fn session_is_current(&self, id: Vec<u8>) -> Result<bool, HomeserverError> {
        self.waits().await;
        self.files.session_is_current(id).await
    }
}

/// A wallet with a request more than 30 days old, on a Homeserver that is watched.
struct Old {
    home: Arc<Watched>,
    account: Arc<Account>,
    wallet: Arc<NativeWallet>,
    request: RequestId,
    _root: tempfile::TempDir,
}

async fn old_request(world: &World) -> TestResult<Old> {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let enrolled = Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let (_, first, app_id, _signer) = enrolled;
    first.shutdown().await?;
    let home = Arc::new(Watched {
        files: Home(world.files().clone()),
        asked: AtomicUsize::new(0),
        takes: Mutex::new(Duration::ZERO),
    });
    let host = host_at(world, root.path(), account.clone(), None, home.clone());
    let wallet = host.load(app_id).await?;
    let (_, mut seller) =
        Box::pin(configured_shop_seller(world, &host, Default::default())).await?;
    let invitation = wallet
        .lend(async |app| -> TestResult<_> {
            Box::pin(receive(app)).await?;
            let until = world.now_ms() + 3_600_000;
            Ok(app.app_mut().register_invite_code(until, 1).await?)
        })
        .await??;
    let buyer = world.identity("buyer")?.public();
    Box::pin(receive(&mut seller)).await?;
    seller.app_mut().allow_connect(&buyer).await?;
    let endpoint = PaymentEndpointIdentifier::new("btc-lightning-bolt11")?;
    let amount = PaymentAmount {
        asset: Asset::new("btc")?,
        value: Decimal::new("7")?,
    };
    let to = BTreeMap::from([(endpoint, PaymentEndpointPayload::new("lnbc1invoice")?)]);
    let draft = RequestDraft::new(
        amount,
        PaymentReference::new("order-1")?,
        RequestDestination::Endpoints(to),
    )
    .with_invite_code(invitation.code);
    let sent = Box::pin(seller.send_request(buyer, draft)).await?;
    let request = sent.request.ok_or("no request was sent")?;
    reads(&wallet).await?;
    world.advance_ms(MOVED_AFTER_MS + 1);
    reads(&wallet).await?;
    Ok(Old {
        home,
        account,
        wallet,
        request: request.into(),
        _root: root,
    })
}

/// `wallet` reads all that waits for it, from senders it doesn't know yet too.
async fn reads(wallet: &NativeWallet) -> TestResult {
    for _ in 0..8 {
        if !Box::pin(wallet.receive_and_look_up()).await?.more {
            return Ok(());
        }
    }
    Err("the wallet didn't read to the end".into())
}

/// Another own app moved records: the history record names an index that isn't at the Homeserver.
/// It also opened the record of `request` again when it couldn't tell (`manual_only`), so nobody
/// can tell whether that one was paid (Paykit spec 6.1, "Here counts").
async fn records_moved(wallet: &NativeWallet, request: &RequestId) -> TestResult {
    let payee: [u8; 32] = request.payee.clone().try_into().unwrap();
    let hash: [u8; 32] = request.request_hash.clone().try_into().unwrap();
    wallet
        .lend(async |app: &mut Paykit| -> TestResult {
            let activity = Collection::PayerActivity;
            let opened = RecordTarget::new(
                DispatchCollection::new(activity.name(), activity.policy(None)),
                &natural_key::request_record(&payee, &hash),
            );
            let key = app.app().record_key(&opened)?;
            let held = app.app().shared_record(&key).await?.ok_or("no record")?;
            let value = held.content.value().ok_or("the record isn't open")?;
            let mut value: serde_json::Value = serde_json::from_slice(value)?;
            value["manual_only"] = true.into();
            let value = serde_json::to_vec(&value)?;
            let marked = app.app_mut().record_op(&opened, Some(&value), Vec::new());
            let batch = OpBatch::new().entry(marked.await?);
            app.app_mut().submit_batch(batch).await?;

            let history = Collection::PayerHistory;
            let target = RecordTarget::new(
                DispatchCollection::new(history.name(), history.policy(None)),
                &natural_key::history(&app.identity()),
            );
            let value = HistoryPointer::new([7; 32]).to_json()?;
            let entry = app.app_mut().record_op(&target, Some(&value), Vec::new());
            let batch = OpBatch::new().entry(entry.await?);
            app.app_mut().submit_batch(batch).await?;
            Ok(())
        })
        .await??;
    reads(wallet).await
}

/// `payment` waits for its user, who hasn't seen yet that the request may already be paid.
fn may_be_paid(payment: PaymentResult) -> bool {
    let PaymentDecision::Error { error } = payment.decision else {
        return false;
    };
    let WalletError::NeedsUser { failure } = error else {
        return false;
    };
    let refusal = failure.refusal.as_ref().map(|refusal| refusal.kind());
    matches!(refusal, Some(RefusalKind::MayBePaid { .. }))
}

/// While no record was ever moved, the idle call and a payment by hand ask the Homeserver
/// nothing. Once one was, the idle call reads what there is to read, a part each time, until
/// nothing is left.
async fn asks_only_where_records_moved(world: &World) -> TestResult {
    let old = Box::pin(old_request(world)).await?;
    assert!(!old.wallet.update_history().await?);
    old.wallet
        .request_destination_preview(old.request.clone(), PaymentOptions::default())
        .await?;
    assert_eq!(old.home.asked(), 0);

    records_moved(&old.wallet, &old.request).await?;
    let mut calls = 0;
    while old.wallet.update_history().await? {
        calls += 1;
    }
    assert!(calls > 0 && old.home.asked() > 0);
    // The index is lost: the idle call doesn't ask for it again, the user's payment does once.
    let asked = old.home.asked();
    assert!(!old.wallet.update_history().await?);
    assert_eq!(old.home.asked(), asked);
    let paid = old
        .wallet
        .pay_request(old.request.clone(), PaymentOptions::default());
    assert!(may_be_paid(Box::pin(paid).await?));
    assert_eq!(old.home.asked(), asked + 1);
    assert_eq!(old.account.count(), 0);
    old.wallet.shutdown().await?;
    Ok(())
}

/// While the Homeserver doesn't answer, the wallet goes on with its other calls, and a cut off
/// idle call leaves its work to the next one.
async fn idle_call_is_cut_off(world: &World) -> TestResult {
    let old = Box::pin(old_request(world)).await?;
    records_moved(&old.wallet, &old.request).await?;
    old.home.takes(Duration::MAX);
    {
        let mut reading = Box::pin(old.wallet.update_history());
        while old.home.asked() == 0 {
            tokio::select! {
                _ = &mut reading => return Err("the idle call ended without an answer".into()),
                () = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
        tokio::select! {
            biased;
            _ = &mut reading => return Err("the idle call ended without an answer".into()),
            read = reads(&old.wallet) => read?,
        }
    }
    old.home.takes(Duration::ZERO);
    let asked = old.home.asked();
    assert!(old.wallet.update_history().await?);
    assert!(old.home.asked() > asked);
    old.wallet.shutdown().await?;
    Ok(())
}

/// Before the user's payment the wallet reads the index itself, without being held by it, and no
/// longer than the limit of one call into the host, however many calls it makes. Untold, the user
/// sees that the request may be paid.
async fn payment_by_hand_waits_no_longer(world: &World) -> TestResult {
    let old = Box::pin(old_request(world)).await?;
    records_moved(&old.wallet, &old.request).await?;
    // Two such answers are too many, a single one isn't.
    old.home.takes(HOST_CALL_LIMIT * 4 / 5);
    let pay = || {
        old.wallet
            .pay_request(old.request.clone(), PaymentOptions::default())
    };
    let from = Instant::now();
    let mut paying = Box::pin(pay());
    while old.home.asked() == 0 {
        tokio::select! {
            _ = &mut paying => return Err("the payment was judged without the index".into()),
            () = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
    }
    tokio::select! {
        biased;
        _ = &mut paying => return Err("the payment held the wallet".into()),
        read = reads(&old.wallet) => read?,
    }
    // The other calls went through before the Homeserver answered.
    assert!(
        from.elapsed() < HOST_CALL_LIMIT * 4 / 5,
        "the wallet was held"
    );
    assert!(may_be_paid(paying.await?));
    let took = from.elapsed();
    assert!(
        took >= HOST_CALL_LIMIT && took < HOST_CALL_LIMIT * 3 / 2,
        "{took:?}"
    );

    old.home.takes(Duration::ZERO);
    let asked = old.home.asked();
    assert!(may_be_paid(Box::pin(pay()).await?));
    assert!(old.home.asked() > asked);
    assert_eq!(old.account.count(), 0);
    old.wallet.shutdown().await?;
    Ok(())
}

/// The host ends a payment by hand also while the wallet reads the index for it: nothing is paid,
/// and the wallet doesn't go on to pay without what it would have read. With `held`, a call that
/// only reads what the wallet holds runs meanwhile.
async fn payment_ends_at_the_index(world: &World, held: bool) -> TestResult {
    let old = Box::pin(old_request(world)).await?;
    records_moved(&old.wallet, &old.request).await?;
    old.home.takes(Duration::MAX);
    let paying = tokio::spawn({
        let (wallet, request) = (old.wallet.clone(), old.request.clone());
        async move { wallet.pay_request(request, PaymentOptions::default()).await }
    });
    soon(async {
        while old.home.asked() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    let read = if held {
        Some(LocalRead::hold(&old.wallet).await)
    } else {
        None
    };
    old.wallet.stop_waiting_for_dispatch();
    let PaymentDecision::Error { error } = soon(paying).await??.decision else {
        return Err("the payment wasn't ended".into());
    };
    if let Some(read) = read {
        read.end().await?;
    }
    assert!(error.is_wait_ended());
    assert_eq!(old.account.count(), 0);
    old.home.takes(Duration::ZERO);
    let again = old
        .wallet
        .pay_request(old.request.clone(), PaymentOptions::default());
    assert!(may_be_paid(soon(again).await?));
    old.wallet.shutdown().await?;
    Ok(())
}

/// The host ends the payment once the Homeserver's answer is there, before the payment took it, and
/// while a call only reads what the wallet holds. The payment ends every time.
async fn payment_ends_as_the_index_comes(world: &World) -> TestResult {
    let old = Box::pin(old_request(world)).await?;
    records_moved(&old.wallet, &old.request).await?;
    for _ in 0..12 {
        old.home.takes(Duration::MAX);
        let asked = old.home.asked();
        let paying = tokio::spawn({
            let (wallet, request) = (old.wallet.clone(), old.request.clone());
            async move { wallet.pay_request(request, PaymentOptions::default()).await }
        });
        soon(async {
            while old.home.asked() == asked {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        let read = LocalRead::hold(&old.wallet).await;
        old.home.takes(Duration::ZERO);
        // The payment runs on this thread alone, so it takes nothing in before the stop.
        std::thread::sleep(Duration::from_millis(50));
        old.wallet.stop_waiting_for_dispatch();
        let PaymentDecision::Error { error } = soon(paying).await??.decision else {
            return Err("the payment wasn't ended".into());
        };
        assert!(error.is_wait_ended());
        read.end().await?;
    }
    assert_eq!(old.account.count(), 0);
    old.wallet.shutdown().await?;
    Ok(())
}

async fn payment_by_hand_ends_at_the_index(world: &World) -> TestResult {
    Box::pin(payment_ends_at_the_index(world, false)).await
}

async fn ends_at_the_index_beside_a_local_read(world: &World) -> TestResult {
    Box::pin(payment_ends_at_the_index(world, true)).await
}

#[test]
fn test_history_payment_by_hand_ends_while_the_index_is_read() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, payment_by_hand_ends_at_the_index);
        run(backend, ends_at_the_index_beside_a_local_read);
    }
}

#[test]
fn test_history_payment_by_hand_ends_as_the_index_comes() {
    run(Backend::Scripted, payment_ends_as_the_index_comes);
    run(Backend::Service, payment_ends_as_the_index_comes);
}

#[test]
fn test_history_asks_the_homeserver_only_where_records_moved_on_scripted() {
    run(Backend::Scripted, asks_only_where_records_moved);
}
#[test]
fn test_history_asks_the_homeserver_only_where_records_moved_on_postgresql() {
    run(Backend::Service, asks_only_where_records_moved);
}
#[test]
fn test_history_idle_call_cut_off_leaves_the_wallet_free_and_its_work_to_the_next() {
    run(Backend::Scripted, idle_call_is_cut_off);
}
#[test]
fn test_history_payment_by_hand_reads_the_index_within_one_limit() {
    run(Backend::Scripted, payment_by_hand_waits_no_longer);
}

/// Concurrent `update_history` calls serialize on the wallet's history slot rather than running
/// duplicate Homeserver work in parallel and clobbering progress.
async fn concurrent_update_history_serializes_work(world: &World) -> TestResult {
    let old = Box::pin(old_request(world)).await?;
    records_moved(&old.wallet, &old.request).await?;
    old.home.takes(Duration::MAX);
    let mut first = Box::pin(old.wallet.update_history());
    soon(async {
        while old.home.asked() == 0 {
            tokio::select! {
                _ = &mut first => return Err::<(), Box<dyn Error>>("first call ended early".into()),
                () = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
        Ok(())
    })
    .await?;
    assert_eq!(old.home.asked(), 1);
    let mut second = Box::pin(old.wallet.update_history());
    let mut second_done = false;
    // Give the second call multiple turns alongside an unrelated wallet read: it must stay
    // queued behind the first call instead of issuing a second concurrent Homeserver request.
    for _ in 0..3 {
        tokio::select! {
            biased;
            _ = &mut second => {
                second_done = true;
                break;
            }
            read = reads(&old.wallet) => read?,
        }
    }
    assert!(
        !second_done,
        "second update_history ran before first finished"
    );
    assert_eq!(old.home.asked(), 1);
    old.home.takes(Duration::ZERO);
    let first_more = soon(first).await?;
    let second_more = soon(second).await?;
    assert!(first_more);
    assert!(!second_more || old.home.asked() >= 2);
    old.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_history_concurrent_update_history_serializes_work() {
    run(Backend::Scripted, concurrent_update_history_serializes_work);
}

/// Reentering `update_history` from inside a synchronous host callback while another
/// `update_history` call already holds the history slot must fail immediately with
/// `WalletError::Reentrant` on its first poll rather than blocking on the mutex.
async fn reentrant_update_history_fails_immediately_while_slot_held(world: &World) -> TestResult {
    use std::future::Future;
    let old = Box::pin(old_request(world)).await?;
    records_moved(&old.wallet, &old.request).await?;
    old.home.takes(Duration::MAX);
    let mut first = Box::pin(old.wallet.update_history());
    soon(async {
        while old.home.asked() == 0 {
            tokio::select! {
                _ = &mut first => return Err::<(), Box<dyn Error>>("first call ended early".into()),
                () = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
        Ok(())
    })
    .await?;
    assert_eq!(old.home.asked(), 1);
    let polled = crate::runtime::in_callback(|| {
        let mut reentrant = Box::pin(old.wallet.update_history());
        let waker = std::task::Waker::noop();
        reentrant
            .as_mut()
            .poll(&mut std::task::Context::from_waker(waker))
    });
    assert!(
        matches!(polled, std::task::Poll::Ready(Err(WalletError::Reentrant))),
        "expected immediate WalletError::Reentrant on first poll inside callback, got {polled:?}"
    );
    old.home.takes(Duration::ZERO);
    assert!(soon(first).await?);
    old.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_history_update_history_refuses_reentry_while_slot_held() {
    run(
        Backend::Scripted,
        reentrant_update_history_fails_immediately_while_slot_held,
    );
}

/// When the production worker unwinds inside `serve`, `work()` must mark the wallet closed,
/// abort pending send waits, drain both the command queue and queued sender turns, close its
/// flight registration, and propagate the panic even while `NativeWallet` keeps its senders alive.
async fn worker_unwind_drains_queued_commands_and_turns(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_host, wallet, _app_id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account)).await?;
    let worker = wallet.take_worker().ok_or("missing worker join handle")?;

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let entered_in = entered.clone();
    let release_in = release.clone();
    let panicking = tokio::spawn({
        let wallet = wallet.clone();
        async move {
            wallet
                .tidy_wallet::<(), _>(move |_| {
                    Box::pin(async move {
                        entered_in.notify_one();
                        release_in.notified().await;
                        panic!("simulated worker panic");
                    })
                })
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified()).await?;
    assert!(wallet.is_flight_open());

    // Queue a pending command, a real queued sender turn, and an active send wait while the
    // worker is occupied and `wallet` keeps every sender alive.
    let pending_cmd = tokio::spawn({
        let wallet = wallet.clone();
        async move { wallet.tidy_wallet(|_| Box::pin(async { Ok(()) })).await }
    });
    soon(async {
        while !wallet.call_waits() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Ok::<(), Box<dyn Error>>(())
    })
    .await?;

    let turns_before = wallet.senders.turns_asked.load(Ordering::SeqCst);
    let pending_turn = tokio::spawn({
        let senders = wallet.senders.clone();
        async move { senders.turn(|_| Box::pin(async { Ok(()) })).await }
    });
    soon(async {
        while wallet.senders.turns_asked.load(Ordering::SeqCst) == turns_before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Ok::<(), Box<dyn Error>>(())
    })
    .await?;

    let tried = wallet.senders.tried(["msg-panic".to_owned()].into());
    let pending_wait = tokio::spawn({
        let senders = wallet.senders.clone();
        async move { senders.wait_for(tried).await }
    });

    release.notify_one();

    // Actual panic propagation from production `work()`.
    let join_err = tokio::time::timeout(Duration::from_secs(2), worker)
        .await?
        .expect_err("worker task must propagate the panic");
    assert!(join_err.is_panic(), "expected panic, got {join_err:?}");

    // Every queued waiter unblocks promptly with `Closed` even while `wallet` is still alive,
    // and `flights.close` ran before the panic resumed.
    let panicking_res = tokio::time::timeout(Duration::from_secs(2), panicking).await??;
    assert!(
        matches!(panicking_res, Err(WalletError::Closed)),
        "{panicking_res:?}"
    );
    let cmd_res = tokio::time::timeout(Duration::from_secs(2), pending_cmd).await??;
    assert!(matches!(cmd_res, Err(WalletError::Closed)), "{cmd_res:?}");
    let turn_res = tokio::time::timeout(Duration::from_secs(2), pending_turn).await??;
    assert!(matches!(turn_res, Err(WalletError::Closed)), "{turn_res:?}");
    let wait_res = tokio::time::timeout(Duration::from_secs(2), pending_wait).await??;
    assert!(matches!(wait_res, Err(WalletError::Closed)), "{wait_res:?}");
    assert!(*wallet.closing.borrow());
    assert!(
        !wallet.is_flight_open(),
        "work() must call flights.close before resuming unwind"
    );
    let later = wallet.tidy_wallet(|_| Box::pin(async { Ok(()) })).await;
    assert!(matches!(later, Err(WalletError::Closed)), "{later:?}");
    Ok(())
}

#[test]
fn test_worker_unwind_drains_queued_commands_and_turns() {
    run(
        Backend::Scripted,
        worker_unwind_drains_queued_commands_and_turns,
    );
}
