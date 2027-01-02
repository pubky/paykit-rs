//! Enrolling an app and opening its wallet ([`crate::enrollment`]).
//!
//! Each function takes `host`, an object with what the host chose:
//!
//! - `storeName`, 1 to 64 ASCII letters, digits, `-` or `_`. The browser keeps it readable, so it
//!   never contains the identity, the App ID or anything derived from them;
//! - `wrappingKey`, `"origin"` or the host's own `CryptoKey` ([`wrapping_key`]);
//! - and for a wallet `homeserver`, its reader ([`JsHomeserver`]), `paymentMethod`
//!   ([`host_rail`]) and `extraPorts`, an array of the ports other than 443 a Dispatch may use,
//!   left out or `null` for none.
//!
//! Each opens the store for itself, and releases it at its end or as its wallet closes. So while a
//! wallet of the store is open, here or in another tab, each fails with `Storage` and the code
//! `in_use` after about ten seconds.
//!
//! No argument and no answer holds a secret of the identity.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use js_sys::Promise;
use paykit_sdk::{AppEnv, AppScopes, Paykit};
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_core::records::AuthRequest;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::JsValue;
use zeroize::Zeroizing;

use super::wallet::JsWallet;
use super::{argument, entries, json, member, nothing, plain, promise};
use crate::driver::Driver;
use crate::enrollment::Enrollment;
use crate::error::WalletError;
use crate::host::{
    app_env, config, host_rail, open_store, optional, required, wrapping_key, JsHomeserver,
    WorkerRuntime,
};
use crate::input;
use crate::method::HostRail;
use crate::own_dispatch::OwnDispatch;
use crate::refusals::Refusals;
use crate::views::enrollment::{EnrollmentInfoView, EnrollmentRequestView};

/// What a call runs on, read from `host` and ready once the store is open.
pub(super) type Opening<T> =
    Result<Pin<Box<dyn Future<Output = Result<T, WalletError>>>>, WalletError>;

/// What a wallet runs on.
pub(super) struct WalletHost {
    pub(super) store: Arc<dyn StateStore>,
    pub(super) env: AppEnv,
    pub(super) rail: Arc<HostRail>,
    /// The transport of `env`.
    pub(super) own_dispatch: Arc<OwnDispatch>,
}

/// Make the app's keys, or find those of an enrollment already begun. Resolves with
/// `{ appId, capabilities }`: the sign-in link carries the capabilities, with any further path the
/// app needs after them, joined by `,`.
///
/// `reference` is the base64url of 16 random bytes, which the host stores before this call. The
/// same one goes on with the same app after a restart. `scopes` names what to ask the signer for,
/// such as `{ pay: true, manageContacts: true }` ([`input::scopes`]), the same here and in
/// `prepareEnrollment`.
#[wasm_bindgen(js_name = beginEnrollment)]
pub fn begin_enrollment(host: &JsValue, reference: &JsValue, scopes: &JsValue) -> Promise {
    begin(store_of(host), reference, scopes)
}

fn begin(store: Opening<Arc<dyn StateStore>>, reference: &JsValue, scopes: &JsValue) -> Promise {
    let read = || Ok((store?, reference_of(reference)?, scopes_of(scopes)?));
    let call = read().map(|(store, reference, scopes)| async move {
        Enrollment::new(store.await?).begin(reference, scopes).await
    });
    promise(call, Arc::default(), plain(EnrollmentInfoView::from))
}

/// Sign the app's request for `scopes`, bound to the user's sign-in. Resolves with
/// `{ appId, requestHash, signedRequest }`. The same arguments give the same request.
///
/// `authRequest` is the sign-in's: its `clientId`, its `clientKey` and its `secret`, each of the
/// last two the base64url of 32 bytes, and its `capabilities`, which hold those of
/// `beginEnrollment`.
#[wasm_bindgen(js_name = prepareEnrollment)]
pub fn prepare_enrollment(
    host: &JsValue,
    reference: &JsValue,
    auth_request: &JsValue,
    scopes: &JsValue,
) -> Promise {
    prepare(store_of(host), reference, auth_request, scopes)
}

fn prepare(
    store: Opening<Arc<dyn StateStore>>,
    reference: &JsValue,
    auth_request: &JsValue,
    scopes: &JsValue,
) -> Promise {
    let read = || {
        Ok((
            store?,
            reference_of(reference)?,
            auth_request_of(auth_request)?,
            scopes_of(scopes)?,
        ))
    };
    let call = read().map(|(store, reference, auth, scopes)| async move {
        let enrollment = Enrollment::new(store.await?);
        enrollment.prepare(reference, auth, scopes).await
    });
    promise(call, Arc::default(), plain(EnrollmentRequestView::from))
}

/// Verify the signer's approval and keep it. Resolves with `undefined`.
///
/// `identity` is the Pubky ID the host verified at the sign-in, and `claim` the base64url of the
/// claim's decrypted bytes, as the signer sent them. The same two again are fine.
#[wasm_bindgen(js_name = acceptApproval)]
pub fn accept_approval(
    host: &JsValue,
    reference: &JsValue,
    identity: &JsValue,
    claim: &JsValue,
) -> Promise {
    accept(store_of(host), reference, identity, claim)
}

