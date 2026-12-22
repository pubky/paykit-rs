//! The HTTPS client of the relay a sign-in link names (Dispatch wire 3.10.1).
//!
//! An app's link chooses the relay, so nothing of its address is trusted: requests go over
//! HTTPS to port 443 of public addresses only, and neither a redirect nor a proxy is followed.
//! The client carries its own TLS provider and root certificates, so the host installs none.

use crate::WalletError;
use pubky_dispatch_client::approval::{Error, InboxHttp};
use pubky_dispatch_core::net::{check_addresses, check_url, UrlUse};
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    redirect::Policy,
    Client, ClientBuilder, Method, RequestBuilder, Url,
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

/// How long connecting to a relay may take. The delivery bounds the whole request (Dispatch
/// wire 3.10.1).
const CONNECT_LIMIT: Duration = Duration::from_secs(10);

/// Refuses a host with any address that isn't public (Dispatch wire 8.2), and returns only the
/// addresses it checked, so the connection goes to one of them.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            let ips: Vec<IpAddr> = found.iter().map(SocketAddr::ip).collect();
            check_addresses(&ips)?;
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

/// The relays a sign-in link may name.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relays {
    Public,
    /// A test's relay on loopback, over plain HTTP too.
    #[cfg(any(test, feature = "test-wallet"))]
    Loopback,
}

/// Prepares the requests to the relays that sign-in links name.
pub(crate) struct RelayClient {
    client: Client,
    relays: Relays,
}

impl RelayClient {
    /// Make one for each call: none then reuses a connection that was cut while the app was
    /// suspended.
    pub(crate) fn new(relays: Relays) -> Result<Self, WalletError> {
        let mut builder = builder()?;
        if relays == Relays::Public {
            builder = builder.https_only(true).dns_resolver(Arc::new(PublicOnly));
        }
        let client = builder.build().map_err(|_| unavailable())?;
        Ok(Self { client, relays })
    }
}

fn unavailable() -> WalletError {
    WalletError::invalid("HTTPS relay configuration")
}

fn builder() -> Result<ClientBuilder, WalletError> {
    let roots = webpki_roots::TLS_SERVER_ROOTS.to_vec();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| unavailable())?
        .with_root_certificates(Arc::new(rustls::RootCertStore { roots }))
        .with_no_client_auth();
    Ok(Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(CONNECT_LIMIT))
}

impl InboxHttp for RelayClient {
    async fn request(&self, method: Method, url: Url) -> Result<RequestBuilder, Error> {
        if self.relays == Relays::Public {
            // An address written into the URL is never resolved, so it is checked here.
            check_url(url.as_str(), &UrlUse::Relay).map_err(|_| Error::Unavailable)?;
        }
        Ok(self.client.request(method, url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[tokio::test]
    async fn test_relay_client_takes_public_https_only() {
        let relay = RelayClient::new(Relays::Public).unwrap();
        for refused in [
            "http://relay.example/inbox/a",
            "https://relay.example:8443/inbox/a",
            "https://127.0.0.1/inbox/a",
            "https://[::1]/inbox/a",
            "https://10.0.0.7/inbox/a",
        ] {
            let request = relay.request(Method::POST, refused.parse().unwrap()).await;
            assert!(matches!(request, Err(Error::Unavailable)), "{refused}");
        }
        let url = "https://relay.example/inbox/a".parse().unwrap();
        assert!(relay.request(Method::POST, url).await.is_ok());
    }

    #[tokio::test]
    async fn test_relay_client_refuses_a_name_with_a_private_address() {
        let relay = RelayClient::new(Relays::Public).unwrap();
        let url = "https://localhost/inbox/a".parse().unwrap();
        let request = relay.request(Method::GET, url).await.unwrap();
        let error = request.send().await.unwrap_err();
        assert!(error.is_connect());
        let mut cause: &dyn std::error::Error = &error;
        while let Some(source) = cause.source() {
            cause = source;
        }
        assert!(cause.to_string().contains("isn't a public address"));
    }

    /// A host installs no TLS provider for its process: the client starts a handshake without.
    #[tokio::test]
    async fn test_relay_client_brings_its_own_tls() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/inbox/a", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut hello = [0; 6];
            listener.accept().unwrap().0.read_exact(&mut hello).unwrap();
            hello
        });
        let relay = RelayClient::new(Relays::Loopback).unwrap();
        assert!(relay.client.get(url).send().await.is_err());
        let hello = server.join().unwrap();
        // A TLS handshake record holding a ClientHello.
        assert_eq!((hello[0], hello[1], hello[5]), (22, 3, 1));
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    }
}
