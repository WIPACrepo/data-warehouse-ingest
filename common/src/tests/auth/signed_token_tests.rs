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

    /// B10: Keycloak sends `aud` as a list when a token has several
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

    /// B10: a list without the expected client ID is still rejected.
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
}
