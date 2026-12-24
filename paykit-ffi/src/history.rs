//! Records of finished payments at the user's Homeserver (Paykit spec 6.1): keeping what the
//! wallet knows of them current, and reading them before the user acts on one.

use crate::runtime::{self, HOST_CALL_LIMIT};
use crate::{NativeWallet, WalletError};
use paykit_sdk::{HistoryStep, HistoryStepAnswer, HistoryWork, Paykit};
use pubky_dispatch_client::transport::BoxFuture;
use std::sync::PoisonError;
use tokio::time::{timeout_at, Instant};

#[uniffi::export]
impl NativeWallet {
    /// Do the next part of the wallet's work on its records at the user's Homeserver, and say
    /// whether to call it again: true until nothing is left for now (Paykit spec 6.1). Call it
    /// in a loop once after the wallet was opened, and whenever the app is idle, such as after a
    /// `receive` with nothing left to read. One call reads or writes a few files and lets every
    /// other call of the wallet go on meanwhile. It may be cut off at any moment, by a cancelled
    /// wait or the end of the app: later calls go on from what the wallet holds.
    ///
    /// Without history records, as before any record was moved, it makes no request. A
    /// Homeserver that doesn't answer or refuses is no error: it returns false, and the next
    /// idle time tries again. Nothing needs to be shown for it.
    pub async fn update_history(&self) -> Result<bool, WalletError> {
        let kept = self.history().take();
        let mut work = kept.unwrap_or_else(HistoryWork::idle);
        let (mut work, step) = self
            .with_wallet(move |app| {
                Box::pin(async move {
                    let step = app.next_history_step(&mut work).await?;
                    Ok((work, step))
                })
            })
            .await?;
        let Some(step) = step else {
            return Ok(false);
        };
        let home = self.home.clone();
        let answer =
            runtime::run_while_waited(move || async move { Ok(step.run(home.as_ref()).await) })
                .await?;
        let work = self
            .with_wallet(move |app| {
                Box::pin(async move {
                    app.finish_history_step(&mut work, answer).await?;
                    Ok(work)
                })
            })
            .await?;
        *self.history() = Some(work);
        Ok(true)
    }
}

/// How one turn with the wallet went on the way to a call of the user's.
enum Turn<T, F> {
    /// The call was made.
    Made(T),
    /// This has to be read at the Homeserver first.
    Read(HistoryWork, HistoryStep, F),
}

impl NativeWallet {
    fn history(&self) -> std::sync::MutexGuard<'_, Option<HistoryWork>> {
        self.history.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `call`, what the user does with a request or a Billing Period, once the history files
    /// that may hold a payment or a stop of it were read by `work` (Paykit spec 6.1, "Not
    /// here"). They are read without the wallet, for at most [`HOST_CALL_LIMIT`] in all: what
    /// wasn't read by then the wallet can't tell of, and `call` judges it so. With nothing to
    /// read, or no work, `call` runs at once in the same turn.
    pub(crate) async fn once_looked_up<T, F>(
        &self,
        work: impl Into<Option<HistoryWork>>,
        mut call: F,
    ) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let Some(mut work) = work.into() else {
            return self.with_wallet(call).await;
        };
        let until = Instant::now() + HOST_CALL_LIMIT;
        let mut answer = None;
        loop {
            let turn = self.with_wallet(move |app| {
                Box::pin(async move {
                    match next_step(app, &mut work, answer).await {
                        Some(step) => Ok(Turn::Read(work, step, call)),
                        None => call(app).await.map(Turn::Made),
                    }
                })
            });
            let step;
            (work, step, call) = match turn.await? {
                Turn::Made(told) => return Ok(told),
                Turn::Read(work, step, call) => (work, step, call),
            };
            let home = self.home.clone();
            answer = runtime::run_while_waited(move || async move {
                Ok(timeout_at(until, step.run(home.as_ref())).await.ok())
            })
            .await?;
            if answer.is_none() {
                return self.with_wallet(call).await;
            }
        }
    }
}

/// Give the wallet the `answer` to the last step, and take the next one. A step that fails ends
/// the look-up: the call it is for says what holds the wallet.
async fn next_step(
    app: &mut Paykit,
    work: &mut HistoryWork,
    answer: Option<HistoryStepAnswer>,
) -> Option<HistoryStep> {
    if let Some(answer) = answer {
        app.finish_history_step(work, answer).await.ok()?;
    }
    app.next_history_step(work).await.ok()?
}
