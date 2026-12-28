//! Tests for AuthConfig
//!
//! All loading tests use `AuthConfig::from_lookup` with an in-memory map so
//! they never mutate the process environment (which raced under parallel
//! test execution with the old `from_env`).

#[cfg(test)]
mod tests {
    use crate::auth::config::AuthConfig;
    use crate::auth::error::ConfigError;
    use std::collections::{HashMap, HashSet};

    /// Lookup over a fixed set of variables, in **production** mode.
    fn prod_lookup(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    /// Lookup over a fixed set of variables, in **testing** mode
    /// (`CI_TESTING=1`), so the Keycloak URL may be left unset.
    fn lookup(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let mut all = vars.to_vec();
        all.push(("CI_TESTING", "1"));
        prod_lookup(&all)
    }

    fn base_config() -> AuthConfig {
        AuthConfig {
            keycloak_url: "http://keycloak.example.com".to_string(),
            keycloak_realm: "my-realm".to_string(),
            keycloak_client_id: "test-client".to_string(),
            allowed_algorithms: vec!["RS256".to_string()].into_iter().collect(),
            jwks_refresh_secs: 60,
            jwks_max_stale_secs: 86_400,
            leeway_ms: 5000,
        }
    }

    #[test]
    fn test_from_lookup_defaults() {
        let config = AuthConfig::from_lookup("BARBICAN", lookup(&[])).unwrap();

        assert_eq!(config.keycloak_url, "http://localhost:8080");
        assert_eq!(config.keycloak_realm, "data-warehouse");
        // Default audience is the lowercased prefix, not a placeholder.
        assert_eq!(config.keycloak_client_id, "barbican");
        assert!(config.allowed_algorithms.contains("RS256"));
        assert_eq!(config.jwks_refresh_secs, 60);
        assert_eq!(config.leeway_ms, 5000);
    }

    #[test]
    fn test_from_lookup_reads_prefixed_names() {
        let config = AuthConfig::from_lookup(
            "CITADEL",
            lookup(&[
                ("CITADEL_KEYCLOAK_URL", "https://kc.example.com"),
                ("CITADEL_KEYCLOAK_REALM", "my-realm"),
                ("CITADEL_KEYCLOAK_CLIENT_ID", "my-client"),
                ("CITADEL_ALLOWED_ALGORITHMS", "RS256,RS384"),
                ("CITADEL_JWKS_REFRESH_SECS", "120"),
                ("CITADEL_TOKEN_LEEWAY_MS", "10000"),
            ]),
        )
        .unwrap();

        assert_eq!(config.keycloak_url, "https://kc.example.com");
        assert_eq!(config.keycloak_realm, "my-realm");
        assert_eq!(config.keycloak_client_id, "my-client");
        assert!(config.allowed_algorithms.contains("RS384"));
        assert_eq!(config.jwks_refresh_secs, 120);
        assert_eq!(config.leeway_ms, 10000);
    }

    #[test]
    fn test_from_lookup_ignores_unprefixed_and_other_prefix() {
        let config = AuthConfig::from_lookup(
            "BARBICAN",
            lookup(&[
                ("KEYCLOAK_URL", "https://wrong.example.com"),
                ("CITADEL_KEYCLOAK_URL", "https://citadel.example.com"),
                ("KEYCLOAK_CLIENT_ID", "default-client"),
            ]),
        )
        .unwrap();
        assert_eq!(config.keycloak_url, "http://localhost:8080");
        assert_eq!(config.keycloak_client_id, "barbican");
    }

    #[test]
    fn test_from_lookup_trims_trailing_slash() {
        let config = AuthConfig::from_lookup(
            "BARBICAN",
            lookup(&[("BARBICAN_KEYCLOAK_URL", "https://kc.example.com/")]),
        )
        .unwrap();
        assert_eq!(config.keycloak_url, "https://kc.example.com");
    }

    #[test]
    fn test_from_lookup_rejects_malformed_number_naming_variable() {
        let err =
            AuthConfig::from_lookup("CITADEL", lookup(&[("CITADEL_TOKEN_LEEWAY_MS", "five")]))
                .unwrap_err();
        assert!(err.to_string().contains("CITADEL_TOKEN_LEEWAY_MS"), "{err}");
    }

    /// Roles are fixed per route; a leftover `{P}_REQUIRED_ROLES` is a
    /// startup error, not silently ignored (any value, even empty).
    #[test]
    fn test_from_lookup_rejects_removed_required_roles() {
        for value in ["read", "read,write", ""] {
            let err =
                AuthConfig::from_lookup("BARBICAN", lookup(&[("BARBICAN_REQUIRED_ROLES", value)]))
                    .unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("BARBICAN_REQUIRED_ROLES") && msg.contains("no longer supported"),
                "{value:?}: {msg}"
            );
        }
    }

