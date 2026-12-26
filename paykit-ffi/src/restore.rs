use crate::{
    fixed, CursorStatus, DispatchAlarm, NativeWallet, ProviderLossBoundary, WalletError, WalletHost,
};
use paykit_sdk::{Paykit, PaykitBackup};
use std::sync::Arc;

/// The installed client's current restore evidence (Dispatch spec 12.4).
#[derive(uniffi::Record)]
pub struct WalletRestoreState {
    /// The app remains in reconciliation, including while another registered protocol is reconciling.
    pub reconciling: bool,
    /// The cursor verdict from the verified service read, when available.
    pub cursor: Option<CursorStatus>,
    /// An alarm that stopped the installation.
    pub alarm: Option<DispatchAlarm>,
}

/// The pause of a wallet that another copy of this app took over from (Dispatch spec 3.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct WalletPause {
    /// The number of the receive key the other copy registered.
    pub n: u64,
    /// This device's clock when this wallet learned of it. `AccountEvent.RegisteredElsewhere`
    /// carries the service's time of the registration, when it is known.
    pub seen_at_ms: u64,
}

impl From<paykit_sdk::Pause> for WalletPause {
    fn from(pause: paykit_sdk::Pause) -> Self {
        Self {
            n: pause.n,
            seen_at_ms: pause.seen_at_ms,
        }
    }
}

/// Original apps, verified reports and explicit removals for one provider loss (Paykit spec 7.3).
#[derive(uniffi::Record)]
pub struct RecoveryMembers {
    /// The loss covered by the identity-signed opening (Paykit spec 7.3).
    pub loss: ProviderLossBoundary,
    /// The 32-byte hash of the opening identity document (Paykit wire 5.10).
    pub opening: Vec<u8>,
    /// The 16-byte App IDs on the opening with no verified removal (Paykit spec 7.3).
    pub originals: Vec<Vec<u8>>,
    /// Verified original reports, including any from apps removed later (Paykit wire 5.10).
    pub reports: Vec<RecoveryReport>,
    /// The 16-byte App IDs explicitly removed since the opening (Paykit spec 7.3).
    pub removed: Vec<Vec<u8>>,
}

impl From<paykit_sdk::RecoveryMembers> for RecoveryMembers {
    fn from(members: paykit_sdk::RecoveryMembers) -> Self {
        Self {
            loss: members.loss.into(),
            opening: members.opening.into(),
            originals: members.originals.into_iter().map(Vec::from).collect(),
            reports: members.reports.into_iter().map(Into::into).collect(),
            removed: members.removed.into_iter().map(Vec::from).collect(),
        }
    }
}

/// An original app's signed commitments and their verified publication (Paykit wire 5.10).
#[derive(uniffi::Record)]
pub struct RecoveryReport {
    /// The 16-byte ID of the original app that signed the report (Paykit wire 5.10).
    pub original: Vec<u8>,
    /// The authorized publisher's 16-byte App ID (Paykit wire 5.10).
    pub publisher: Vec<u8>,
    /// The exact write accepted by the service (Dispatch wire 6.3).
    pub application: ApplicationRef,
    /// The 32-byte commitment to the original app's inventory cutoff (Paykit wire 5.10).
    pub cutoff: Vec<u8>,
    /// The 32-byte commitment to the inventory at the cutoff (Paykit wire 5.10).
    pub inventory: Vec<u8>,
    /// The 32-byte commitment to the decisions for those items (Paykit wire 5.10).
    pub dispositions: Vec<u8>,
}

impl From<paykit_sdk::RecoveryReport> for RecoveryReport {
    fn from(report: paykit_sdk::RecoveryReport) -> Self {
        Self {
            original: report.original.into(),
            publisher: report.publisher.into(),
            application: ApplicationRef {
                generation: report.application.generation,
                seq: report.application.seq,
                item_hash: report.application.item_hash.into(),
            },
            cutoff: report.cutoff.into(),
            inventory: report.inventory.into(),
            dispositions: report.dispositions.into(),
        }
    }
}

/// The service's reference to an applied record write (Dispatch wire 6.3).
#[derive(uniffi::Record)]
pub struct ApplicationRef {
    /// The generation in which the write was applied (Dispatch wire 6.3).
    pub generation: u64,
    /// The sequence of the write within that generation (Dispatch wire 6.3).
    pub seq: u64,
    /// The 32-byte hash of the full applied item (Dispatch wire 6.3).
    pub item_hash: Vec<u8>,
}

