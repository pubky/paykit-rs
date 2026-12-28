//! Push registration of the app at its current service, through the reference push relay
//! (Dispatch spec 9; Dispatch wire 8.1, 8.3).
//!
//! The Dispatch client checks the relay origin, the relay URL and the device token. It
//! checks the URL's host against the relay origin, and the token's length and characters,
//! only once the service has started the registration. A start for another relay URL, or a
//! rotation, has by then replaced the registration in place. So the bindings make those
//! checks, by the client's own rules, before anything is sent, wherever they can see the
//! inputs: not for a registration that isn't set yet, whose saved inputs the client keeps
//! to itself. These bindings register through the reference relay's `POST /v1/register` only;
//! they bind no host-implemented relay, no read of the registration, and no sharing of
//! handles between the app's devices.

use crate::{NativeWallet, WalletError};
use pubky_dispatch_client::app::{self, HttpPushRelay, PushRegistration, MAX_DEVICE_TOKEN_BYTES};
use pubky_dispatch_core::net::{check_url, UrlUse};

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

/// The vendor's push relay, reached at its `https://` origin through the calling wallet's
/// transport. The host makes this value itself and passes it to the push calls.
#[derive(uniffi::Record)]
pub struct WalletPushRelay {
    /// The relay's origin: an `https://<host>` origin on port 443 with no path, query,
    /// fragment or user info. The device token and push key go only to that origin.
    pub origin: String,
    /// The push platform the device registers for.
    pub platform: PushPlatform,
}

/// The relay to pass to the Dispatch client, with its origin's host.
struct CheckedRelay {
    relay: HttpPushRelay,
    host: String,
}

impl NativeWallet {
    /// The relay at `relay`'s origin, sending through this wallet's transport. Fails with
    /// `InvalidInput` (`push relay origin`), before any call, for an origin that isn't a
    /// valid one.
    fn http_push_relay(&self, relay: WalletPushRelay) -> Result<CheckedRelay, WalletError> {
        // The check `HttpPushRelay::new` makes, kept here for the origin's host.
        let origin = check_url(
            &relay.origin,
            &UrlUse::DispatchOrigin {
                extra_ports: Vec::new(),
            },
        )
        .map_err(|_| WalletError::invalid("push relay origin"))?;
        let http = HttpPushRelay::new(&relay.origin, relay.platform.into(), self.transport.clone())
            .map_err(|_| WalletError::invalid("push relay origin"))?;
        Ok(CheckedRelay {
            relay: http,
            host: origin.host,
        })
    }
}

/// Whether a rotation was refused because the app keeps no push key to replace, before
/// anything was sent. The Dispatch client says so in the text of its `NotNow` only, which it
/// gives for its waits too: a text this doesn't know stays one of those.
fn no_push_key(error: &app::AppError) -> bool {
    matches!(
        error,
        app::AppError::Refused(app::Refusal::NotNow(why))
            if why == "no push registration at this service" || why == "no push key to replace"
    )
}

/// Refuses, as `field`, a relay URL the relay at `host` would refuse: one that isn't `https`
/// on port 443 without user info (Dispatch wire 8.1), or that names another host than the
/// relay origin's, as `HttpPushRelay` refuses it. The relay refuses it only after the service
/// has started the registration.
fn check_relay_url(host: &str, relay_url: &str, field: &str) -> Result<(), WalletError> {
    let url = check_url(relay_url, &UrlUse::Relay).map_err(|_| WalletError::invalid(field))?;
    if url.host != host {
        return Err(WalletError::invalid(field));
    }
    Ok(())
}

