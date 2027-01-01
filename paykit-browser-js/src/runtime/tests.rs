//! That a [`Signal`] wakes the task that waits for it, and when a limit starts. The timer of the
//! other tests wakes its task again and again, so they pass without that wake-up.

use super::*;
use crate::testing::NoWait;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Wake;

/// A waiting task, which counts how often it was woken.
#[derive(Default)]
struct Task(AtomicUsize);

impl Wake for Task {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Task {
    fn poll(self: &Arc<Self>, signal: &Signal) -> Poll<()> {
        signal.poll(&mut Context::from_waker(&Arc::clone(self).into()))
    }

    fn woken(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

#[test]
fn test_runtime_signal_wakes_the_task_that_waits() {
    let (signal, task) = (Signal::default(), Arc::new(Task::default()));
    assert!(task.poll(&signal).is_pending());
    assert_eq!(task.woken(), 0);
    signal.set(true);
    assert_eq!(task.woken(), 1);
    assert!(task.poll(&signal).is_ready());
}

#[test]
fn test_runtime_signal_set_before_the_first_poll_is_ready() {
    let (signal, task) = (Signal::default(), Arc::new(Task::default()));
    signal.set(true);
    assert!(task.poll(&signal).is_ready());
    assert_eq!(task.woken(), 0);
}

#[test]
fn test_runtime_signal_that_is_not_set_wakes_nobody_and_keeps_the_wait() {
    let (signal, task) = (Signal::default(), Arc::new(Task::default()));
    signal.set(true);
    signal.set(false);
    assert!(task.poll(&signal).is_pending());
    signal.set(false);
    assert_eq!(task.woken(), 0);
    signal.set(true);
    assert_eq!(task.woken(), 1);
}

#[tokio::test]
async fn test_runtime_limit_over_at_its_start_still_ends_the_wait() {
    let mut limit = started(&NoWait, 0).await;
    let call = std::future::pending::<()>();
    assert_eq!(before(&mut limit, call).await, None);
}
