//! End-to-end JWT validation against the mock Keycloak (real RS256 keys).

#[cfg(all(test, feature = "test-utils"))]
mod tests {
    use crate::auth::build_auth_state;
    use crate::test_utils::start_test_keycloak;

    #[tokio::test]
    async fn test_signed_token_validates_and_carries_roles() {
        let kc = start_test_keycloak("test").await;
        let state = build_auth_state(&kc.auth_config("citadel"), "citadel");
        let token = kc.token("citadel", "citadel", &["admin"], 300);

        let claims = state.validator.validate(&token).await.expect("valid token");
        assert!(claims.is_admin("citadel"));
    }

    #[tokio::test]
    async fn test_expired_token_rejected() {
        let kc = start_test_keycloak("test").await;
        let state = build_auth_state(&kc.auth_config("citadel"), "citadel");
        let token = kc.token("citadel", "citadel", &["admin"], -600);
        assert!(state.validator.validate(&token).await.is_err());
    }

    #[tokio::test]
    async fn test_wrong_audience_rejected() {
        let kc = start_test_keycloak("test").await;
        let state = build_auth_state(&kc.auth_config("citadel"), "citadel");
        let token = kc.token("barbican", "citadel", &["admin"], 300);
        assert!(state.validator.validate(&token).await.is_err());
    }

    /// Keycloak sends `aud` as a list when a token has several
    /// audiences. A list containing the expected client ID is accepted.
    #[tokio::test]
    async fn test_list_audience_containing_client_id_accepted() {
        let kc = start_test_keycloak("test").await;
        let state = build_auth_state(&kc.auth_config("citadel"), "citadel");
        let token = kc.token_with_audiences(&["citadel", "account"], "citadel", &["admin"], 300);

        let claims = state.validator.validate(&token).await.expect("valid token");
        assert_eq!(claims.aud, vec!["citadel", "account"]);
        assert!(claims.is_admin("citadel"));
    }

    /// A list without the expected client ID is still rejected.
    #[tokio::test]
    async fn test_list_audience_without_client_id_rejected() {
        let kc = start_test_keycloak("test").await;
        let state = build_auth_state(&kc.auth_config("citadel"), "citadel");
        let token = kc.token_with_audiences(&["barbican", "account"], "citadel", &["admin"], 300);
        let err = state.validator.validate(&token).await.unwrap_err();
        assert!(
            matches!(err, crate::auth::AuthError::InvalidAudience),
            "{err:?}"
        );
    }

    /// Some issuers send `exp` and `iat` as floats. Such a token validates,
    /// and is still rejected once expired.
    #[tokio::test]
    async fn test_fractional_times() {
        use crate::auth::AuthError;
        use crate::test_utils::{sign_test_jwt, test_claims};

        let kc = start_test_keycloak("test").await;
        let config = kc.auth_config("citadel");
        let state = build_auth_state(&config, "citadel");
        let token = |ttl_secs: i64| {
            let mut c = test_claims(&config.issuer(), "citadel", "citadel", &["read"], ttl_secs);
            for name in ["exp", "iat"] {
                c[name] = serde_json::json!(c[name].as_f64().unwrap() + 0.25);
            }
            sign_test_jwt(&c)
        };

        assert!(state.validator.validate(&token(300)).await.is_ok());
        let err = state.validator.validate(&token(-600)).await.unwrap_err();
        assert!(matches!(err, AuthError::TokenExpired), "{err:?}");
    }
}