fn accept(
    store: Opening<Arc<dyn StateStore>>,
    reference: &JsValue,
    identity: &JsValue,
    claim: &JsValue,
) -> Promise {
    let read = || {
        Ok((
            store?,
            reference_of(reference)?,
            input::pubky_id(&argument(identity, "identity")?, "identity")?,
            input::bytes(&argument(claim, "claim")?, "claim")?,
        ))
    };
    let call = read().map(|(store, reference, identity, claim)| async move {
        let enrollment = Enrollment::new(store.await?);
        enrollment.accept_approval(reference, identity, claim).await
    });
    promise(call, Arc::default(), nothing)
}

/// Open the approved app, which joins if it hasn't yet. Resolves with its [`Wallet`](JsWallet).
/// Repeat it with the same reference after a failure or a restart.
#[wasm_bindgen(js_name = completeEnrollment)]
pub fn complete_enrollment(host: &JsValue, reference: &JsValue) -> Promise {
    complete(wallet_host_of(host), reference)
}

fn complete(host: Opening<WalletHost>, reference: &JsValue) -> Promise {
    let read = || Ok((host?, reference_of(reference)?));
    let call = read().map(|(host, reference)| async move {
        let WalletHost {
            store,
            env,
            rail,
            own_dispatch,
        } = host.await?;
        let enrollment = Enrollment::new(store);
        let method = Arc::clone(&rail) as Arc<_>;
        let app = enrollment.complete(reference, env, config(), method, Arc::new(WorkerRuntime));
        Ok(Driver::start(Box::pin(app).await?, rail, own_dispatch))
    });
    promise(call, Arc::default(), opened)
}

/// Open the wallet of an app that joined, by its App ID. Resolves with its [`Wallet`](JsWallet).
#[wasm_bindgen(js_name = openWallet)]
pub fn open_wallet(host: &JsValue, app_id: &JsValue) -> Promise {
    open(wallet_host_of(host), app_id)
}

pub(super) fn open(host: Opening<WalletHost>, app_id: &JsValue) -> Promise {
    let read = || {
        let app_id = argument(app_id, "appId")?;
        Ok((host?, input::fixed_bytes(&app_id, "appId")?))
    };
    let call = read().map(|(host, app_id)| async move {
        let WalletHost {
            env,
            rail,
            own_dispatch,
            ..
        } = host.await?;
        let method = Arc::clone(&rail) as Arc<_>;
        let app = Paykit::load(env, config(), app_id, method, Arc::new(WorkerRuntime));
        Ok(Driver::start(Box::pin(app).await?, rail, own_dispatch))
    });
    promise(call, Arc::default(), opened)
}

fn opened(driver: Driver, _: &mut Refusals) -> Result<JsValue, JsValue> {
    Ok(JsWallet::new(driver).into())
}

fn store_of(host: &JsValue) -> Opening<Arc<dyn StateStore>> {
    let name = member(host, "storeName")?;
    let wrapping = wrapping_key(&required(host, "wrappingKey")?)?;
    Ok(Box::pin(async move { open_store(&name, wrapping).await }))
}

fn wallet_host_of(host: &JsValue) -> Opening<WalletHost> {
    wallet_host(store_of(host), host)
}

/// What a wallet of `host` runs on, with the store that `store` opens.
fn wallet_host(store: Opening<Arc<dyn StateStore>>, host: &JsValue) -> Opening<WalletHost> {
    let store = store?;
    let homeserver = JsHomeserver::new(&required(host, "homeserver")?)?;
    let rail = Arc::new(host_rail(&required(host, "paymentMethod")?)?);
    let field = "extraPorts";
    let extra_ports = match optional(host, field) {
        Some(ports) => entries(&ports, field, |port| {
            input::port(port.as_f64().unwrap_or(f64::NAN), field)
        })?,
        None => Vec::new(),
    };
    Ok(Box::pin(async move {
        let store = store.await?;
        let mut env = app_env(Arc::clone(&store), homeserver, extra_ports);
        let own_dispatch = OwnDispatch::before(&mut env);
        Ok(WalletHost {
            store,
            env,
            rail,
            own_dispatch,
        })
    }))
}

fn reference_of(reference: &JsValue) -> Result<[u8; 16], WalletError> {
    input::fixed_bytes(&argument(reference, "reference")?, "reference")
}

fn scopes_of(scopes: &JsValue) -> Result<AppScopes, WalletError> {
    input::scopes(&json(scopes))
}

/// Its secret is wiped here as it is dropped. The page's own text of it stays with the page.
fn auth_request_of(given: &JsValue) -> Result<AuthRequest, WalletError> {
    let field = "secret";
    let secret = Zeroizing::new(member(given, field)?);
    // `fixed_bytes` would free the decoded bytes without wiping them.
    let secret = Zeroizing::new(input::bytes(&secret, field)?);
    Ok(AuthRequest {
        client_id: member(given, "clientId")?,
        client_key: input::fixed_bytes(&member(given, "clientKey")?, "clientKey")?,
        caps: member(given, "capabilities")?,
        secret: secret
            .as_slice()
            .try_into()
            .map_err(|_| WalletError::InvalidInput { field })?,
    })
}

#[cfg(test)]
mod tests;
