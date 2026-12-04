//! Push registration of the app at its current service, through the reference push relay
//! (Dispatch spec 9; Dispatch wire 8.1, 8.3).
//!
//! The Dispatch client checks the relay origin, the relay URL and the device token: the
//! bindings pass them on unchanged. These bindings register through the reference relay's
//! `POST /v1/register` only; they bind no host-implemented relay, no read of the
//! registration, and no sharing of handles between the app's devices.

use crate::{NativeWallet, WalletError, WalletHost};
use pubky_dispatch_client::app::{self, HttpPushRelay, PushRegistration};
use std::{fmt, sync::Arc};

/// The APNs gateway an iOS device token belongs to (Dispatch spec 9; Dispatch wire 8.1, 8.3).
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

/// The push platform a device registers for with the push relay (Dispatch spec 9; Dispatch
/// wire 8.1, 8.3).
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

/// The vendor's push relay, reached at its `https://` origin through the host's transport
/// (Dispatch spec 9; Dispatch wire 8.1, 8.3). The device token and push key go only to that
/// origin. Its `Debug` shows neither the origin nor the platform.
#[derive(uniffi::Object)]
pub struct WalletPushRelay {
    relay: HttpPushRelay,
}

impl fmt::Debug for WalletPushRelay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalletPushRelay").finish_non_exhaustive()
    }
}

#[uniffi::export]
impl WalletPushRelay {
    /// The relay at `origin`, an `https://<host>` origin on port 443 with no path, query,
    /// fragment or user info, for devices of `platform`, reached through `host`'s transport
    /// (Dispatch spec 9; Dispatch wire 8.1, 8.3).
    ///
    /// Fails with `InvalidInput` (`push relay origin`) for any other origin.
    #[uniffi::constructor]
    pub fn new(
        host: Arc<WalletHost>,
        origin: String,
        platform: PushPlatform,
    ) -> Result<Arc<Self>, WalletError> {
        let relay = HttpPushRelay::new(&origin, platform.into(), host.transport.clone())
            .map_err(|_| WalletError::invalid("push relay origin"))?;
        Ok(Arc::new(Self { relay }))
    }
}

/// The app's push registration at its current service (Dispatch spec 9; Dispatch wire 8.1,
/// 8.3). The push key is left out: the service signs pushes with it and the relay checks
/// them, so the host never needs it.
#[derive(uniffi::Record)]
pub struct WalletPushRegistration {
    /// The relay URL the service sends pushes to.
    pub relay_url: String,
    /// The handles the service keeps for this registration.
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
    /// Register this device for pushes at the app's current service: the service mints a
    /// push key, `relay` binds `device_token` to it, and the service keeps the relay's handle
    /// for `relay_url` (Dispatch spec 9 steps 1 to 3; Dispatch wire 8.1, 8.3). Registering
    /// again at the same relay URL keeps the push key; another relay URL replaces the
    /// registration. Each step is saved as it completes, so after a failure the same call, or
    /// `reregister_push`, resumes it. The next receive reports `PushRegistered`.
    pub async fn register_push(
        &self,
        relay: Arc<WalletPushRelay>,
        relay_url: String,
        device_token: String,
    ) -> Result<WalletPushRegistration, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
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
    /// registration a failure left half done (Dispatch spec 9; Dispatch wire 8.1, 8.3). The
    /// registration as it stands when it is set already; `None` when the app keeps no push
    /// setting.
    pub async fn reregister_push(
        &self,
        relay: Arc<WalletPushRelay>,
    ) -> Result<Option<WalletPushRegistration>, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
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
    /// device registers with the relay again under it (Dispatch spec 9 step 1; Dispatch wire
    /// 8.1, 8.3). Refused as `client_not_now` without a registration at the current service.
    pub async fn rotate_push_key(
        &self,
        relay: Arc<WalletPushRelay>,
    ) -> Result<WalletPushRegistration, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.app_mut().rotate_push_key(&relay.relay).await?.into()) })
        })
        .await
    }

    /// Remove this device's push registration at the app's current service and the push
    /// setting the app keeps (Dispatch spec 9 step 3; Dispatch wire 8.1). Without a setting
    /// this changes nothing. The next receive reports `PushRemoved` when a registration was
    /// removed, and `reregister_push` then answers `None`.
    pub async fn unregister_push(&self) -> Result<(), WalletError> {
        self.with_wallet(|app| Box::pin(async move { Ok(app.app_mut().unregister_push().await?) }))
            .await
    }
}
