//! Records of finished payments at the user's Homeserver (Paykit spec 6.1): moving them there,
//! keeping what the wallet knows of them current, and reading one before the user makes the
//! payment.

use crate::runtime::{self, HOST_CALL_LIMIT};
use crate::wallet::told;
use crate::{NativeWallet, WalletError};
use paykit_sdk::{HistoryStep, HistoryStepAnswer, HistoryWork, Paykit};
use pubky_dispatch_client::transport::BoxFuture;
use std::sync::PoisonError;
use tokio::sync::watch;
use tokio::time::{timeout_at, Instant};

#[uniffi::export]
impl NativeWallet {
    /// Do the next part of the wallet's work on its records at the user's Homeserver, where those
    /// of finished payments move, and say whether to call it again: true until nothing is left
    /// for now (Paykit spec 6.1). Call it in a loop once after the wallet was opened, and whenever
    /// the app is idle, such as after a `receive` with nothing left to read. One call reads or
    /// writes a few files and lets every other call of the wallet go on meanwhile. It may be cut
    /// off at any moment, by a cancelled wait or the end of the app: later calls go on from what
    /// the wallet holds.
    ///
    /// With no record moved or ready to move, it asks the Homeserver nothing. A Homeserver that
    /// doesn't answer or refuses is no error: it returns false, and the next idle time tries
    /// again. Nothing needs to be shown for it.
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

impl NativeWallet {
    fn history(&self) -> std::sync::MutexGuard<'_, Option<HistoryWork>> {
        self.history.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `call`, about the user's payment of a request or a Billing Period, once `work` read
    /// what the history files hold of it ([`Self::look_up`]).
    pub(crate) async fn once_looked_up<T, F>(
        &self,
        work: impl Into<Option<HistoryWork>>,
        call: F,
    ) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>>
            + Clone
            + Send
            + 'static,
    {
        if let Some(work) = work.into() {
            self.look_up(work, None).await?;
        }
        self.with_payee(call).await
    }

    /// Have `work` read the history files that may hold the payment the user is about to make
    /// (Paykit spec 6.1, "Not here"). They are read without the wallet, for at
    /// most [`HOST_CALL_LIMIT`] in all: what wasn't read by then the wallet can't tell of, and
    /// the call that follows judges it so. Told at `stop`, the host no longer waits for them: the
    /// call it is for isn't made then.
    pub(crate) async fn look_up(
        &self,
        mut work: HistoryWork,
        mut stop: Option<&mut watch::Receiver<()>>,
    ) -> Result<(), WalletError> {
        let until = Instant::now() + HOST_CALL_LIMIT;
        let mut answer = None;
        loop {
            let turn = self.with_wallet(move |app| {
                Box::pin(async move {
                    let step = next_step(app, &mut work, answer).await;
                    Ok(step.map(|step| (work, step)))
                })
            });
            // Ended while it waits for this turn, it leaves the turn to run without it: that takes in
            // what was read of the history and starts nothing else.
            let turn = tokio::select! {
                turn = turn => turn?,
                () = told(stop.as_deref_mut()) => return Err(WalletError::wait_ended()),
            };
            let Some((kept, step)) = turn else {
                return Ok(());
            };
            work = kept;
            let home = self.home.clone();
            let read = runtime::run_while_waited(move || async move {
                Ok(timeout_at(until, step.run(home.as_ref())).await.ok())
            });
            answer = tokio::select! {
                read = read => read?,
                () = self.told_outside(stop.as_deref_mut()) => return Err(WalletError::wait_ended()),
            };
            if answer.is_none() {
                return Ok(());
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
