//! Wallet policy for the Pubky Auth inbox (Dispatch wire 3.10.1).

use pubky_dispatch_client::approval::Error;
use pubky_dispatch_core::net::{check_addresses, check_url, UrlUse};
use reqwest::{dns, Client, Url};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

// ApprovalLink already checked the unique relay parameter and inbox path.
// The wallet also requires public HTTPS on port 443. Never take exceptions
// from a link. Check literals here because they bypass DNS.
pub(super) fn check(link: &str) -> Result<(), Error> {
    let url = Url::parse(link).map_err(|_| Error::InvalidLink)?;
    let (_, relay) = url
        .query_pairs()
        .find(|(name, _)| name == "relay")
        .ok_or(Error::InvalidInbox)?;
    check_url(&relay, &UrlUse::Relay).map_err(|_| Error::InvalidInbox)?;
    Ok(())
}

struct PublicAddresses;

impl dns::Resolve for PublicAddresses {
    fn resolve(&self, name: dns::Name) -> dns::Resolving {
        Box::pin(async move {
            let addresses = tokio::net::lookup_host((name.as_str(), 0)).await?;
            checked(addresses.collect())
        })
    }
}

// Connect only to the addresses just checked, including on a new connection
// after a DNS change. Suppress diagnostics that identify the destination.
fn checked(
    addresses: Vec<SocketAddr>,
) -> Result<dns::Addrs, Box<dyn std::error::Error + Send + Sync>> {
    let ips: Vec<_> = addresses.iter().map(SocketAddr::ip).collect();
    check_addresses(&ips).map_err(|_| Error::InvalidInbox)?;
    Ok(Box::new(addresses.into_iter()))
}

pub(super) fn client() -> Result<&'static Client, Error> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    // Use the same WebPKI roots and ring provider as the Dispatch transport.
    // No platform callback or shared process-wide provider is required.
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| Error::Unavailable)?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let client = Client::builder()
        .tls_backend_preconfigured(tls)
        .https_only(true)
        .no_proxy()
        .dns_resolver(PublicAddresses)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| Error::Unavailable)?;
    Ok(CLIENT.get_or_init(|| client))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_relay_resolution_checks_every_destination() {
        let public: SocketAddr = "8.8.8.8:443".parse().unwrap();
        let private: SocketAddr = "10.0.0.1:443".parse().unwrap();
        assert!(checked(vec![]).is_err());
        assert!(checked(vec![public, private]).is_err());
        assert_eq!(checked(vec![public]).unwrap().collect::<Vec<_>>(), [public]);
    }
}