    /// Production is the default; there the Keycloak URL is required
    /// (the localhost default used to apply everywhere).
    #[test]
    fn test_production_requires_keycloak_url() {
        for vars in [
            &[][..],
            &[("BARBICAN_KEYCLOAK_URL", " ")][..],
            &[("CI_TESTING", "")][..],
        ] {
            let err = AuthConfig::from_lookup("BARBICAN", prod_lookup(vars)).unwrap_err();
            assert!(
                err.to_string().contains("BARBICAN_KEYCLOAK_URL"),
                "{vars:?}: {err}"
            );
        }
        // An explicit https URL is accepted.
        let config = AuthConfig::from_lookup(
            "BARBICAN",
            prod_lookup(&[("BARBICAN_KEYCLOAK_URL", "https://kc.example.org/")]),
        )
        .unwrap();
        assert_eq!(config.keycloak_url, "https://kc.example.org");
    }

    /// Whoever controls the JWKS can forge any token, so production refuses
    /// plain http for Keycloak, localhost included; testing mode allows it.
    #[test]
    fn test_production_requires_https_keycloak() {
        for url in ["http://kc.example.org", "http://localhost:8080"] {
            let err =
                AuthConfig::from_lookup("BARBICAN", prod_lookup(&[("BARBICAN_KEYCLOAK_URL", url)]))
                    .unwrap_err()
                    .to_string();
            assert!(err.contains("https"), "{url}: {err}");
            assert!(
                AuthConfig::from_lookup("BARBICAN", lookup(&[("BARBICAN_KEYCLOAK_URL", url)]))
                    .is_ok(),
                "testing mode: {url}"
            );
        }
    }

    /// `PRODUCTION` is no longer read; only `CI_TESTING` changes the mode.
    #[test]
    fn test_production_variable_is_ignored() {
        assert!(AuthConfig::from_lookup("X", prod_lookup(&[("PRODUCTION", "false")])).is_err());
    }

    /// The URL must parse as http(s) with a host, in both modes.
    #[test]
    fn test_keycloak_url_must_be_http_url() {
        for bad in [
            "keycloak:8080",
            "ftp://kc.example.com",
            "http://",
            "not a url",
        ] {
            let err = AuthConfig::from_lookup("X", lookup(&[("X_KEYCLOAK_URL", bad)])).unwrap_err();
            assert!(err.to_string().contains("X_KEYCLOAK_URL"), "{bad}: {err}");
        }
    }

    /// Empty realm or client id is a startup error.
    #[test]
    fn test_empty_realm_or_client_id_rejected() {
        for var in ["X_KEYCLOAK_REALM", "X_KEYCLOAK_CLIENT_ID"] {
            let err = AuthConfig::from_lookup("X", lookup(&[(var, " ")])).unwrap_err();
            assert!(err.to_string().contains(var), "{var}: {err}");
        }
    }

    /// Unknown algorithm names are rejected at startup.
    #[test]
    fn test_unknown_algorithm_rejected() {
        let err = AuthConfig::from_lookup("X", lookup(&[("X_ALLOWED_ALGORITHMS", "RS256,RS265")]))
            .unwrap_err();
        assert!(err.to_string().contains("RS265"), "{err}");
        assert!(
            AuthConfig::from_lookup(
                "X",
                lookup(&[("X_ALLOWED_ALGORITHMS", "RS512,ES256,EdDSA")])
            )
            .is_ok()
        );
    }

