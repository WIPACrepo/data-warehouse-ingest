//! Tests for `Config::from_lookup` (no process-environment access).

use std::collections::HashMap;

use crate::config::{Config, ConfigError};

/// Load in testing mode (`CI_TESTING`), where the `http://` default
/// Citadel URL is accepted; see [`load_production`].
fn load(vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
    let mut all = vars.to_vec();
    all.push((common::config::TESTING_MODE_VAR, "1"));
    load_production(&all)
}

/// Load exactly `vars` (production mode unless `CI_TESTING` is among them).
fn load_production(vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
    let map: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Config::from_lookup(|n| map.get(n).cloned())
}

/// Production requires https for the Citadel URL (service tokens travel
/// on it); the plain-http default only works in testing mode.
#[test]
fn test_citadel_api_url_requires_https_in_production() {
    let err = load_production(&[]).unwrap_err().to_string();
    assert!(
        err.contains("BARBICAN_CITADEL_API_URL") && err.contains("https"),
        "{err}"
    );
    let c =
        load_production(&[("BARBICAN_CITADEL_API_URL", "https://citadel.example.org")]).unwrap();
    assert_eq!(c.citadel_api_url, "https://citadel.example.org");
    assert!(load(&[]).is_ok());
}

#[test]
fn test_defaults() {
    let c = load(&[]).unwrap();
    assert_eq!(c.bind_address, "127.0.0.1:8080");
    assert_eq!(c.citadel_api_timeout_secs, 30);
    assert_eq!(c.citadel_api_retry_max, 3);
    assert_eq!(c.prometheus_port, 9091);
}

#[test]
fn test_overrides() {
    let c = load(&[
        ("BARBICAN_BIND_ADDRESS", "0.0.0.0:9000"),
        ("BARBICAN_CITADEL_API_URL", "http://c:1"),
        ("BARBICAN_CITADEL_API_TIMEOUT_SECS", "5"),
        ("BARBICAN_CITADEL_API_RETRY_MAX", "7"),
        ("BARBICAN_PROMETHEUS_PORT", "9999"),
    ])
    .unwrap();
    assert_eq!(c.bind_address, "0.0.0.0:9000");
    assert_eq!(c.citadel_api_url, "http://c:1");
    assert_eq!(c.citadel_api_timeout_secs, 5);
    assert_eq!(c.citadel_api_retry_max, 7);
    assert_eq!(c.prometheus_port, 9999);
}

#[test]
fn test_malformed_numbers_name_the_variable() {
    for (var, bad) in [
        ("BARBICAN_CITADEL_API_TIMEOUT_SECS", "30s"),
        ("BARBICAN_CITADEL_API_RETRY_MAX", "-1"),
        ("BARBICAN_PROMETHEUS_PORT", "70000"),
    ] {
        let err = load(&[(var, bad)]).unwrap_err();
        assert!(err.to_string().contains(var), "{var}: {err}");
    }
}

#[test]
fn test_default_ignores_environment() {
    // Default must not read env: identical to the literal defaults.
    let d = Config::default();
    assert_eq!(d.bind_address, "127.0.0.1:8080");
    assert_eq!(d.mongodb_database, "data_warehouse");
}

/// The Citadel URL must parse; a typo used to surface only as failed
/// Citadel calls.
#[test]
fn test_citadel_api_url_must_be_http_url() {
    for bad in ["citadel:8081", "ftp://citadel", ""] {
        let err = load(&[("BARBICAN_CITADEL_API_URL", bad)]).unwrap_err();
        assert!(
            err.to_string().contains("BARBICAN_CITADEL_API_URL"),
            "{bad}: {err}"
        );
    }
}

/// The request timeout must exceed the trigger deadline, or a publish that
/// is still waiting for Citadel would be cut off with a 504.
#[test]
fn test_request_timeout_must_exceed_citadel_timeout() {
    let c = load(&[]).unwrap();
    assert!(c.request_timeout_secs > c.citadel_api_timeout_secs);
    for (req, api) in [("30", "30"), ("20", "30")] {
        let err = load(&[
            ("BARBICAN_REQUEST_TIMEOUT_SECS", req),
            ("BARBICAN_CITADEL_API_TIMEOUT_SECS", api),
        ])
        .unwrap_err();
        assert!(
            err.to_string().contains("BARBICAN_REQUEST_TIMEOUT_SECS"),
            "{err}"
        );
    }
    assert!(load(&[("BARBICAN_REQUEST_TIMEOUT_SECS", "31")]).is_ok());
}

/// Inbox ownership settings (DESIGN_GOALS F11).
#[test]
fn test_ownership_settings() {
    let c = load(&[]).unwrap();
    assert_eq!(
        (c.uid_claim.as_str(), c.gid_claim.as_str(), c.min_uid),
        ("uidNumber", "gidNumber", 1000)
    );
    assert_eq!(c.max_uid, 65533);
    let c = load(&[
        ("BARBICAN_UID_CLAIM", "uid"),
        ("BARBICAN_GID_CLAIM", "gid"),
        ("BARBICAN_MIN_UID", "500"),
    ])
    .unwrap();
    assert_eq!(
        (c.uid_claim.as_str(), c.gid_claim.as_str(), c.min_uid),
        ("uid", "gid", 500)
    );

    for (name, value) in [
        ("BARBICAN_UID_CLAIM", " "),
        ("BARBICAN_GID_CLAIM", ""),
        ("BARBICAN_MIN_UID", "0"),
        ("BARBICAN_MIN_UID", "x"),
        ("BARBICAN_MAX_UID", "x"),
        ("BARBICAN_MAX_UID", "999"), // below the minimum
    ] {
        let err = load(&[(name, value)]).unwrap_err();
        assert!(err.to_string().contains(name), "{name}={value:?}: {err}");
    }
}

/// Destinations: a list plus a default that must be in it.
#[test]
fn test_destinations() {
    let c = load(&[]).unwrap();
    assert_eq!(c.destinations, vec!["warehouse"]);
    assert_eq!(c.default_destination, "warehouse");
    let c = load(&[
        ("BARBICAN_DESTINATIONS", "sim, raw"),
        ("BARBICAN_DEFAULT_DESTINATION", "raw"),
    ])
    .unwrap();
    assert_eq!(c.destinations, vec!["sim", "raw"]);
    assert_eq!(c.default_destination, "raw");
    for (vars, name) in [
        (
            vec![("BARBICAN_DESTINATIONS", " , ")],
            "BARBICAN_DESTINATIONS",
        ),
        (
            vec![("BARBICAN_DESTINATIONS", "Sim")],
            "BARBICAN_DESTINATIONS",
        ),
        (
            vec![("BARBICAN_DEFAULT_DESTINATION", "raw")],
            "BARBICAN_DEFAULT_DESTINATION",
        ),
    ] {
        let err = load(&vars).unwrap_err().to_string();
        assert!(err.contains(name), "{vars:?}: {err}");
    }
}
