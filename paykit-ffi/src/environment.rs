use crate::{
    method::SupportedEndpoint, relay::Relays, EndpointSupport, HostRail, MethodDeclaration,
    PaymentMethod, WalletConfig, WalletError, WalletStore,
};
use paykit_sdk::{PaykitConfig, PaymentEndpointIdentifier, Timer};
use pubky_dispatch_client::app::{HistoryHomeserver, HomeserverReader, HomeserverWriter};
use pubky_dispatch_client::clock::{Clock, SystemClock};

use crate::runtime::{host_call, HOST_CALL_LIMIT};
use pubky_dispatch_client::transport::{
    BoxFuture, HttpConfig, HttpTransport, Transport, TransportError,
};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, LazyLock, Mutex, Weak},
    time::Duration,
};
use tokio::time::{timeout_at, Instant};

/// Failure reading or writing a Pubky Homeserver path.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum HomeserverError {
    /// The Homeserver did not answer before the timeout.
    #[error("the homeserver timed out")]
    Timeout,
    /// The Homeserver could not be reached, or can't do this now: the session has to be opened
    /// again (HTTP 401), it got too many requests (429), or it is full (507). Paykit asks again
    /// later.
    #[error("the homeserver could not be reached")]
    Unavailable,
    /// The user's approval doesn't cover the path (HTTP 403, and only that). Asking again
    /// doesn't help, so Paykit goes on without what is there.
    #[error("the homeserver refused the operation")]
    Refused,
    /// The response exceeded the host's byte limit.
    #[error("the homeserver response exceeds the size limit")]
    TooLarge {
        /// Maximum permitted bytes.
        limit: u64,
    },
}
impl From<HomeserverError> for TransportError {
    fn from(e: HomeserverError) -> Self {
        match e {
            HomeserverError::Timeout => Self::Timeout,
            HomeserverError::Unavailable => Self::Connect("homeserver unavailable".into()),
            HomeserverError::Refused => Self::Refused("homeserver refused access".into()),
            HomeserverError::TooLarge { limit } => Self::TooLarge(limit),
        }
    }
}
/// Use the authenticated session for the given identity on every write, every deletion, and
/// every read under `/priv/` (such as `/priv/pubky-dispatch/v1/signer-backup.json` during
/// `WalletHost::approve_own_enrollment`, `WalletHost::restore_own_signer`,
/// `WalletHost::take_over_signing` and `WalletHost::start_account_again`). A read under `/pub/`
/// never depends on that session ([`WalletHomeserver::get`]). Return null only for a confirmed
/// absent file, and [`HomeserverError::Refused`] only for HTTP 403. A successful write or
/// deletion is already durable.
///
/// Paykit waits at most 10 seconds for a call and never cancels one: a call goes on after
/// Paykit stopped waiting for it, and after the wallet closed. A write or deletion of a path
/// starts only once the earlier ones of that path have ended, so answer only when the request
/// is really over: limit the request itself, never only the waiting for it. It may take longer
/// than Paykit waits, but give each one some limit: one that never ends blocks later writes of
/// its path until the app restarts.
#[uniffi::export(with_foreign)]
#[async_trait::async_trait]
pub trait WalletHomeserver: Send + Sync {
    /// Read the named path for `identity`. When the session is refused for a path under
    /// `/pub/`, read it publicly, `identity`'s own files included: a signer that removes this
    /// app usually revokes its session too, and only the identity's document then shows the
    /// removal (`app_removed`, Dispatch spec 12.2). Reads under `/priv/` must use `identity`'s
    /// authenticated session. Return null only for a confirmed absent file: a refusal is an
    /// error, [`HomeserverError::Refused`] for HTTP 403 and else
    /// [`HomeserverError::Unavailable`].
    ///
    /// End the request after `limit_ms`, 10,000 at most, and answer [`HomeserverError::Timeout`]
    /// then. A read holds one of the places in which Paykit asks other people's servers for as
    /// long as it goes on, and others may wait for it.
    async fn get(
        &self,
        identity: Vec<u8>,
        path: String,
        limit_ms: u64,
    ) -> Result<Option<Vec<u8>>, HomeserverError>;
    /// Write the file durably through the named identity's authenticated session.
    async fn put(
        &self,
        identity: Vec<u8>,
        path: String,
        bytes: Vec<u8>,
    ) -> Result<(), HomeserverError>;
    /// Remove the file through the named identity's authenticated session.
    async fn delete(&self, identity: Vec<u8>, path: String) -> Result<(), HomeserverError>;
    /// The names of all files directly in `folder`, a path that ends with `/`: the last part of
    /// each file's path, from every page of the listing, read through `identity`'s
    /// authenticated session. A folder that isn't there is an empty list. A refusal is never an
    /// empty list: the wallet would take it that no payment was ever moved (Paykit spec 6.1).
    ///
    /// After [`HomeserverError::Refused`] the wallet decides without these files, as they will
    /// never come. After [`HomeserverError::Unavailable`] it asks again later.
    async fn list(&self, identity: Vec<u8>, folder: String)
        -> Result<Vec<String>, HomeserverError>;
    /// Whether the session is at the Homeserver that `identity` names now, looked up past every
    /// cache of the Pubky client: a session goes on answering at a Homeserver the user has left.
    /// An error when it can't be told now.
    async fn session_is_current(&self, identity: Vec<u8>) -> Result<bool, HomeserverError>;
}
/// The longest a read of the app may take: as long as Paykit waits for it.
const READ_LIMIT_MS: u64 = HOST_CALL_LIMIT.as_secs() * 1_000;

