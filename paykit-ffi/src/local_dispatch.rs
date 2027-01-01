//! A wallet host for local development, on a Dispatch that runs on the developer's own machine
//! without a public name or a TLS certificate. No published build has it.

use crate::{
    EndpointSupport, MethodDeclaration, PaymentMethod, WalletConfig, WalletError, WalletHomeserver,
    WalletHost, WalletStore,
};
use pubky_dispatch_client::transport::{
    BoxFuture, FirstSend, HttpConfig, HttpTransport, Request, Response, TimeoutClass, Transport,
    TransportError,
};
use pubky_dispatch_core::records::is_origin;
use std::sync::Arc;

/// Carries the requests for one local Dispatch to its plain HTTP listener on `127.0.0.1`, and
/// refuses every other request.
///
/// The transport inside checks no origin and no address, and other people name their Dispatch in
/// an `identity.json` they control. So each way to send goes through [`Self::to_listener`],
/// which alone keeps such an origin from being connected to (Dispatch wire 7.1).
pub(crate) struct LocalDispatch {
    inner: HttpTransport,
    /// The origin the wallet knows the Dispatch by, which its request signatures cover.
    origin: String,
    /// Where its requests go instead: `http://127.0.0.1:<port>`.
    listener: String,
}

impl LocalDispatch {
    pub(crate) fn new(origin: String, listener_port: u16) -> Result<Self, WalletError> {
        let local = origin == "https://localhost" || origin.starts_with("https://localhost:");
        if !local || !is_origin(&origin) {
            return Err(WalletError::invalid("dispatch origin"));
        }
        if listener_port == 0 {
            return Err(WalletError::invalid("dispatch listener port"));
        }
        let inner = HttpTransport::without_address_checks_for_loopback_tests(HttpConfig::default())
            .map_err(|_| WalletError::invalid("HTTP transport configuration"))?;
        Ok(Self {
            inner,
            origin,
            listener: format!("http://127.0.0.1:{listener_port}"),
        })
    }

    /// `request` for the listener, with nothing but its origin changed: the path, the headers
    /// and the body stay as signed. A request for another origin is refused, which tells the
    /// client that nothing was sent.
    fn to_listener(&self, mut request: Request) -> Result<Request, TransportError> {
        if request.origin != self.origin {
            return Err(TransportError::Refused(
                "this local development build reaches only its local Dispatch".into(),
            ));
        }
        request.origin.clone_from(&self.listener);
        Ok(request)
    }
}

impl Transport for LocalDispatch {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move { self.inner.send(self.to_listener(request)?).await })
    }

    fn send_to_another(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move { self.inner.send_to_another(self.to_listener(request)?).await })
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(async move {
            self.inner
                .send_before(self.to_listener(request)?, first)
                .await
        })
    }

    fn limit_ms(&self, class: TimeoutClass) -> Option<u64> {
        self.inner.limit_ms(class)
    }

    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }
}

// An exported block of its own: UniFFI exports every method of a block, whatever `cfg` is on it.
#[uniffi::export]
impl WalletHost {
    /// For local development only: as [`WalletHost::new`], but every Dispatch request goes to a
    /// Dispatch on this machine, over plain HTTP. There is no TLS and no check of the address,
    /// so never ship a build that has this constructor.
    ///
    /// `dispatch_origin` is the origin that Dispatch is configured with and that identities name:
    /// `https://localhost` or `https://localhost:<port>`, spelled the same. Requests are signed
    /// for it and sent to `http://127.0.0.1:<listener_port>`. Another origin is `InvalidInput`,
    /// and so is port 0. Prefer the origin without a port: sign-in links take no port other than
    /// 443, and have to leave out an origin with another one.
    ///
    /// Requests to any other Dispatch are refused before anything is sent: a contact has to be
    /// on the same local Dispatch. So are requests to a push relay on any other origin. The
    /// relays of sign-in links and the providers of swap quotes don't go through it, and still
    /// need public HTTPS. The Homeserver is the host's own, as always.
    ///
    /// The listener has to be on the loopback address of the device the app runs on. An iOS
    /// simulator shares that of its Mac. An Android emulator or a device on USB reaches it after
    /// `adb reverse tcp:<port> tcp:<port>`. A physical iPhone can't reach it.
    // The arguments of `new`, which the bindings name one by one, and where the Dispatch is.
    #[allow(clippy::too_many_arguments)]
    #[uniffi::constructor(default(config = None))]
    pub fn new_local_development(
        store: Arc<dyn WalletStore>,
        homeserver: Arc<dyn WalletHomeserver>,
        method: Arc<dyn PaymentMethod>,
        declaration: MethodDeclaration,
        endpoints: Vec<EndpointSupport>,
        dispatch_origin: String,
        listener_port: u16,
        config: Option<WalletConfig>,
    ) -> Result<Arc<Self>, WalletError> {
        let transport = Arc::new(LocalDispatch::new(dispatch_origin, listener_port)?);
        let host = Self::new(store, homeserver, method, declaration, endpoints, config)?;
        Ok(Arc::new(Self {
            transport,
            ..Self::clone(&host)
        }))
    }
}
