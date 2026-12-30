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
//!
//! Each call goes in turns of one step at the service, at most one write and right before it any
//! look at the app's own entry that it needs ([`app::App::push_turn`]), and the relay is asked in
//! none of them: the wallet takes its other calls in between, and a payment waits for no relay.
//! Only the first read that a restore owes is made whole in the first turn.

use crate::{runtime, wallet::Command, NativeWallet, WalletError};
use pubky_dispatch_client::app::{
    self, HttpPushRelay, PushCall, PushRegistration, PushTurn, MAX_DEVICE_TOKEN_BYTES,
};
use pubky_dispatch_core::net::{check_url, UrlUse};
use std::{
    future::{poll_fn, Future},
    sync::Arc,
    task::Poll,
};
use tokio::sync::{Mutex, OwnedMutexGuard};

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

/// The relay to pass to the Dispatch client, with its origin's host and the platform.
struct CheckedRelay {
    relay: HttpPushRelay,
    host: String,
    platform: app::PushPlatform,
}

/// Held by the push call that makes turns: one at a time, except while the relay is asked.
pub(crate) type PushTurns = Arc<Mutex<PushIntent>>;

/// What the push call that began last wants. The push setting the Dispatch client keeps doesn't
/// name the platform, and changes only with an answer from the service.
#[derive(Default)]
pub(crate) struct PushIntent {
    /// A registration for this platform, or none after a removal.
    platform: Option<app::PushPlatform>,
    /// How often that changed. A registration that waited for the relay sees by it that a later
    /// call wanted something else, also when one after that wants the same as it again.
    changes: u64,
}

impl PushIntent {
    /// Note what a call that begins wants. Returns the changes until then, its own among them.
    fn begin(&mut self, platform: Option<app::PushPlatform>) -> u64 {
        if self.platform != platform {
            self.platform = platform;
            self.changes += 1;
        }
        self.changes
    }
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
        let platform = relay.platform.into();
        let http = HttpPushRelay::new(&relay.origin, platform, self.transport.clone())
            .map_err(|_| WalletError::invalid("push relay origin"))?;
        Ok(CheckedRelay {
            relay: http,
            host: origin.host,
            platform,
        })
    }

    /// Make the next turn of a push call, after the first read if one is owed. None begins once
    /// the wallet closes. `rotates_at` is the relay host that a rotation is for.
    async fn push_turn(
        &self,
        call: PushCall,
        rotates_at: Option<String>,
    ) -> Result<PushTurn, WalletError> {
        let closing = self.closing.subscribe();
        self.turn(Command::Run, move |app| {
            Box::pin(async move {
                if *closing.borrow() {
                    return Err(WalletError::Closed);
                }
                app.read_first_after_restore().await?;
                // The rotation sends the saved relay URL to this relay: one on another host
                // would be refused only after the new key replaced the working one.
                if let Some(host) = rotates_at {
                    if let Some(current) = app.app().push_registration().await? {
                        check_relay_url(&host, &current.relay_url, "push relay origin")?;
                    }
                }
                app.app_mut().push_turn(call).await.map_err(|error| {
                    if no_push_key(&error) {
                        crate::error::not_now_as(error.into(), crate::error::PUSH_NOT_REGISTERED)
                    } else {
                        error.into()
                    }
                })
            })
        })
        .await
    }

    /// Make the turns of `call`, a registration at `relay`, until it is done or the wallet
    /// closes. A host that stops waiting ends it after the turn under way.
    ///
    /// One push call at a time makes turns, in the order the host made the calls, so that the
    /// service gets their requests in that order. The relay's request changes nothing at the
    /// service: another push call goes ahead of it, and what the wallet keeps afterwards decides
    /// whether this one goes on ([`app::App::push_turn`]). It doesn't once a removal began, or a
    /// registration for another platform or APNs gateway, whatever becomes of that call: the
    /// service may have done it although its answer was lost.
    async fn register_in_turns(
        self: Arc<Self>,
        CheckedRelay {
            relay, platform, ..
        }: CheckedRelay,
        mut call: PushCall,
        mut rotates_at: Option<String>,
    ) -> Result<Option<PushRegistration>, WalletError> {
        let place = place_in_line(self.push_turns.clone()).await;
        runtime::run_while_waited(move || async move {
            let turns = async {
                let mut turns = place.await;
                let begun = turns.begin(Some(platform));
                loop {
                    call = match self.push_turn(call, rotates_at.take()).await? {
                        PushTurn::Next(call) => call,
                        PushTurn::Relay(ask) => {
                            drop(turns);
                            let call = ask.ask(&relay).await?;
                            turns = self.push_turns.clone().lock_owned().await;
                            if turns.changes != begun {
                                let why = "a later push call wanted something else";
                                return Err(app::AppError::Refused(app::Refusal::NotNow(
                                    why.into(),
                                ))
                                .into());
                            }
                            call
                        }
                        PushTurn::Done(registration) => return Ok(registration),
                    };
                }
            };
            self.until_closed(turns).await
        })
        .await
    }
}