struct Home(Arc<dyn WalletHomeserver>);

/// A path of one identity's Homeserver.
type File = ([u8; 32], String);

/// The turn to write `file`, shared by every `WalletHost` in this process. A write the wallet
/// stopped waiting for still runs, and one that landed after a later write or deletion of the
/// same file would undo it: each waits here for the earlier ones to end.
fn turn(file: File) -> Arc<tokio::sync::Mutex<()>> {
    type Turns = Mutex<HashMap<File, Weak<tokio::sync::Mutex<()>>>>;
    static TURNS: LazyLock<Turns> = LazyLock::new(Turns::default);
    let mut turns = TURNS.lock().unwrap_or_else(|e| e.into_inner());
    turns.retain(|_, turn| turn.strong_count() > 0);
    if let Some(turn) = turns.get(&file).and_then(Weak::upgrade) {
        return turn;
    }
    let turn = Arc::default();
    turns.insert(file, Arc::downgrade(&turn));
    turn
}

/// Write or delete `file` with `call`, waiting at most [`HOST_CALL_LIMIT`] for its turn and its
/// answer. Past it the outcome is unknown, as for any transport timeout: the call may still
/// land, or an earlier one still runs and this one was never made.
async fn write(
    file: File,
    call: impl Future<Output = Result<(), HomeserverError>> + Send + 'static,
) -> Result<(), TransportError> {
    let until = Instant::now() + HOST_CALL_LIMIT;
    let turn = timeout_at(until, turn(file).lock_owned())
        .await
        .map_err(|_| TransportError::Timeout)?;
    // A turn that comes at the deadline is still granted, and the caller is answered at once
    // with a timeout: the write must not start after that.
    if Instant::now() >= until {
        return Err(TransportError::Timeout);
    }
    let call = async move {
        let answer = call.await;
        drop(turn);
        answer
    };
    Ok(host_call(until, call)
        .await
        .ok_or(TransportError::Timeout)??)
}
/// Read with `call`, waiting at most [`HOST_CALL_LIMIT`] for its answer.
async fn read<T: Send + 'static>(
    call: impl Future<Output = Result<T, HomeserverError>> + Send + 'static,
) -> Result<T, TransportError> {
    Ok(host_call(Instant::now() + HOST_CALL_LIMIT, call)
        .await
        .ok_or(TransportError::Timeout)??)
}
impl HomeserverReader for Home {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        let home = self.0.clone();
        // The app ends its request after this. The wait stays as long as for any other call, so
        // one the app doesn't end keeps its place as long as it may go on.
        let limit_ms = limit_ms.unwrap_or(READ_LIMIT_MS).min(READ_LIMIT_MS);
        Box::pin(read(async move {
            home.get(identity.to_vec(), path, limit_ms).await
        }))
    }
}
impl HomeserverWriter for Home {
    fn put(
        &self,
        identity: [u8; 32],
        path: String,
        bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<(), TransportError>> {
        let home = self.0.clone();
        let file = (identity, path.clone());
        Box::pin(write(file, async move {
            home.put(identity.to_vec(), path, bytes).await
        }))
    }
    fn delete(
        &self,
        identity: [u8; 32],
        path: String,
    ) -> BoxFuture<'_, Result<(), TransportError>> {
        let home = self.0.clone();
        let file = (identity, path.clone());
        Box::pin(write(file, async move {
            home.delete(identity.to_vec(), path).await
        }))
    }
}
impl HistoryHomeserver for Home {
    fn list(
        &self,
        identity: [u8; 32],
        folder: String,
    ) -> BoxFuture<'_, Result<Vec<String>, TransportError>> {
        let home = self.0.clone();
        Box::pin(read(
            async move { home.list(identity.to_vec(), folder).await },
        ))
    }
    fn is_current(&self, identity: [u8; 32]) -> BoxFuture<'_, Result<bool, TransportError>> {
        let home = self.0.clone();
        Box::pin(read(async move {
            home.session_is_current(identity.to_vec()).await
        }))
    }
}
pub(crate) struct RuntimeTimer;
impl Timer for RuntimeTimer {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        Box::pin(async move { tokio::time::sleep(Duration::from_millis(ms)).await })
    }
}
/// A Paykit application's protected store, Pubky session and payment method.
#[derive(Clone, uniffi::Object)]
pub struct WalletHost {
    pub(crate) config: PaykitConfig,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) transport: Arc<dyn Transport>,
    pub(crate) home: Arc<dyn HomeserverReader>,
    pub(crate) writer: Arc<dyn HomeserverWriter>,
    pub(crate) history: Arc<dyn HistoryHomeserver>,
    pub(crate) store: Arc<dyn WalletStore>,
    pub(crate) rail: Arc<HostRail>,
    pub(crate) timer: Arc<dyn Timer>,
    pub(crate) relays: Relays,
    /// Held by the one call that uses the signer's records (`WalletHost::signer_turn`).
    pub(crate) signer_turn: Arc<tokio::sync::Mutex<()>>,
}
#[uniffi::export]
impl WalletHost {
    /// Use this protected store, Pubky session and payment method for wallet operations. The
    /// method's declaration and the endpoints it supports are given here, once: a method whose
    /// guarantees change is given to a new `WalletHost`. Omit the config for the SDK defaults
    /// (Paykit spec 3.3, 7.2, 9, Dispatch spec 4.2).
    #[uniffi::constructor(default(config = None))]
    pub fn new(
        store: Arc<dyn WalletStore>,
        homeserver: Arc<dyn WalletHomeserver>,
        method: Arc<dyn PaymentMethod>,
        declaration: MethodDeclaration,
        endpoints: Vec<EndpointSupport>,
        config: Option<WalletConfig>,
    ) -> Result<Arc<Self>, WalletError> {
        let endpoints = supported_endpoints(endpoints)?;
        let config = config
            .map(PaykitConfig::try_from)
            .transpose()?
            .unwrap_or_default();
        let transport = HttpTransport::new(HttpConfig::default())
            .map_err(|_| WalletError::invalid("HTTPS transport configuration"))?;
        let home = Arc::new(Home(homeserver));
        Ok(Arc::new(Self {
            config,
            clock: Arc::new(SystemClock),
            transport: Arc::new(transport),
            home: home.clone(),
            writer: home.clone(),
            history: home,
            store,
            rail: Arc::new(HostRail::new(method, declaration, endpoints)),
            timer: Arc::new(RuntimeTimer),
            relays: Relays::Public,
            signer_turn: Arc::default(),
        }))
    }
}
impl From<uniffi::UnexpectedUniFFICallbackError> for HomeserverError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Unavailable
    }
}

/// Validate the endpoints a host says its method pays.
pub(crate) fn supported_endpoints(
    endpoints: Vec<EndpointSupport>,
) -> Result<Vec<SupportedEndpoint>, WalletError> {
    let mut supported: Vec<SupportedEndpoint> = Vec::new();
    for e in endpoints {
        let id = PaymentEndpointIdentifier::new(&e.identifier)
            .map_err(|_| WalletError::invalid("payment endpoint identifier"))?;
        if supported.iter().any(|known| known.id == id) {
            return Err(WalletError::invalid("payment endpoint identifier"));
        }
        // Amounts carry at most 18 fractional digits (Paykit wire 1.2).
        if e.fraction_digits
            .is_some_and(|d| d as usize > paykit_lib::amount::MAX_FRACTION_DIGITS)
        {
            return Err(WalletError::invalid("fraction digits"));
        }
        supported.push(SupportedEndpoint {
            id,
            fraction_digits: e.fraction_digits,
            states_payer: e.states_payer,
        });
    }
    Ok(supported)
}
