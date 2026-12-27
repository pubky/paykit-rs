//! The stack a foreign caller lends the exports. A Swift caller polls an export's future on a
//! concurrency worker thread with a 512 KiB stack, and every frame between the export and
//! the bindings' runtime runs there, the runtime's first build included. These tests call
//! the exports the same way, each on a thread of a chosen size with an executor of their own,
//! in a child process, so that a stack overflow fails the test that names the export rather
//! than the whole run.
//!
//! The sizes are of the default debug profile, where frames are largest. A release build
//! needs far less, and passes them with room to spare.

use super::{
    allowances::terms, app_approval::by_link::Grants, method::Account, periods::Wallets, signer,
    storage::DeviceStore, wallet::host, TestResult,
};
use crate::{
    fixture_relay::Relay, AllowanceRole, BillingPeriod, PaymentDecision, PaymentOptions,
    PaymentResult, RecurringRequestStatus, StoppedBy, WalletEnrollment, WalletError,
};
use pubky_dispatch_core::records::AuthRequest;
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use std::future::Future;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

/// The stack of a Swift concurrency worker thread.
const SWIFT_WORKER_STACK: usize = 512 * 1024;

/// The stack every export keeps within, about five times what the deepest of them needs in a
/// debug build, so that growth shows long before a host's thread overflows.
const GUARDED_STACK: usize = 160 * 1024;

/// The stack of the steps a probe doesn't measure.
const UNMEASURED_STACK: usize = 8 * 1024 * 1024;

/// Names what a child process measures, as `name=bytes`: one call, one journey's calls, or
/// `lifecycle` for the calls of both journeys.
const PROBE: &str = "PAYKIT_FFI_CALLER_STACK_PROBE";

/// The probe of every export in [`EXPORTS`].
const WALLET_JOURNEY: &str = "wallet_journey";

/// The probe of every export in [`CANCELLATION`].
const CANCELLATION_JOURNEY: &str = "cancellation_journey";

/// The exports this process has called to their end on a measured stack, in order.
static MEASURED: Mutex<Vec<&str>> = Mutex::new(Vec::new());

/// Every export the lifecycle calls, in its order.
const EXPORTS: &[&str; 29] = &[
    "begin_enrollment",
    "prepare_enrollment",
    "accept_approval",
    "complete_enrollment",
    "app_id",
    "backup",
    "receive",
    "feed_wait",
    "allowances",
    "pay_without_request",
    "pay_request",
    "pay_period",
    "propose_allowance",
    "resume_payments",
    "reconcile",
    "shutdown",
    "load",
    "drop_wallet",
    "restore",
    "leave_dispatch",
    "approve_own_enrollment",
    "review_app",
    "approve_app",
    "resume_app_approvals",
    "apps",
    "revoke_app",
    "restore_own_signer",
    "take_over_signing",
    "start_account_again",
];

/// The calls that end a subscription, in their order: its cancellation, and the resume that
/// finishes it.
const CANCELLATION: &[&str; 2] = &["cancel_request", "resume_cancelled"];

/// Drive `future` to its end on this thread, as a foreign caller does: it is moved to the
/// heap, polled here, and this thread sleeps between its wakes. No runtime of its own.
fn block_on<F: Future>(future: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    loop {
        if let Poll::Ready(answer) = future.as_mut().poll(&mut cx) {
            return answer;
        }
        std::thread::park();
    }
}

