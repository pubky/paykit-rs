//! What an app runs on in the worker.

use std::sync::Arc;

use paykit_browser::clock::JsClock;
use paykit_browser::fetch::{FetchConfig, FetchTransport};
use paykit_browser::store::{OpenError, OpfsStore, WrappingKey};
use paykit_browser::timer::JsTimer;
use paykit_sdk::{AppConfig, AppEnv, PaykitConfig};
use pubky_dispatch_client::store::{StateStore, StoreHandle};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::CryptoKey;

use super::JsHomeserver;
use crate::error::{StorageError, WalletError};
use crate::store::retry_while_in_use;

/// The wrapping key the host chose for its store: the text `"origin"` for one the origin keeps
/// ([`WrappingKey::Origin`]), or the host's own `CryptoKey` ([`WrappingKey::Host`]). There is no
/// default, as a store only opens with the choice it was made with.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] for any other value.
pub fn wrapping_key(choice: &JsValue) -> Result<WrappingKey, WalletError> {
    if choice.as_string().as_deref() == Some("origin") {
        return Ok(WrappingKey::Origin);
    }
    let key = choice.dyn_ref::<CryptoKey>();
    key.cloned()
        .map(WrappingKey::Host)
        .ok_or(WalletError::InvalidInput {
            field: "wrappingKey",
        })
}

/// Open the store `name`, and try again for about ten seconds while another tab or worker has it
/// open.
///
/// The host chooses `name`, 1 to 64 ASCII letters, digits, `-` or `_`. The browser keeps it
/// readable, so it must never contain the identity, the App ID or anything derived from them.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] for a name or a host key the store refuses, and
/// [`WalletError::Storage`]: `InUse` while the store is open elsewhere, `Corrupt` for damaged
/// files, `Unavailable` when the browser refused a storage call, and `Other` for a store this
/// build or this key can't open, or outside a dedicated worker.
pub async fn open_store(
    name: &str,
    wrapping: WrappingKey,
) -> Result<Arc<dyn StateStore>, WalletError> {
    let open = || OpfsStore::open(name, wrapping.clone());
    let store = retry_while_in_use(&JsTimer, open, |error| *error == OpenError::InUse).await;
    let store = store.map_err(|error| match error {
        OpenError::InvalidName => WalletError::InvalidInput { field: "storeName" },
        OpenError::InvalidWrappingKey => WalletError::InvalidInput {
            field: "wrappingKey",
        },
        other => WalletError::Storage {
            failure: match other {
                OpenError::InUse => StorageError::InUse,
                OpenError::Corrupt => StorageError::Corrupt,
                OpenError::Unavailable { .. } => StorageError::Unavailable,
                _ => StorageError::Other,
            },
        },
    })?;
    Ok(Arc::new(store))
}

/// What the app runs on: `store`, the browser's clock and `fetch`, and the host's reads of
/// Homeservers. It has no Homeserver writer, so the app publishes no record of its own
/// ([`config`]).
///
/// `extra_ports` are the ports other than 443 a Dispatch may use (Dispatch wire 7.1).
pub fn app_env(
    store: Arc<dyn StateStore>,
    homeserver: JsHomeserver,
    extra_ports: Vec<u16>,
) -> AppEnv {
    let mut config = FetchConfig::default();
    config.extra_ports = extra_ports;
    AppEnv {
        store: StoreHandle::inline(store),
        transport: Arc::new(FetchTransport::new(config)),
        clock: Arc::new(JsClock),
        homeserver: Arc::new(homeserver),
        homeserver_writer: None,
    }
}

/// The configuration of an app on [`app_env`]: it publishes no record.
pub fn config() -> PaykitConfig {
    PaykitConfig::default().with_app(AppConfig {
        publishes_record: false,
        ..AppConfig::default()
    })
}
