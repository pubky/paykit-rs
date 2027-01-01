//! Opening the wallet's store while another tab or worker may still hold it.

use std::future::Future;

use paykit_sdk::Timer;

/// How often a store that is in use is tried, and the wait between two tries, in milliseconds: a
/// worker that was just ended releases its files a moment later. After that the caller is told.
const TRIES: u32 = 41;
const PAUSE_MS: u64 = 250;

/// The result of `open`, tried again for about ten seconds while `in_use` holds for its error.
///
/// # Errors
///
/// The error of the last try.
pub async fn retry_while_in_use<T, E, F>(
    timer: &dyn Timer,
    mut open: impl FnMut() -> F,
    in_use: impl Fn(&E) -> bool,
) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    for _ in 1..TRIES {
        match open().await {
            Err(error) if in_use(&error) => timer.sleep(PAUSE_MS).await,
            opened => return opened,
        }
    }
    open().await
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::testing::NoWait;
    use std::cell::Cell;

    /// The result of opening a store that is in use for the first `held` tries, and the tries.
    async fn opened(held: u32, error: &'static str) -> (Result<u32, &'static str>, u32) {
        let tries = Cell::new(0);
        let open = || async {
            tries.set(tries.get() + 1);
            if tries.get() <= held {
                Err(error)
            } else {
                Ok(tries.get())
            }
        };
        let result = retry_while_in_use(&NoWait, open, |error| *error == "in use").await;
        (result, tries.get())
    }

    #[tokio::test]
    async fn test_store_in_use_is_tried_again_until_it_is_free() {
        assert_eq!(opened(0, "in use").await, (Ok(1), 1));
        assert_eq!(opened(3, "in use").await, (Ok(4), 4));
    }

    #[tokio::test]
    async fn test_store_in_use_for_good_is_told_after_a_bounded_time() {
        assert_eq!(opened(u32::MAX, "in use").await, (Err("in use"), TRIES));
    }

    #[tokio::test]
    async fn test_store_other_failures_are_told_at_once() {
        assert_eq!(opened(1, "corrupt").await, (Err("corrupt"), 1));
    }
}