/// Poll `future` on this thread, as [`block_on`] does, until it ends or `stop` is set; then
/// drop it, as a host that stops waiting does.
fn poll_until<F: Future>(future: F, stop: &AtomicBool) {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut future = Box::pin(future);
    while !stop.load(Ordering::SeqCst) {
        if future.as_mut().poll(&mut cx).is_ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The stack the probe this process runs gives the export `name`.
fn stack_of(name: &str) -> usize {
    let asked = std::env::var(PROBE).unwrap_or_default();
    match asked.split_once('=') {
        // A journey's process calls only that journey's exports.
        Some((probe, bytes))
            if probe == name
                || ["lifecycle", WALLET_JOURNEY, CANCELLATION_JOURNEY].contains(&probe) =>
        {
            bytes.parse().unwrap()
        }
        _ => UNMEASURED_STACK,
    }
}

/// Call `call` on a thread of its own named after the export `name`, of the stack the probe
/// gives it: an overflow there names the export. The world's own tasks go on meanwhile.
async fn call<T: Send + 'static>(
    name: &'static str,
    call: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (answer, answered) = tokio::sync::oneshot::channel();
    let stack = stack_of(name);
    std::thread::Builder::new()
        .name(format!("caller {name}"))
        .stack_size(stack)
        .spawn(move || {
            let _ = answer.send(call());
        })
        .unwrap();
    let answer = answered.await.unwrap();
    if stack != UNMEASURED_STACK {
        MEASURED.lock().unwrap().push(name);
    }
    answer
}

/// A wallet's life through the exports, from a process whose runtime isn't built yet:
/// enrolled, used, shut down, loaded, let go and restored on a new device; then another
/// identity enrolls its own wallet with its key, reviews, approves, lists and revokes another app, and
/// restores its signer on a third device.
/// Each call ends as the test expects it to.
async fn lifecycle(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet_host = host(world, root.path(), account);
    let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let mut buyer = Box::pin(signer::serving(world, "buyer")).await?;
    let identity = world.identity("buyer")?;
    let reference = vec![11; 16];

    let (owner, at) = (enrollment.clone(), reference.clone());
    let info = call("begin_enrollment", move || {
        block_on(owner.begin_enrollment(at, super::paying()))
    })
    .await?;
    let auth = AuthRequest {
        client_id: "wallet.example".into(),
        client_key: [8; 32],
        caps: info.capabilities,
        secret: [9; 32],
    };
    let (owner, at, asked) = (enrollment.clone(), reference.clone(), auth.clone());
    let request = call("prepare_enrollment", move || {
        block_on(owner.prepare_enrollment(
            at,
            asked.client_id.clone(),
            asked.client_key.into(),
            asked.caps.clone(),
            asked.secret.into(),
            super::paying(),
        ))
    })
    .await?;
    let signed = serde_json::from_slice(&request.signed_request)?;
    let review = buyer.review(&signed, &auth)?;
    let approved = Box::pin(buyer.approve(review)).await?;
    let (owner, at, claim) = (
        enrollment.clone(),
        reference.clone(),
        approved.claim.clone(),
    );
    let public = identity.public();
    call("accept_approval", move || {
        block_on(owner.accept_approval(at, public.into(), claim))
    })
    .await?;
    let (installing, at) = (wallet_host.clone(), reference.clone());
    let wallet = call("complete_enrollment", move || {
        block_on(installing.complete_enrollment(at))
    })
    .await?;
    buyer.claim_delivered(&approved.request).await?;

    let using = wallet.clone();
    let app_id = call("app_id", move || block_on(using.app_id())).await?;
    let using = wallet.clone();
    let backup = call("backup", move || block_on(using.backup())).await?;
    let using = wallet.clone();
    call("receive", move || block_on(using.receive())).await?;
    // A long poll held at the service, which the host then stops waiting for.
    let (using, stop) = (wallet.clone(), Arc::new(AtomicBool::new(false)));
    let stopping = stop.clone();
    let waiting = call("feed_wait", move || {
        poll_until(using.feed_wait(25), &stopping);
    });
    let mut waiting = Box::pin(waiting);
    for _ in 0..3000 {
        if world.held_reads() > 0 {
            break;
        }
        tokio::select! {
            () = &mut waiting => return Err("the feed wait returned before holding".into()),
            () = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
    assert!(world.held_reads() > 0);
    stop.store(true, Ordering::SeqCst);
    waiting.await;
    let using = wallet.clone();
    call("allowances", move || block_on(using.allowances())).await?;
    // A payee that has sent this payer no Private Payment List: after the wallet's work, the
    // payment waits for one.
    let (using, payee) = (wallet.clone(), world.identity("shop")?.public());
    call("pay_without_request", move || {
        let amount = crate::Amount {
            asset: "btc".into(),
            value: "0.001".into(),
        };
        let paid =
            block_on(using.pay_without_request(payee.into(), amount, PaymentOptions::default()));
        match paid.map(|result| result.decision) {
            Ok(crate::PaymentDecision::Error {
                error: WalletError::RetryLater { failure },
            }) if failure.code == "waiting_for_list" => {}
            Ok(crate::PaymentDecision::Error { error }) => panic!("payment error: {error:?}"),
            Ok(crate::PaymentDecision::Outcome { .. }) => panic!("a payment outcome"),
            Err(other) => panic!("call error: {other:?}"),
        }
    })
    .await;
    // Refused in the wallet, once the call has gone all its way there.
    let unknown = crate::RequestId {
        payee: world.identity("shop")?.public().into(),
        request_hash: vec![7; 32],
    };
    let code = |error: Option<WalletError>| {
        let failure = error.as_ref().and_then(WalletError::failure);
        failure.map(|failure| failure.code.clone())
    };
    let refused = move |paid: Result<PaymentResult, WalletError>| match paid.unwrap().decision {
        PaymentDecision::Error { error } => code(Some(error)),
        PaymentDecision::Outcome { .. } => None,
    };
    let (using, request) = (wallet.clone(), unknown.clone());
    let paid = call("pay_request", move || {
        block_on(using.pay_request(request, PaymentOptions::default()))
    })
    .await;
    assert_eq!(refused(paid).as_deref(), Some("not_found"));
    let using = wallet.clone();
    let paid = call("pay_period", move || {
        let period = BillingPeriod {
            starts_at: 0,
            ends_at: 1,
        };
        block_on(using.pay_period(unknown, period, PaymentOptions::default()))
    })
    .await;
    assert_eq!(refused(paid).as_deref(), Some("not_found"));
    let (using, to) = (wallet.clone(), world.identity("shop")?.public());
    let proposed = call("propose_allowance", move || {
        block_on(using.propose_allowance(to.into(), AllowanceRole::Allower, terms()))
    })
    .await;
    assert_eq!(code(proposed.err()).as_deref(), Some("scope_missing"));
    let using = wallet.clone();
    call("resume_payments", move || block_on(using.resume_payments())).await?;
    let using = wallet.clone();
    call("reconcile", move || block_on(using.reconcile())).await?;
    call("shutdown", move || block_on(wallet.shutdown())).await?;

    let (loading, id) = (wallet_host.clone(), app_id.clone());
    let loaded = call("load", move || block_on(loading.load(id))).await?;
    // The last handle goes on the host's thread.
    call("drop_wallet", move || drop(loaded)).await;
    // The backup restores on a new device.
    let device = tempfile::tempdir()?;
    let moved = Arc::new(Account::open(device.path(), world.clock().clone()));
    let restoring = host(world, device.path(), moved);
    let restored = call("restore", move || {
        block_on(restoring.restore(app_id, backup))
    })
    .await?;
    let leaving = restored.clone();
    call("leave_dispatch", move || {
        block_on(leaving.leave_dispatch(5_000))
    })
    .await?;
    restored.shutdown().await?;
    own_key(world).await
}

/// An identity's own wallet approved with its key on a device, and its signer restored on
/// another: the exports that take the identity key.
async fn own_key(world: &World) -> TestResult {
    let id = world.identity("self-enrolled")?;
    let origin = "https://self-enrolled.payments.test";
    world.add_dispatch(origin, &[&id]).await?;
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet_host = host(world, root.path(), account);
    let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let reference = vec![12; 16];
    let info = enrollment
        .begin_enrollment(reference.clone(), super::paying())
        .await?;
    let auth = AuthRequest {
        client_id: "self.example".into(),
        client_key: [7; 32],
        caps: info.capabilities,
        secret: [13; 32],
    };
    let request = enrollment
        .prepare_enrollment(
            reference,
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
            super::paying(),
        )
        .await?;
    let secret = id.key().secret_bytes().to_vec();
    let (signing, approving, key) = (wallet_host.clone(), wallet_host, secret.clone());
    let approved = call("approve_own_enrollment", move || {
        block_on(approving.approve_own_enrollment(
            key,
            origin.into(),
            request.signed_request,
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
        ))
    })
    .await?;
    assert_eq!(approved.identity, id.public().to_vec());
    // Another app joins the identity, then is revoked.
    let books = Asking::for_scopes(world.app_keys(&id, "books")?, &["paykit_contacts"])?;
    let link = Relay::start()?.link(&books)?;
    let (reviewing, key, grants) = (signing.clone(), secret.clone(), Grants::new());
    let app = call("review_app", move || {
        block_on(reviewing.review_app(key, link))
    })
    .await?;
    let (key, granting) = (secret.clone(), grants.clone());
    let outcome = call("approve_app", move || block_on(app.approve(key, granting))).await?;
    assert_eq!(outcome, crate::AppApprovalOutcome::Completed);
    let (resuming, key) = (signing.clone(), secret.clone());
    let resumed = call("resume_app_approvals", move || {
        block_on(resuming.resume_app_approvals(key, grants))
    })
    .await?;
    assert!(resumed.approvals.is_empty() && resumed.periodic_work_error.is_none());
    assert_eq!(resumed.signer_id, approved.signer_id);
    let (listing, key) = (signing.clone(), secret.clone());
    let apps = call("apps", move || block_on(listing.apps(key))).await?;
    assert_eq!(apps.len(), 2);
    let (key, app_id) = (secret.clone(), books.keys.app_id_bytes().into());
    call("revoke_app", move || {
        block_on(signing.revoke_app(key, app_id))
    })
    .await?;
    let other = tempfile::tempdir()?;
    let account = Arc::new(Account::open(other.path(), world.clock().clone()));
    let restoring = host(world, other.path(), account);
    let (host, key) = (restoring.clone(), secret.clone());
    call("restore_own_signer", move || {
        block_on(host.restore_own_signer(key, approved.signer_id))
    })
    .await?;
    let (host, key) = (restoring.clone(), secret.clone());
    let signing = call("take_over_signing", move || {
        block_on(host.take_over_signing(key))
    })
    .await?;
    let held = world
        .files()
        .identity_doc(&id.public())
        .ok_or("no identity.json")?;
    let loss = crate::AccountLoss {
        dispatch_origin: held.inbox().url.clone(),
        generation: held.generation(),
        reason: crate::AccountLossReason::DataContradicts,
    };
    let (id, origin) = (Some(signing.signer_id), loss.dispatch_origin.clone());
    call("start_account_again", move || {
        block_on(restoring.start_account_again(secret, id, origin, Some(loss)))
    })
    .await?;
    Ok(())
}

/// A subscription's end through the exports: its user cancels while the Dispatch doesn't
/// answer, and the next resume finishes what the call left (Paykit spec 8.2, "Ending").
async fn cancelled_subscription(world: &World) -> TestResult {
    let wallets = Box::pin(Wallets::open(world, false)).await?;
    let id = wallets.send_request("btc", true).await?;
    world.unreachable("POST", "/ops");
    let (cancelling, request) = (wallets.payer.clone(), id.clone());
    let unanswered = call("cancel_request", move || {
        block_on(cancelling.cancel_request(request, None))
    })
    .await;
    assert!(
        matches!(&unanswered, Err(WalletError::OutcomeUnknown { failure }) if failure.kept_batch().is_some()),
        "{unanswered:?}"
    );
    let resuming = wallets.payer.clone();
    call("resume_cancelled", move || {
        block_on(resuming.resume_payments())
    })
    .await?;
    let ended = wallets.request(&id).await?;
    assert!(matches!(ended.status, RecurringRequestStatus::Cancelled));
    assert_eq!(ended.stopped_by, Some(StoppedBy::Payer));
    wallets.close().await
}

/// Whether the probe `name` ends well with `stack` bytes, run in a child process of this
/// test binary; else the child's last words, which name the thread that overflowed.
fn passes(name: &str, stack: usize) -> Result<(), String> {
    let probe_test = format!("{}::test_caller_stack_probe", module_path_in_crate());
    passes_in(&probe_test, name, stack)
}

/// As [`passes`], with the child running the test `probe_test`.
fn passes_in(probe_test: &str, name: &str, stack: usize) -> Result<(), String> {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", probe_test, "--test-threads=1"])
        .env(PROBE, format!("{name}={stack}"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(300);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > until {
            let _ = child.kill();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let read = |stream: Option<&mut dyn std::io::Read>| {
        let mut said = String::new();
        if let Some(stream) = stream {
            let _ = stream.read_to_string(&mut said);
        }
        said
    };
    let out = read(
        child
            .stdout
            .as_mut()
            .map(|out| out as &mut dyn std::io::Read),
    );
    let err = read(
        child
            .stderr
            .as_mut()
            .map(|err| err as &mut dyn std::io::Read),
    );
    if status.success() {
        // A filter that matched no test would pass too: the child must have run the probe.
        return if out.contains("1 passed; 0 failed") {
            Ok(())
        } else {
            Err(format!("the probe test didn't run: {out}"))
        };
    }
    // An overflow aborts the child, and only its stderr says so; a panic is in the output
    // the test harness kept, after the line that names where it happened.
    let mut lines: Vec<&str> = err.lines().filter(|line| !line.is_empty()).collect();
    if let Some(at) = out.lines().position(|line| line.contains("panicked at")) {
        lines.extend(out.lines().skip(at).take(4));
    }
    let last = &lines[lines.len().saturating_sub(4)..];
    Err(format!("{status}: {}", last.join(" / ")))
}

/// This module's path inside the test binary, as the test filter takes it.
fn module_path_in_crate() -> &'static str {
    let path = module_path!();
    path.split_once("::").map_or(path, |(_, inner)| inner)
}

/// What a child process runs: the probe its parent named, and nothing in a plain run.
#[test]
#[ignore = "run by the other tests of this module, in a child process"]
fn test_caller_stack_probe() {
    let Ok(asked) = std::env::var(PROBE) else {
        return;
    };
    let (name, bytes) = asked.split_once('=').unwrap();
    if name == "deeper_than_its_thread" {
        let stack: usize = bytes.parse().unwrap();
        std::thread::Builder::new()
            .name(format!("caller {name}"))
            .stack_size(stack)
            .spawn(|| {
                let frame = std::hint::black_box([1u8; 2 * GUARDED_STACK]);
                assert_eq!(frame[std::hint::black_box(0)], 1);
            })
            .unwrap()
            .join()
            .unwrap();
        return;
    }
    let measured = match name {
        "lifecycle" => [&EXPORTS[..], &CANCELLATION[..]].concat(),
        WALLET_JOURNEY => EXPORTS.to_vec(),
        CANCELLATION_JOURNEY => CANCELLATION.to_vec(),
        _ => vec![name],
    };
    if measured.iter().any(|name| EXPORTS.contains(name)) {
        super::wallet::run(Backend::Scripted, lifecycle);
    }
    if measured.iter().any(|name| CANCELLATION.contains(name)) {
        super::wallet::run(Backend::Scripted, cancelled_subscription);
    }
    // Each export the probe names was called to its end on the measured stack.
    assert_eq!(*MEASURED.lock().unwrap(), measured, "probe {name}");
}

#[test]
fn test_caller_stack_lifecycle_fits_a_swift_worker() {
    let passed = passes("lifecycle", SWIFT_WORKER_STACK);
    assert_eq!(
        passed,
        Ok(()),
        "the wallet's lifecycle overflows a {} KiB caller thread",
        SWIFT_WORKER_STACK / 1024
    );
}

#[test]
fn test_caller_stack_each_export_fits_the_guard() {
    // One process for each journey, so the two don't share a runtime's state; in it, each
    // export on a thread of its own.
    let journeys = [
        (WALLET_JOURNEY, &EXPORTS[..]),
        (CANCELLATION_JOURNEY, &CANCELLATION[..]),
    ];
    let overflowed: Vec<String> = journeys
        .into_iter()
        .filter_map(|(journey, exports)| {
            let said = passes(journey, GUARDED_STACK).err()?;
            // A process for each export then names those at fault. The journey's failure
            // stands, whatever they say.
            let alone = exports.iter().filter_map(|name| {
                passes(name, GUARDED_STACK)
                    .err()
                    .map(|said| format!("{name}: {said}"))
            });
            let mut failed = vec![format!("{journey}: {said}")];
            failed.extend(alone);
            Some(failed.join("\n"))
        })
        .collect();
    assert!(
        overflowed.is_empty(),
        "exports that don't end on a {} KiB caller thread:\n{}",
        GUARDED_STACK / 1024,
        overflowed.join("\n")
    );
}

#[test]
fn test_caller_stack_probe_reports_an_overflow() {
    // The failure path: a probe that needs more stack than its thread has fails as an
    // overflow of the thread named after it, and the test run itself goes on.
    let said = passes("deeper_than_its_thread", GUARDED_STACK).unwrap_err();
    assert!(said.contains("caller deeper_than_its_thread"), "{said}");
}

#[test]
fn test_caller_stack_probe_that_never_ran_fails() {
    // A child whose filter names no test exits well without running a probe: that is no pass.
    let said = passes_in("no_such_test", "app_id", GUARDED_STACK).unwrap_err();
    assert!(said.contains("didn't run"), "{said}");
}
