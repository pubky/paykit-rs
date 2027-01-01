//! The host's reads of Homeservers.

use js_sys::Uint8Array;
use paykit_browser::timer::JsTimer;
use pubky_dispatch_client::app::HomeserverReader;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::ops::MAX_OP_BYTES;
use wasm_bindgen::{JsCast, JsValue};

use super::{has_code, Callback, Given};
use crate::error::WalletError;
use crate::input::pubky_id_text;
use crate::runtime::{within, HOST_CALL_LIMIT_MS};

/// The largest file taken, in bytes. The largest one the wallet reads is an app record, which also
/// has to fit into one signed operation (Dispatch wire 6.1). An `identity.json` is at most 256 KiB
/// (Dispatch wire 7.1).
pub(super) const MAX_FILE_BYTES: u64 = MAX_OP_BYTES as u64;

/// The host's reader of public Homeserver files, an object with
/// `get(identity, path, limitMs)`.
///
/// `identity` is a Pubky ID. The answer is a `Uint8Array`, or `null` only for a file that is
/// confirmed absent: everything else, `undefined` included, is a failed read. So is an error the
/// host throws, whose `code` may be `"Refused"` for an HTTP 403, `"Timeout"` or `"TooLarge"`. The
/// host ends its request after `limitMs`, 10,000 at most; the wallet waits no longer.
///
/// A file is at most 524,288 bytes (512 KiB). Whoever owns the Homeserver decides what it sends, so
/// the host stops a download past that size and throws `"TooLarge"`. The wallet refuses a larger
/// file the same way, before it copies any of it.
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
            // WebAssembly memory never shrinks, and running out of it ends the wallet.
            Ok(bytes) if u64::from(bytes.length()) > MAX_FILE_BYTES => {
                Err(TransportError::TooLarge(MAX_FILE_BYTES))
            }
            Ok(bytes) => Ok(Some(bytes.to_vec())),
            Err(_) => Err(TransportError::Other(
                "no file from the Homeserver read".into(),
            )),
        },
        Err(thrown) if has_code(&thrown, "Timeout") => Err(TransportError::Timeout),
        Err(thrown) if has_code(&thrown, "TooLarge") => {
            Err(TransportError::TooLarge(MAX_FILE_BYTES))
        }
        Err(thrown) if has_code(&thrown, "Refused") => Err(TransportError::Refused(
            "the Homeserver refused access".into(),
        )),
        Err(_) => Err(TransportError::Connect(
            "the Homeserver can't be read".into(),
        )),
    }
}
