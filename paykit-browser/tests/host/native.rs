//! The native transport's defaults, which `FetchConfig`'s copy.

use pubky_dispatch_client::transport::HttpConfig;

/// The native transport's defaults (`HttpConfig`) are still the values that
/// `test_fetch_config_defaults_match_the_native_transport` (`fetch.rs`) expects of
/// `FetchConfig` in a browser, so a move of the Dispatch pin that changes them fails here.
/// Change both tests together. `FetchConfig` has no connect timeout, which `fetch` cannot set.
#[test]
fn test_http_config_defaults_match_the_fetch_defaults() {
    let config = HttpConfig::default();
    assert_eq!(config.request_timeout_ms, 10_000);
    assert_eq!(config.long_timeout_ms, 40_000);
    assert!(config.extra_ports.is_empty());
    assert_eq!(config.max_response_bytes, 33 << 20);
}