    #[test]
    fn test_validate_rejects_empty_algorithms() {
        let mut config = base_config();
        config.allowed_algorithms = HashSet::new();
        assert!(matches!(
            config.validate_with("X"),
            Err(ConfigError::InvalidValue(_))
        ));
    }

    #[test]
    fn test_validate_rejects_symmetric_algorithms() {
        let mut config = base_config();
        config.allowed_algorithms = ["HS256".to_string()].into_iter().collect();
        assert!(matches!(
            config.validate_with("X"),
            Err(ConfigError::InvalidValue(_))
        ));
    }

    #[test]
    fn test_validate_rejects_none_algorithm() {
        let mut config = base_config();
        config.allowed_algorithms = ["none".to_string()].into_iter().collect();
        assert!(matches!(
            config.validate_with("X"),
            Err(ConfigError::InvalidValue(_))
        ));
    }

    #[test]
    fn test_validate_rejects_low_refresh_interval() {
        let mut config = base_config();
        config.jwks_refresh_secs = 30;
        assert!(matches!(
            config.validate_with("X"),
            Err(ConfigError::InvalidValue(_))
        ));
    }

    #[test]
    fn test_validate_rejects_high_leeway() {
        let mut config = base_config();
        config.leeway_ms = 70000;
        assert!(matches!(
            config.validate_with("X"),
            Err(ConfigError::InvalidValue(_))
        ));
    }

    #[test]
    fn test_jwks_url_has_no_hardcoded_auth_segment() {
        assert_eq!(
            base_config().jwks_url(),
            "http://keycloak.example.com/realms/my-realm/protocol/openid-connect/certs"
        );
    }

    #[test]
    fn test_issuer_has_no_hardcoded_auth_segment() {
        assert_eq!(
            base_config().issuer(),
            "http://keycloak.example.com/realms/my-realm"
        );
    }

    #[test]
    fn test_legacy_auth_prefix_kept_from_base_url() {
        let config = AuthConfig::from_lookup(
            "CITADEL",
            lookup(&[
                ("CITADEL_KEYCLOAK_URL", "https://kc.example.com/auth/"),
                ("CITADEL_KEYCLOAK_REALM", "IceCube"),
            ]),
        )
        .unwrap();
        assert_eq!(
            config.issuer(),
            "https://kc.example.com/auth/realms/IceCube"
        );
        assert_eq!(
            config.jwks_url(),
            "https://kc.example.com/auth/realms/IceCube/protocol/openid-connect/certs"
        );
    }

    /// jsonwebtoken's leeway is in seconds; ms must be converted (rounding up).
    #[test]
    fn test_leeway_secs_converts_from_ms() {
        let mut config = base_config();
        config.leeway_ms = 5000;
        assert_eq!(config.leeway_secs(), 5);
        config.leeway_ms = 1500;
        assert_eq!(config.leeway_secs(), 2);
        config.leeway_ms = 0;
        assert_eq!(config.leeway_secs(), 0);
        config.leeway_ms = 60_000;
        assert_eq!(config.leeway_secs(), 60);
    }

    #[test]
    fn test_audience_generation() {
        assert_eq!(base_config().audience(), "test-client");
    }

    /// The base state admits `admin` only; route groups derive their own.
    #[tokio::test]
    async fn test_build_auth_state_admits_admin_only_until_narrowed() {
        use crate::auth::roles;
        let state = crate::auth::build_auth_state(&base_config(), "citadel");
        assert!(state.required_roles.is_empty());
        assert_eq!(state.service_name, "citadel");

        let readers = state.requiring(roles::READERS);
        assert_eq!(readers.required_roles, vec!["read", "write"]);
        assert_eq!(readers.service_name, "citadel");
        assert!(state.requiring(roles::ADMINS).required_roles.is_empty());
    }
}
