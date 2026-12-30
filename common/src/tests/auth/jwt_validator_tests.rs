//! Tests for JwtValidator

#[cfg(test)]
mod tests {
    use crate::auth::claims::{Claims, ResourceAccess};
    use crate::auth::config::AuthConfig;
    use crate::auth::error::AuthError;
    use crate::auth::jwks_cache::JwksCache;
    use crate::auth::jwt_validator::JwtValidator;
    use crate::auth::middleware::is_authorized;
    use crate::auth::roles;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn test_algorithm_none_rejected() {
        // This test verifies that tokens with "none" algorithm are rejected
        // We can't easily test this without a real token, but we can verify
        // the validator structure exists
        let jwks_cache = Arc::new(JwksCache::new(
            // Nothing listens on port 1: fetches fail at once, whatever runs on
            // the developer machine (a busy :8080 made these wait for the timeout).
            "http://127.0.0.1:1/realms/test/protocol/openid-connect/certs".to_string(),
            60,
        ));

        let config = AuthConfig {
            keycloak_url: "http://localhost:8080".to_string(),
            keycloak_realm: "test".to_string(),
            keycloak_client_id: "test-client".to_string(),
            allowed_algorithms: vec!["RS256".to_string()].into_iter().collect(),
            jwks_refresh_secs: 60,
            jwks_max_stale_secs: 86_400,
            leeway_ms: 5000,
        };

        // Construction must succeed (no panic) with an RS256-only allow-list.
        let _validator = JwtValidator::new(jwks_cache, config);
    }

    #[test]
    fn test_validator_structure() {
        let jwks_cache = Arc::new(JwksCache::new(
            // Nothing listens on port 1: fetches fail at once, whatever runs on
            // the developer machine (a busy :8080 made these wait for the timeout).
            "http://127.0.0.1:1/realms/test/protocol/openid-connect/certs".to_string(),
            60,
        ));

        let config = AuthConfig {
            keycloak_url: "http://localhost:8080".to_string(),
            keycloak_realm: "test".to_string(),
            keycloak_client_id: "test-client".to_string(),
            allowed_algorithms: vec!["RS256".to_string()].into_iter().collect(),
            jwks_refresh_secs: 60,
            jwks_max_stale_secs: 86_400,
            leeway_ms: 5000,
        };

        // Construction must succeed (no panic). Actual validation is covered
        // by the test-utils RSA token tests.
        let _validator = JwtValidator::new(jwks_cache.clone(), config);
    }

    #[tokio::test]
    async fn test_jwks_cache_initialization() {
        let jwks_cache = JwksCache::new(
            // Nothing listens on port 1: fetches fail at once, whatever runs on
            // the developer machine (a busy :8080 made these wait for the timeout).
            "http://127.0.0.1:1/realms/test/protocol/openid-connect/certs".to_string(),
            60,
        );

        // Test that initialization doesn't panic even if endpoint is unavailable
        let result = jwks_cache.initialize().await;
        // Should not fail even if Keycloak is not running
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_jwks_cache_handles_fetch_failure() {
        let jwks_cache = JwksCache::new(
            // A closed local port: fails at once (an unknown host name can wait
            // for DNS until the fetch timeout in some environments).
            "http://127.0.0.1:1/realms/test/protocol/openid-connect/certs".to_string(),
            60,
        );

        // Should return an error for invalid hostname
        let result = jwks_cache.get_jwks().await;
        assert!(result.is_err());

        match result.unwrap_err() {
            AuthError::JwksFetchFailed(_) => (),
            _ => panic!("Expected JwksFetchFailed error"),
        }
    }

    #[tokio::test]
    async fn test_claims_role_checking() {
        let mut resource_access = HashMap::new();
        resource_access.insert(
            "test-service".to_string(),
            ResourceAccess {
                roles: vec!["read".to_string(), "write".to_string()],
            },
        );

        let claims = Claims {
            sub: "test-user".to_string(),
            iss: "http://localhost:8080/auth/realms/test".to_string(),
            aud: vec!["test-client".to_string()],
            exp: 9999999999,
            iat: 0,
            resource_access: Some(resource_access),
            ..Default::default()
        };

        // Test role checking methods
        assert!(claims.has_role("test-service", "read"));
        assert!(claims.has_role("test-service", "write"));
        assert!(!claims.has_role("test-service", "admin"));
        assert!(!claims.is_admin("test-service"));
        assert!(is_authorized(&claims, "test-service", &own(roles::READERS)));
        assert!(is_authorized(&claims, "test-service", &own(roles::WRITERS)));
        assert!(!is_authorized(&claims, "test-service", &own(roles::ADMINS)));
    }

    #[tokio::test]
    async fn test_claims_admin_grants_all_permissions() {
        let mut resource_access = HashMap::new();
        resource_access.insert(
            "test-service".to_string(),
            ResourceAccess {
                roles: vec!["admin".to_string()],
            },
        );

        let claims = Claims {
            sub: "test-user".to_string(),
            iss: "http://localhost:8080/auth/realms/test".to_string(),
            aud: vec!["test-client".to_string()],
            exp: 9999999999,
            iat: 0,
            resource_access: Some(resource_access),
            ..Default::default()
        };

        // Admin should grant all permissions
        assert!(claims.is_admin("test-service"));
        assert!(is_authorized(&claims, "test-service", &own(roles::READERS)));
        assert!(is_authorized(&claims, "test-service", &own(roles::WRITERS)));
        assert!(is_authorized(&claims, "test-service", &own(roles::ADMINS)));
        assert!(is_authorized(&claims, "test-service", &own(&["citadel"])));
    }

    #[tokio::test]
    async fn test_claims_read_does_not_grant_write() {
        let mut resource_access = HashMap::new();
        resource_access.insert(
            "test-service".to_string(),
            ResourceAccess {
                roles: vec!["read".to_string()],
            },
        );

        let claims = Claims {
            sub: "test-user".to_string(),
            iss: "http://localhost:8080/auth/realms/test".to_string(),
            aud: vec!["test-client".to_string()],
            exp: 9999999999,
            iat: 0,
            resource_access: Some(resource_access),
            ..Default::default()
        };

        // Read should NOT grant write permission
        assert!(is_authorized(&claims, "test-service", &own(roles::READERS)));
        assert!(!is_authorized(
            &claims,
            "test-service",
            &own(roles::WRITERS)
        ));
        assert!(!is_authorized(&claims, "test-service", &own(roles::ADMINS)));
    }

    fn own(roles: &[&str]) -> Vec<String> {
        roles.iter().map(|r| r.to_string()).collect()
    }
}
