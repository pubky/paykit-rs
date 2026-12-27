//! The bindings' own runtime. Every SDK future, host callback and network call runs on its
//! threads, never on the thread a host calls from: a host thread only waits for an answer.
use crate::WalletError;
use std::{
    cell::Cell,
    future::Future,
    pin::Pin,
    sync::{Mutex, OnceLock},
    time::Duration,
};

/// The stack of every runtime thread. The deepest of the SDK's flow tests, its own frames
/// included, needs under 0.6 MiB in a release build and under 1.75 MiB in a debug one, on
/// Linux x86_64; 4 MiB leaves room for either.
pub(crate) const THREAD_STACK_BYTES: usize = 4 * 1024 * 1024;

/// How long a call that pays waits for the host's `pay` before it answers that the payment is
/// pending, possibly sent. The wallet itself stops waiting sooner, once another call waits for
/// it. The host's `pay` goes on to its end and its answer is recorded then.
pub(crate) const PAY_LIMIT: Duration = Duration::from_secs(30);

/// How long a command waits for any other asynchronous host call: a payment lookup, the
/// Allowance history, a proof check or a Homeserver call ([`host_call`]).
pub(crate) const HOST_CALL_LIMIT: Duration = Duration::from_secs(10);

/// How long a call that uses the identity's signer waits for another one to end. Dispatch and
/// Homeserver calls can take longer, and the user waits for some of these calls.
pub(crate) const SIGNER_TURN_LIMIT: Duration = Duration::from_secs(5);

/// The longest a host can wait for its app to leave ([`crate::NativeWallet::leave_dispatch`]):
/// the user is signing out.
pub(crate) const LEAVE_LIMIT: Duration = Duration::from_secs(5);

const WORKER_THREADS: usize = 2;

fn runtime() -> Result<&'static tokio::runtime::Runtime, WalletError> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    static STARTING: Mutex<()> = Mutex::new(());
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    // One builder at a time, so a second runtime is never built and then dropped, which
    // would block inside the caller's async context.
    let _starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let built = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKER_THREADS)
        .thread_stack_size(THREAD_STACK_BYTES)
        .thread_name("paykit-wallet")
        .enable_all()
        .build()
        .map_err(|_| WalletError::RuntimeUnavailable)?;
    Ok(RUNTIME.get_or_init(|| built))
}

/// Build `make`'s future on the heap, in a frame that has returned before the future is polled.
/// A host's thread polls an export, on a stack as small as its own runtime gives it, and a debug
/// build keeps a stack slot of the full size of every future that a poll builds, `Box::pin` of it
/// included. So the longer steps of an export are built here: the caller's frame then holds only
/// the box.
#[inline(never)]
pub(crate) fn on_heap<F: Future>(make: impl FnOnce() -> F) -> Pin<Box<F>> {
    Box::pin(make())
}

/// Start `work` on the wallet runtime. It runs to its end even when nobody waits for it.
pub(crate) fn spawn<F>(work: F) -> Result<tokio::task::JoinHandle<F::Output>, WalletError>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    Ok(runtime()?.spawn(work))
}

/// Start the work `start` makes on the wallet runtime. `start` is called there, and the
/// work's future lives on the heap from then on: the host's thread, which polls the export,
/// holds and moves only `start` and a small task, never the work's future. A debug build gives
/// that future its full size in every frame that builds or moves it, and a host's thread may
/// have as little as 512 KiB of stack, as a Swift concurrency worker has.
fn start<S, F>(start: S) -> Result<tokio::task::JoinHandle<F::Output>, WalletError>
where
    S: FnOnce() -> F + Send + 'static,
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    spawn(async move { Box::pin(start()).await })
}

/// Run the work `start` makes on the wallet runtime ([`start`]) and wait for its answer. A
/// host that stops waiting only stops this wait: the work itself runs to its end.
pub(crate) async fn run<S, F, T>(start: S) -> Result<T, WalletError>
where
    S: FnOnce() -> F + Send + 'static,
    F: Future<Output = Result<T, WalletError>> + Send + 'static,
    T: Send + 'static,
{
    refuse_reentry()?;
    self::start(start)?.await.map_err(|_| WalletError::Closed)?
}

/// Run the work `start` makes, which has no effect of its own such as a wait, on the wallet
/// runtime ([`start`]) for as long as the caller waits: a caller that stops waiting stops the
/// work too.
pub(crate) async fn run_while_waited<S, F, T>(start: S) -> Result<T, WalletError>
where
    S: FnOnce() -> F + Send + 'static,
    F: Future<Output = Result<T, WalletError>> + Send + 'static,
    T: Send + 'static,
{
    struct Stop(tokio::task::AbortHandle);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    refuse_reentry()?;
    let task = self::start(start)?;
    let _stop = Stop(task.abort_handle());
    task.await.map_err(|_| WalletError::Closed)?
}

