//! Push registration of the app at its current service, through the reference push relay
//! (Dispatch spec 9; Dispatch wire 8.1, 8.3).
//!
//! The Dispatch client checks the relay origin, the relay URL and the device token: the
//! bindings pass them on unchanged. These bindings register through the reference relay's
//! `POST /v1/register` only; they bind no host-implemented relay, no read of the
//! registration, and no sharing of handles between the app's devices.

use crate::{NativeWallet, WalletError};
use pubky_dispatch_client::{
    app::{self, HttpPushRelay, PushRegistration},
    transport::Transport,
};
use std::sync::Arc;

/// The APNs gateway an iOS device token belongs to.
#[derive(uniffi::Enum)]
pub enum ApnsEnv {
    /// Apple's production APNs gateway.
    Production,
    /// Apple's sandbox APNs gateway.
    Sandbox,
}

impl From<ApnsEnv> for app::ApnsEnv {
    fn from(env: ApnsEnv) -> Self {
        match env {
            ApnsEnv::Production => Self::Production,
            ApnsEnv::Sandbox => Self::Sandbox,
        }
    }
}

/// The push platform a device registers for with the push relay.
#[derive(uniffi::Enum)]
pub enum PushPlatform {
    /// Apple Push Notification service (iOS).
    Apns {
        /// The APNs gateway, or `None` for the relay's default.
        env: Option<ApnsEnv>,
    },
    /// Firebase Cloud Messaging (Android).
    Fcm,
}

impl From<PushPlatform> for app::PushPlatform {
    fn from(platform: PushPlatform) -> Self {
        match platform {
            PushPlatform::Apns { env } => Self::Apns {
                env: env.map(Into::into),
            },
            PushPlatform::Fcm => Self::Fcm,
        }
    }
}

/// The vendor's push relay, reached at its `https://` origin through the wallet's transport.
/// The device token and push key go only to that origin. Build it with
/// `NativeWallet::push_relay`, and pass it only to the wallet that built it.
#[derive(uniffi::Object)]
pub struct WalletPushRelay {
    relay: HttpPushRelay,
    /// The transport of the wallet that built it, which `relay` sends through: a wallet with
    /// another transport refuses this relay.
    transport: Arc<dyn Transport>,
}

impl std::fmt::Debug for WalletPushRelay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalletPushRelay")
            .field("relay", &self.relay)
            .finish_non_exhaustive()
    }
}

impl NativeWallet {
    /// Refuse, before any call, a relay that sends through another transport than this
    /// wallet's: one built by a wallet of another host.
    fn check_own_relay(&self, relay: &WalletPushRelay) -> Result<(), WalletError> {
        if Arc::ptr_eq(&relay.transport, &self.transport) {
            Ok(())
        } else {
            Err(WalletError::invalid("push relay"))
        }
    }
}

/// The app's push registration at its current service. The push key is left out: the
/// service signs pushes with it and the relay checks them, so the host never needs it.
#[derive(uniffi::Record)]
pub struct WalletPushRegistration {
    /// The relay URL the service sends pushes to.
    pub relay_url: String,
    /// How many handles the service keeps for this registration.
    pub handles: u64,
}

impl From<PushRegistration> for WalletPushRegistration {
    fn from(registration: PushRegistration) -> Self {
        Self {
            relay_url: registration.relay_url,
            handles: registration.handles,
        }
    }
}

#[uniffi::export]
impl NativeWallet {
    /// The push relay at `origin`, an `https://<host>` origin on port 443 with no path, query,
    /// fragment or user info, for devices of `platform`, reached through this wallet's
    /// transport.
    ///
    /// Fails with `InvalidInput` (`push relay origin`) for any other origin. Pass the relay
    /// only to this wallet's push calls: a wallet opened with another host's transport
    /// refuses it with `InvalidInput` (`push relay`), so a relay never sends through a
    /// transport other than the calling wallet's.
    pub fn push_relay(
        &self,
        origin: String,
        platform: PushPlatform,
    ) -> Result<Arc<WalletPushRelay>, WalletError> {
        let relay = HttpPushRelay::new(&origin, platform.into(), self.transport.clone())
            .map_err(|_| WalletError::invalid("push relay origin"))?;
        Ok(Arc::new(WalletPushRelay {
            relay,
            transport: self.transport.clone(),
        }))
    }

