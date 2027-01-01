//! The host's reads of Homeservers.

use js_sys::Uint8Array;
use paykit_browser::timer::JsTimer;
use pubky_dispatch_client::app::HomeserverReader;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::transport::BoxFuture;
use wasm_bindgen::{JsCast, JsValue};

use super::{has_code, Callback, Given};
use crate::error::WalletError;
use crate::input::pubky_id_text;
use crate::runtime::{within, HOST_CALL_LIMIT_MS};

/// The host's reader of public Homeserver files, an object with
/// `get(identity, path, limitMs)`.
///
/// `identity` is a Pubky ID. The answer is a `Uint8Array`, or `null` only for a file that is
/// confirmed absent: everything else, `undefined` included, is a failed read. So is an error the
/// host throws, whose `code` may be `"Refused"` for an HTTP 403 or `"Timeout"`. The host ends its
/// request after `limitMs`, 10,000 at most; the wallet waits no longer.
pub struct JsHomeserver {
    get: Callback,
}

impl JsHomeserver {
    /// The reader `homeserver`.
    ///
    /// # Errors
    ///
    /// [`WalletError::InvalidInput`] without a function `get`.
    pub fn new(homeserver: &JsValue) -> Result<Self, WalletError> {
        Ok(Self {
            get: Callback::of(homeserver, "get")?,
        })
    }
}

impl HomeserverReader for JsHomeserver {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        let limit_ms = limit_ms.map_or(HOST_CALL_LIMIT_MS, |ms| ms.min(HOST_CALL_LIMIT_MS));
        let arguments = vec![
            pubky_id_text(&identity).into(),
            path.into(),
            (limit_ms as f64).into(),
        ];
        let call = self.get.call_async(arguments, file);
        Box::pin(async move {
            within(&JsTimer, limit_ms, call)
                .await
                .unwrap_or(Err(TransportError::Timeout))
        })
    }
}

/// The file a read gave.
fn file(given: Given) -> Result<Option<Vec<u8>>, TransportError> {
    match given {
        Ok(absent) if absent.is_null() => Ok(None),
        Ok(bytes) => match bytes.dyn_into::<Uint8Array>() {
            Ok(bytes) => Ok(Some(bytes.to_vec())),
            Err(_) => Err(TransportError::Other(
                "no file from the Homeserver read".into(),
            )),
        },
        Err(thrown) if has_code(&thrown, "Timeout") => Err(TransportError::Timeout),
        Err(thrown) if has_code(&thrown, "Refused") => Err(TransportError::Refused(
            "the Homeserver refused access".into(),
        )),
        Err(_) => Err(TransportError::Connect(
            "the Homeserver can't be read".into(),
        )),
    }
}