/// Make the asynchronous host call `call` as a task of its own and wait for its answer until
/// `until`: `None` when none came by then, or when the call ended without one. The call is
/// never dropped before it ends, whoever stops waiting: dropping it would cancel the host's
/// work on this thread, inside whatever library that work is waiting in, and on Android that
/// can end the process. An answer that comes after the wait is thrown away. The task holds
/// only what `call` does, so a call that outlives its wallet keeps neither the wallet nor its
/// store open.
///
/// A call that never ends keeps its task until the process ends. A command makes its host
/// calls one after another and waits out the limit for each, so each running command leaves
/// at most one more behind per limit; the host bounds its own calls. `pay` has its own task
/// ([`crate::flights`]), which keeps the late answer.
pub(crate) async fn host_call<F>(until: tokio::time::Instant, call: F) -> Option<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    // Commands run on the bindings' runtime, so the task does too.
    let answer = tokio::spawn(call);
    tokio::time::timeout_at(until, answer).await.ok()?.ok()
}

thread_local! {
    static IN_CALLBACK: Cell<u32> = const { Cell::new(0) };
}

/// Mark the current thread as running a synchronous host callback for `call`'s duration,
/// so a wallet call the host makes from inside it is refused instead of waiting for the
/// command that is waiting for the callback.
pub(crate) fn in_callback<T>(call: impl FnOnce() -> T) -> T {
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            IN_CALLBACK.with(|depth| depth.set(depth.get().saturating_sub(1)));
        }
    }
    IN_CALLBACK.with(|depth| depth.set(depth.get().saturating_add(1)));
    let _leave = Leave;
    call()
}

/// Refuse a wallet call made from inside a synchronous host callback on this thread.
pub(crate) fn refuse_reentry() -> Result<(), WalletError> {
    if IN_CALLBACK.with(Cell::get) > 0 {
        Err(WalletError::Reentrant)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// The name of the thread this runs on.
    fn here() -> Option<String> {
        std::thread::current().name().map(str::to_owned)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_runtime_builds_and_runs_work_on_its_own_threads() {
        let (built, ran) = run(|| {
            let built = here();
            async move { Ok((built, here())) }
        })
        .await
        .unwrap();
        assert_eq!(built.as_deref(), Some("paykit-wallet"));
        assert_eq!(ran.as_deref(), Some("paykit-wallet"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_runtime_work_runs_on_when_its_wait_is_dropped() {
        let (go, gate) = tokio::sync::oneshot::channel::<()>();
        let (done, finished) = tokio::sync::oneshot::channel();
        let mut call = Box::pin(run(move || async move {
            let _ = gate.await;
            let _ = done.send(());
            Ok(())
        }));
        let waker = std::task::Waker::noop();
        let polled = call
            .as_mut()
            .poll(&mut std::task::Context::from_waker(waker));
        assert!(polled.is_pending());
        drop(call);
        go.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(30), finished)
            .await
            .expect("the work ran to its end")
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_runtime_waited_work_stops_with_its_wait() {
        struct Dropped(Arc<AtomicBool>, Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
                if let Some(told) = self.1.take() {
                    let _ = told.send(());
                }
            }
        }
        let stopped = Arc::new(AtomicBool::new(false));
        let (started, running) = tokio::sync::oneshot::channel();
        let (told, dropped) = tokio::sync::oneshot::channel();
        let held = Dropped(stopped.clone(), Some(told));
        let mut call = Box::pin(run_while_waited(move || async move {
            let _held = held;
            let _ = started.send(());
            std::future::pending::<Result<(), WalletError>>().await
        }));
        let waker = std::task::Waker::noop();
        let polled = call
            .as_mut()
            .poll(&mut std::task::Context::from_waker(waker));
        assert!(polled.is_pending());
        tokio::time::timeout(Duration::from_secs(30), running)
            .await
            .expect("the work started")
            .unwrap();
        drop(call);
        tokio::time::timeout(Duration::from_secs(30), dropped)
            .await
            .expect("the work stopped with its wait")
            .unwrap();
        assert!(stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn test_runtime_refuses_work_from_inside_a_callback_before_it_is_built() {
        let built = Arc::new(AtomicBool::new(false));
        let building = built.clone();
        let refused = in_callback(|| {
            let mut call = Box::pin(run(move || {
                building.store(true, Ordering::SeqCst);
                async { Ok(()) }
            }));
            let waker = std::task::Waker::noop();
            call.as_mut()
                .poll(&mut std::task::Context::from_waker(waker))
        });
        assert!(matches!(
            refused,
            std::task::Poll::Ready(Err(WalletError::Reentrant))
        ));
        assert!(!built.load(Ordering::SeqCst));
    }
}