/// A place in line for `turns`, behind those taken before. It is taken when this ends, so a call
/// gets it before it goes on in a task of its own: tasks start in no certain order, and the later
/// of two calls has to stand.
async fn place_in_line<T: Send + 'static>(
    turns: Arc<Mutex<T>>,
) -> impl Future<Output = OwnedMutexGuard<T>> + Send {
    let mut place = Box::pin(turns.lock_owned());
    // The lock is fair: the first poll takes the place.
    let first = poll_fn(|context| Poll::Ready(place.as_mut().poll(context))).await;
    async move {
        match first {
            Poll::Ready(turns) => turns,
            Poll::Pending => place.await,
        }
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
    /// keeps the push key; another relay URL replaces the registration. The next receive reports
    /// `PushRegistered`.
    ///
    /// Each step is saved as it completes. If a push call was interrupted or the relay failed, and
    /// the user still wants alerts, call `register_push` with the current device token. It
    /// finishes a registration and a rotation alike. If the user turned alerts off, call
    /// `unregister_push` until it succeeds, whichever call was interrupted.
    ///
    /// The relay is asked only after the service has started the registration, so after a
    /// `push_relay_refused` the previous registration may no longer be active and the saved
    /// setting holds the refused inputs: if the user still wants alerts, call this again with
    /// correct ones (`reregister_push` would repeat the refused ones). The wallet's transport refuses a relay host with an
    /// address that isn't public, which can depend on the current network, such as a captive
    /// portal or filtering DNS: the same inputs may pass on another network. After
    /// `push_relay_quota_exceeded`, call `rotate_push_key`: registering again at the same relay
    /// URL keeps the push key.
    ///
    /// When a first read is owed, after a restore or with feed continuity unverified, the
    /// call makes it before it writes, as Paykit's own outgoing calls do, and the next
    /// receive reports what that read found (Dispatch spec 8.3, 12.4). When that read fails,
    /// the call fails as the read does, and while it can't settle yet, the call is refused
    /// with `client_not_now`; either way it registers nothing.
    ///
    /// The push calls are also refused with `client_not_now` when the registration at the
    /// service kept changing through each of its four starts, such as when another device
    /// of the same App ID registers or a rotation runs at the same time. Go on later, as after
    /// an interrupted call.
    ///
    /// The wallet's other calls go on while the call waits for the relay, and between its steps
    /// at the service. `unregister_push`, or a registration made in that time, stands: this call
    /// then changes nothing any more. It is refused with `client_not_now`, unless the other one
    /// registered the same relay URL and device token already, for the same platform and APNs
    /// gateway, or fails as the relay does. A removal, or a registration for another platform or
    /// APNs gateway, stands also when it fails itself: make that one again. Don't make this call
    /// again by itself: the user may have turned pushes off. It ends with `Closed` when the wallet
    /// does, and once its wait is dropped, after the step under way: a cancelled Kotlin coroutine
    /// drops it, a cancelled Swift task doesn't.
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
        self: Arc<Self>,
        relay: WalletPushRelay,
        relay_url: String,
        device_token: String,
    ) -> Result<WalletPushRegistration, WalletError> {
        let checked = self.http_push_relay(relay)?;
        check_relay_url(&checked.host, &relay_url, "relay_url")?;
        check_device_token(&device_token)?;
        let call = PushCall::register(&relay_url, &device_token);
        let registration = self.register_in_turns(checked, call, None).await?;
        registration.map(Into::into).ok_or(WalletError::Closed)
    }

    /// Register again with the relay URL and device token the app keeps, when its
    /// registration isn't set at its current service, such as after a provider change. The
    /// registration as it stands when it is set already; `None` when the app keeps no push
    /// setting. For a new device token, if the user still wants alerts, call `register_push`,
    /// whose text also says how to go on after an interrupted push call: the setting kept here
    /// may be an earlier one. When a first read is owed, the call makes it first, as
    /// `register_push` does. Refused as `client_not_now` when the registration kept changing, or
    /// another push call came ahead of it, as for `register_push`. Fails with
    /// `InvalidInput` (`push relay origin`), before any call, for an origin that isn't a
    /// valid one, as for `register_push`. The saved relay URL and device token it repeats
    /// aren't checked here, since the Dispatch client keeps them to itself: a relay origin on
    /// another host than the saved relay URL is refused only after the start, as
    /// `push_relay_refused`.
    pub async fn reregister_push(
        self: Arc<Self>,
        relay: WalletPushRelay,
    ) -> Result<Option<WalletPushRegistration>, WalletError> {
        let relay = self.http_push_relay(relay)?;
        let registration = self.register_in_turns(relay, PushCall::reregister(), None);
        Ok(registration.await?.map(Into::into))
    }

    /// Rotate the push key: the service mints a new one in place of the current, and the
    /// device registers with the relay again under it (Dispatch spec 9 step 1). Each call
    /// replaces the key, so don't repeat an interrupted one: `register_push` says how to go on.
    /// One that had changed nothing yet leaves the key as it was. Refused as
    /// `push_not_registered`, with nothing sent, when the app keeps no push key at the current
    /// service: if the user still wants alerts, call `register_push`, which also finishes a
    /// registration interrupted before it got one. One that ended later, such as with `push_relay_quota_exceeded`, is rotated.
    /// Refused as `client_not_now` when the registration kept changing, or another push call
    /// came ahead of it, as for `register_push`. After a `push_relay_refused` the old push key
    /// may no longer be active and the saved setting holds the refused inputs: if the user still
    /// wants alerts, call `register_push` with correct ones. When a first read is owed, the call makes it
    /// first, as `register_push` does. Fails with `InvalidInput` (`push relay origin`), before
    /// any call, for an origin that isn't a valid one, as for `register_push`, and, with the
    /// registration left as it is, for an origin on another host than the relay URL of a
    /// registration that is set. One that isn't set yet, after an interrupted registration,
    /// isn't checked: the Dispatch client keeps its relay URL to itself until then.
    pub async fn rotate_push_key(
        self: Arc<Self>,
        relay: WalletPushRelay,
    ) -> Result<WalletPushRegistration, WalletError> {
        let relay = self.http_push_relay(relay)?;
        let host = Some(relay.host.clone());
        let registration = self.register_in_turns(relay, PushCall::rotate(), host);
        registration
            .await?
            .map(Into::into)
            .ok_or(WalletError::Closed)
    }

    /// Remove this device's push registration at the app's current service and the push
    /// setting the app keeps (Dispatch spec 9 step 3). Without a setting this changes nothing.
    /// The next receive reports `PushRemoved` when a registration was removed, and
    /// `reregister_push` then answers `None`. When a first read is owed, the call makes it
    /// first, as `register_push` does. Refused as `paused` when another copy of the app took
    /// over: the registration is that copy's, and stays (Dispatch spec 3.6, 9).
    ///
    /// It doesn't wait for the relay's answer to a registration under way, which then changes
    /// nothing any more. It goes on when the host stops waiting, and ends with `Closed` when the
    /// wallet does: call it again after the next start then. Of two push calls the later one
    /// stands, also when it is made before the earlier one answers.
    pub async fn unregister_push(self: Arc<Self>) -> Result<(), WalletError> {
        let place = place_in_line(self.push_turns.clone()).await;
        // It goes on when the host stops waiting: nothing would finish it.
        runtime::run(move || async move {
            let turns = async {
                let mut turns = place.await;
                turns.begin(None);
                let mut call = PushCall::unregister();
                while let PushTurn::Next(next) = self.push_turn(call, None).await? {
                    call = next;
                }
                Ok(())
            };
            self.until_closed(turns).await
        })
        .await
    }
}