/// Refuses a device token the Dispatch client's relay refuses for every platform: empty, over
/// [`MAX_DEVICE_TOKEN_BYTES`] bytes, or holding ASCII whitespace or a Unicode control
/// character. A relay may refuse other tokens too, such as by platform.
fn check_device_token(device_token: &str) -> Result<(), WalletError> {
    if device_token.is_empty()
        || device_token.len() > MAX_DEVICE_TOKEN_BYTES
        || device_token.chars().any(char::is_control)
        || device_token.bytes().any(|b| b.is_ascii_whitespace())
    {
        return Err(WalletError::invalid("device_token"));
    }
    Ok(())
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
    /// When a first read is owed, after a restore or with feed continuity unverified, the
    /// call makes it before it writes, as Paykit's own outgoing calls do, and the next
    /// receive reports what that read found (Dispatch spec 8.3, 12.4). When that read fails,
    /// the call fails as the read does, and while it can't settle yet, the call is refused
    /// with `client_not_now`; either way it registers nothing.
    ///
    /// The push calls are also refused with `client_not_now` when the registration at the
    /// service kept changing through each of its four starts, such as when another device
    /// of the same App ID registers or a rotation runs at the same time. The same push call
    /// made again may pass.
    ///
    /// The relay's requests go through this wallet's own transport. Fails, before any call
    /// and with the registration in place left as it is, with `InvalidInput` naming
    /// `push relay origin` for an origin that isn't a valid one, `relay_url` for a relay URL
    /// that isn't `https` on port 443 or names another host than the origin, and
    /// `device_token` for a token that is empty, over 4096 bytes, or holds ASCII whitespace
    /// or a Unicode control character. These are the Dispatch client's own checks: the relay
    /// may refuse other tokens, such as by platform, and that refusal still comes as
    /// `push_relay_refused` after the start.
    pub async fn register_push(
        &self,
        relay: WalletPushRelay,
        relay_url: String,
        device_token: String,
    ) -> Result<WalletPushRegistration, WalletError> {
        let checked = self.http_push_relay(relay)?;
        check_relay_url(&checked.host, &relay_url, "relay_url")?;
        check_device_token(&device_token)?;
        let relay = checked.relay;
        self.with_wallet(move |app| {
            Box::pin(async move {
                app.read_first_after_restore().await?;
                Ok(app
                    .app_mut()
                    .register_push(&relay, &relay_url, &device_token)
                    .await?
                    .into())
            })
        })
        .await
    }

    /// Register again with the relay URL and device token the app keeps, when its
    /// registration isn't set at its current service: after a provider change, or a
    /// registration a failure left half done. The registration as it stands when it is set
    /// already; `None` when the app keeps no push setting. When a first read is owed, the
    /// call makes it first, as `register_push` does. Refused as `client_not_now`
    /// when the registration kept changing, as for `register_push`. Fails with
    /// `InvalidInput` (`push relay origin`), before any call, for an origin that isn't a
    /// valid one, as for `register_push`. The saved relay URL and device token it repeats
    /// aren't checked here, since the Dispatch client keeps them to itself: a relay origin on
    /// another host than the saved relay URL is refused only after the start, as
    /// `push_relay_refused`.
    pub async fn reregister_push(
        &self,
        relay: WalletPushRelay,
    ) -> Result<Option<WalletPushRegistration>, WalletError> {
        let relay = self.http_push_relay(relay)?.relay;
        self.with_wallet(move |app| {
            Box::pin(async move {
                app.read_first_after_restore().await?;
                Ok(app.app_mut().reregister_push(&relay).await?.map(Into::into))
            })
        })
        .await
    }

    /// Rotate the push key: the service mints a new one in place of the current, and the
    /// device registers with the relay again under it (Dispatch spec 9 step 1). Refused as
    /// `push_not_registered`, with nothing sent, when the app keeps no push key at the current
    /// service: call `register_push`, which also finishes a registration interrupted before it
    /// got one. One interrupted later, such as by `push_relay_quota_exceeded`, is rotated.
    /// Refused as `client_not_now` when the registration kept changing, as for
    /// `register_push`. After a
    /// `push_relay_refused` the old push key may no longer be active and the saved setting holds
    /// the refused inputs: call `register_push` again with correct ones. When a first read is
    /// owed, the call makes it first, as `register_push` does. Fails with `InvalidInput` (`push
    /// relay origin`), before any call, for an origin that isn't a valid one, as for
    /// `register_push`, and, with the registration left as it is, for an origin on another host
    /// than the relay URL of a registration that is set. One that isn't set yet, after an
    /// interrupted registration, isn't checked: the Dispatch client keeps its relay URL to
    /// itself until then.
    pub async fn rotate_push_key(
        &self,
        relay: WalletPushRelay,
    ) -> Result<WalletPushRegistration, WalletError> {
        let CheckedRelay { relay, host } = self.http_push_relay(relay)?;
        self.with_wallet(move |app| {
            Box::pin(async move {
                app.read_first_after_restore().await?;
                // The rotation sends the saved relay URL to this relay: one on another host
                // would be refused only after the new key replaced the working one.
                if let Some(current) = app.app().push_registration().await? {
                    check_relay_url(&host, &current.relay_url, "push relay origin")?;
                }
                match app.app_mut().rotate_push_key(&relay).await {
                    Ok(rotated) => Ok(rotated.into()),
                    Err(error) if no_push_key(&error) => Err(crate::error::not_now_as(
                        error.into(),
                        crate::error::PUSH_NOT_REGISTERED,
                    )),
                    Err(error) => Err(error.into()),
                }
            })
        })
        .await
    }

    /// Remove this device's push registration at the app's current service and the push
    /// setting the app keeps (Dispatch spec 9 step 3). Without a setting this changes nothing.
    /// The next receive reports `PushRemoved` when a registration was removed, and
    /// `reregister_push` then answers `None`. When a first read is owed, the call makes it
    /// first, as `register_push` does. Refused as `paused` when another copy of the app took
    /// over: the registration is that copy's, and stays (Dispatch spec 3.6, 9).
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