    /// Register this device for pushes at the app's current service: the service mints a
    /// push key, `relay` binds `device_token` to it, and the service keeps the relay's handle
    /// for `relay_url` (Dispatch spec 9 steps 1 to 3). Registering again at the same relay URL
    /// keeps the push key; another relay URL replaces the registration. Each step is saved as
    /// it completes, so after a failure the same call, or `reregister_push`, resumes it. The
    /// next receive reports `PushRegistered`.
    ///
    /// The relay is asked only after the service has started the registration, so after a
    /// `push_relay_refused` the previous registration may no longer be active and the saved
    /// setting holds the refused inputs: call this again with correct ones (`reregister_push`
    /// would repeat the refused ones). The wallet's transport refuses a relay host with an
    /// address that isn't public, which can depend on the current network, such as a captive
    /// portal or filtering DNS: the same inputs (`reregister_push`) may pass on another
    /// network. After `push_relay_quota_exceeded`, call `rotate_push_key`: registering again
    /// at the same relay URL keeps the push key.
    ///
    /// After a restore, the call makes the restore's first read before it writes, as
    /// Paykit's own outgoing calls do, and the next receive reports what that read found
    /// (Dispatch spec 12.4). When that read fails, the call fails as the read does, and
    /// while it can't settle the restore yet, the call is refused with `client_not_now`;
    /// either way it registers nothing.
    ///
    /// The push calls are also refused with `client_not_now` when the registration at the
    /// service kept changing through each of its three starts, such as when another device
    /// of the same App ID registers or a rotation runs at the same time. This needs no user:
    /// make the same push call again.
    ///
    /// Fails with `InvalidInput` (`push relay`), before any call, when `relay` was built by a
    /// wallet with another transport, such as one opened by another host.
    pub async fn register_push(
        &self,
        relay: Arc<WalletPushRelay>,
        relay_url: String,
        device_token: String,
    ) -> Result<WalletPushRegistration, WalletError> {
        self.check_own_relay(&relay)?;
        self.with_wallet(move |app| {
            Box::pin(async move {
                app.read_first_after_restore().await?;
                Ok(app
                    .app_mut()
                    .register_push(&relay.relay, &relay_url, &device_token)
                    .await?
                    .into())
            })
        })
        .await
    }

    /// Register again with the relay URL and device token the app keeps, when its
    /// registration isn't set at its current service: after a provider change, or a
    /// registration a failure left half done. The registration as it stands when it is set
    /// already; `None` when the app keeps no push setting. After a restore, the call makes
    /// the restore's first read first, as `register_push` does. Refused as `client_not_now`
    /// when the registration kept changing, as for `register_push`. A relay built by a wallet
    /// with another transport fails with `InvalidInput` (`push relay`), as for
    /// `register_push`.
    pub async fn reregister_push(
        &self,
        relay: Arc<WalletPushRelay>,
    ) -> Result<Option<WalletPushRegistration>, WalletError> {
        self.check_own_relay(&relay)?;
        self.with_wallet(move |app| {
            Box::pin(async move {
                app.read_first_after_restore().await?;
                Ok(app
                    .app_mut()
                    .reregister_push(&relay.relay)
                    .await?
                    .map(Into::into))
            })
        })
        .await
    }

    /// Rotate the push key: the service mints a new one in place of the current, and the
    /// device registers with the relay again under it (Dispatch spec 9 step 1). Refused as
    /// `client_not_now` without a registration at the current service, or when the
    /// registration kept changing, as for `register_push`. After a
    /// `push_relay_refused` the old push key may no longer be active and the saved setting
    /// holds the refused inputs: call `register_push` again with correct ones. After a
    /// restore, the call makes the restore's first read first, as `register_push` does. A
    /// relay built by a wallet with another transport fails with `InvalidInput`
    /// (`push relay`), as for `register_push`.
    pub async fn rotate_push_key(
        &self,
        relay: Arc<WalletPushRelay>,
    ) -> Result<WalletPushRegistration, WalletError> {
        self.check_own_relay(&relay)?;
        self.with_wallet(move |app| {
            Box::pin(async move {
                app.read_first_after_restore().await?;
                Ok(app.app_mut().rotate_push_key(&relay.relay).await?.into())
            })
        })
        .await
    }

    /// Remove this device's push registration at the app's current service and the push
    /// setting the app keeps (Dispatch spec 9 step 3). Without a setting this changes nothing.
    /// The next receive reports `PushRemoved` when a registration was removed, and
    /// `reregister_push` then answers `None`. After a restore, the call makes the restore's
    /// first read first, as `register_push` does.
    pub async fn unregister_push(&self) -> Result<(), WalletError> {
        self.with_wallet(|app| {
            Box::pin(async move {
                app.read_first_after_restore().await?;
                Ok(app.app_mut().unregister_push().await?)
            })
        })
        .await
    }
}