#[uniffi::export]
impl WalletHost {
    /// Restore the wallet from a protected backup (Dispatch spec 12.4).
    /// Supply the App ID saved alongside the protected backup. The exclusive store
    /// rejects reads and writes to any other app before an installation can change.
    ///
    /// Calling it again with the same backup, after a stop before the host noted the restore,
    /// opens a wallet that still runs as `load` does, with what it did since. One that paused,
    /// stopped on an alarm, left or is gone, and a damaged store, are restored anew.
    ///
    /// Over an installed wallet, a backup from before the answers and list recovery that
    /// wallet keeps of a provider loss is refused as `backup_outdated`, with nothing changed:
    /// open the installed wallet (`load`), or restore a later backup (Dispatch spec 12.6).
    ///
    /// Bytes that aren't a backup are `InvalidInput`. A backup that doesn't verify or is of
    /// another version is refused as `backup_unusable`, before anything is written; so is one
    /// restored in place over an installation with such state.
    pub async fn restore(
        &self,
        app_id: Vec<u8>,
        bytes: Vec<u8>,
    ) -> Result<Arc<NativeWallet>, WalletError> {
        let this = self.clone();
        crate::runtime::run(move || async move {
            let id = fixed(app_id, "app id")?;
            // Bytes that don't read as a backup are the caller's input, refused before the
            // wallet opens.
            let backup =
                PaykitBackup::from_bytes(&bytes).map_err(|_| WalletError::invalid("backup"))?;
            // A backup restores with the protocols its app ran, one layer each (Dispatch spec
            // 12.4): Paykit alone, or Paykit and `swap`.
            let swap = backup
                .protocol_names()
                .map_err(|_| WalletError::invalid("backup"))?
                .iter()
                .any(|name| name == swap_protocol::PROTOCOL);
            this.open_wallet(id, async |env| {
                Ok(if swap {
                    let mut app = Paykit::restore_with_protocols(
                        env,
                        this.config.clone(),
                        &backup,
                        this.rail.clone(),
                        this.timer.clone(),
                        crate::wallet::with_swap,
                    )
                    .await
                    .map_err(crate::error::backup_refused)?;
                    // Before anything can send them, at a restore in place too, where the
                    // restore holds no message both stores still owe.
                    crate::swap_requests::ready_queue(&mut app).await?;
                    app
                } else {
                    Paykit::restore(
                        env,
                        this.config.clone(),
                        &backup,
                        this.rail.clone(),
                        this.timer.clone(),
                    )
                    .await
                    .map_err(crate::error::backup_refused)?
                })
            })
            .await
        })
        .await
    }
}

#[uniffi::export]
impl NativeWallet {
    /// Read the opening, removals and verified reports for the loss this wallet follows,
    /// or return none when there is no loss. The current recovery grant and key are
    /// required. Membership alone settles no payment or credit. An unavailable grant,
    /// key or opening gives `NotNow`. A different loss gives `LossChanged` (Paykit spec 7.3).
    pub async fn recovery_members(&self) -> Result<Option<RecoveryMembers>, WalletError> {
        self.with_wallet(|app| {
            Box::pin(async move { Ok(app.recovery_members().await?.map(Into::into)) })
        })
        .await
    }

    /// Inspect the installed state before or after a foreground read, including after reopening.
    pub async fn restore_state(&self) -> Result<WalletRestoreState, WalletError> {
        self.read_wallet(move |wallet| {
            Box::pin(async move {
                let app = wallet.app_mut();
                // Local inspection reloads a failed commit without handing duties to the host.
                app.pending_duty_events().await?;
                Ok(WalletRestoreState {
                    reconciling: app.reconcile_mode(),
                    cursor: app.restore_held_cursor().map(Into::into),
                    alarm: app.alarm().cloned().map(Into::into),
                })
            })
        })
        .await
    }

    /// The wallet's pause: another copy of this app, such as one restored on the user's new
    /// phone, took over from this one (Dispatch spec 3.6). It sends no request, so a host asks
    /// right after `WalletHost::load`, and shows what it answers as a status, not a question.
    ///
    /// While paused, the wallet refuses calls that pay, send or take a backup with the code
    /// `paused` (`WalletError::Recovery`). Nothing it holds is lost. Lists such as `payments`
    /// still show what it held.
    ///
    /// If the wallet paused before it first listed its shared records, or before it listed
    /// them again after a restore or a change of certificate, it may lack some records.
    /// The lists `requests`, `recurring_requests`, `payee_activity`, `receipts`,
    /// `request_receipts` and `allowances` then stay incomplete (`complete`), and `request`,
    /// `recurring_request` and `allowance` are refused with `paused` too.
    ///
    /// Only the user ends it, by going on with this phone: the host then calls
    /// `WalletHost::restore` with this app's ID and its newest backup, on the same store. The
    /// other copy is paused in its turn. A user who doesn't recognize the other copy removes
    /// the app in their signer.
    pub async fn paused(&self) -> Result<Option<WalletPause>, WalletError> {
        self.with_wallet(move |wallet| {
            Box::pin(async move {
                // Local inspection reloads a failed commit without handing duties to the host.
                wallet.app_mut().pending_duty_events().await?;
                Ok(wallet.paused().map(Into::into))
            })
        })
        .await
    }
}
