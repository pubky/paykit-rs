//! The HTTPS client for a URL another party chose: the relay a sign-in link names (Dispatch
//! wire 3.10.1), and a swap provider's quote endpoint (`specs/swap/spec.md` Section 3).
//!
//! Nothing of such an address is trusted: requests go over HTTPS to port 443 of public addresses
//! only, and neither a redirect nor a proxy is followed. It is the wallet's own sign-in client
//! ([`relay_client`]) with those limits added, so it carries its own TLS provider and root
//! certificates too.

use crate::{approval::relay_client, WalletError};
use pubky_dispatch_client::approval::{Error, InboxHttp};
use pubky_dispatch_core::net::{check_addresses, check_url, UrlUse};
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    Client, Method, RequestBuilder, Url,
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

/// How long connecting to a relay may take. The delivery bounds the whole request (Dispatch
/// wire 3.10.1).
const CONNECT_LIMIT: Duration = Duration::from_secs(10);

/// How long one deletion may take. It only clears what expires at the relay anyway, inside the
/// signer's call, so a relay that doesn't answer holds that call no longer.
const DELETE_LIMIT: Duration = Duration::from_secs(3);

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
        let unavailable = || WalletError::invalid("HTTPS relay configuration");
        let builder = relay_client()
            .map_err(|_| unavailable())?
            .connect_timeout(CONNECT_LIMIT);
        let builder = match relays {
            Relays::Public => builder.dns_resolver(Arc::new(PublicOnly)),
            #[cfg(any(test, feature = "test-wallet"))]
            Relays::Loopback => builder.https_only(false),
        };
        let client = builder.build().map_err(|_| unavailable())?;
        Ok(Self { client, relays })
    }

    /// Whether it contacts public addresses over HTTPS only.
    pub(crate) fn public_only(&self) -> bool {
        self.relays == Relays::Public
    }
}

impl Relays {
    /// Refuse a sign-in `link` whose relay the client never contacts, before the user reviews
    /// the app. The relay is checked as the link spells it, and `check_url` takes only a host
    /// every URL parser reads alike: the host's Pubky client reads the link again for the grant.
    pub(crate) fn check(self, link: &str) -> Result<(), WalletError> {
        if self != Self::Public || names_public_relay(link) {
            return Ok(());
        }
        Err(WalletError::invalid("sign-in link relay"))
    }
}

fn names_public_relay(link: &str) -> bool {
    let Ok(link) = Url::parse(link) else {
        return false;
    };
    let Some((_, relay)) = link.query_pairs().find(|(name, _)| name == "relay") else {
        return false;
    };
    check_url(&relay, &UrlUse::Relay).is_ok()
}

impl InboxHttp for RelayClient {
    async fn request(&self, method: Method, url: Url) -> Result<RequestBuilder, Error> {
        if self.relays == Relays::Public {
            // An address written into the URL is never resolved, so it is checked here too. It
            // stays refused, so this ends the approval ([`InboxHttp::request`]).
            check_url(url.as_str(), &UrlUse::Relay).map_err(|_| Error::InvalidInbox)?;
        }
        let deletes = method == Method::DELETE;
        let request = self.client.request(method, url);
        Ok(if deletes {
            request.timeout(DELETE_LIMIT)
        } else {
            request
        })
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
            assert!(matches!(request, Err(Error::InvalidInbox)), "{refused}");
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

    #[tokio::test]
    async fn test_relay_client_limits_only_a_deletion() {
        let relay = RelayClient::new(Relays::Public).unwrap();
        for (method, limit) in [(Method::POST, None), (Method::DELETE, Some(DELETE_LIMIT))] {
            let url = "https://relay.example/inbox/a".parse().unwrap();
            let request = relay.request(method, url).await.unwrap().build().unwrap();
            assert_eq!(request.timeout(), limit.as_ref());
        }
    }

    #[test]
    fn test_relay_of_a_link_is_public_https_in_one_spelling() {
        let checked = |relay: &str| {
            let mut link = Url::parse("pubkyauth://signin_grant").unwrap();
            link.query_pairs_mut()
                .append_pair("secret", "hidden")
                .append_pair("relay", relay);
            Relays::Public.check(link.as_str())
        };
        for taken in [
            "https://relay.example/inbox/",
            "https://Relay.example:443/inbox",
            "https://1.1.1.1/inbox/",
            "https://[2606:4700::1111]/inbox/",
            "https://[::ffff:1.1.1.1]/inbox/",
        ] {
            assert!(checked(taken).is_ok(), "{taken}");
        }
        for refused in [
            "http://relay.example/inbox/",
            "https://relay.example:8443/inbox/",
            "https://user@relay.example/inbox/",
            "https://relay.example./inbox/",
            "https://127.0.0.1/inbox/",
            "https://10.0.0.7/inbox/",
            "https://[::1]/inbox/",
            // Each parses to an allowed host in another spelling.
            "https://1.1/inbox/",
            "https://0x08080808/inbox/",
            "https://r\u{e9}lay.example/inbox/",
            "https://relay\t.example/inbox/",
        ] {
            let error = checked(refused).expect_err(refused);
            assert!(
                matches!(&error, WalletError::InvalidInput { field } if field == "sign-in link relay"),
                "{refused}"
            );
        }
        assert!(Relays::Public
            .check("pubkyauth://signin_grant?secret=hidden")
            .is_err());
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
