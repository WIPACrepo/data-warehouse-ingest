//! Tests for service-to-service tokens (`auth::service_token`).

#[cfg(test)]
mod config_tests {
    use crate::auth::config::AuthConfig;
    use crate::auth::service_token::{SecretString, ServiceTokenSource};
    use std::collections::HashMap;

    fn auth() -> AuthConfig {
        AuthConfig::from_lookup("CITADEL", |n| match n {
            "CITADEL_KEYCLOAK_URL" => Some("https://kc.example.com".into()),
            "CITADEL_KEYCLOAK_REALM" => Some("r".into()),
            _ => None,
        })
        .unwrap()
    }

    /// Parse in **production** mode (the default).
    fn parse_prod(vars: &[(&str, &str)]) -> Result<Option<ServiceTokenSource>, String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        ServiceTokenSource::from_lookup("CITADEL", "BARBICAN", &auth(), |n| map.get(n).cloned())
            .map_err(|e| e.to_string())
    }

    /// Parse in **testing** mode (`CI_TESTING=1`).
    fn parse(vars: &[(&str, &str)]) -> Result<Option<ServiceTokenSource>, String> {
        let mut all = vars.to_vec();
        all.push(("CI_TESTING", "1"));
        parse_prod(&all)
    }

    #[test]
    fn test_client_credentials_from_env_vars() {
        let src = parse(&[
            ("CITADEL_BARBICAN_CLIENT_ID", "citadel"),
            ("CITADEL_BARBICAN_CLIENT_SECRET", "s3cret"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            src,
            ServiceTokenSource::ClientCredentials {
                token_url: "https://kc.example.com/realms/r/protocol/openid-connect/token".into(),
                client_id: "citadel".into(),
                client_secret: SecretString::new("s3cret"),
            }
        );
    }

    #[test]
    fn test_nothing_configured_is_none_in_testing_mode() {
        assert_eq!(parse(&[]).unwrap(), None);
    }

    #[test]
    fn test_nothing_configured_is_error_in_production() {
        let err = parse_prod(&[]).unwrap_err();
        assert!(err.contains("CITADEL_BARBICAN_CLIENT_ID"), "{err}");
    }

    #[test]
    fn test_id_without_secret_is_error() {
        let err = parse(&[("CITADEL_BARBICAN_CLIENT_ID", "citadel")]).unwrap_err();
        assert!(err.contains("CITADEL_BARBICAN_CLIENT_SECRET"), "{err}");
    }

    #[test]
    fn test_secret_without_id_is_error() {
        let err = parse(&[("CITADEL_BARBICAN_CLIENT_SECRET", "x")]).unwrap_err();
        assert!(err.contains("CITADEL_BARBICAN_CLIENT_ID"), "{err}");
    }

    #[test]
    fn test_both_modes_is_error() {
        let err = parse(&[
            ("CITADEL_BARBICAN_CLIENT_ID", "citadel"),
            ("CITADEL_BARBICAN_CLIENT_SECRET", "x"),
            ("CITADEL_BARBICAN_SERVICE_TOKEN_FILE", "/tmp/t"),
        ])
        .unwrap_err();
        assert!(err.contains("not both"), "{err}");
    }

    #[test]
    fn test_static_file_allowed_in_testing_rejected_in_production() {
        let file = [("CITADEL_BARBICAN_SERVICE_TOKEN_FILE", "/tmp/t")];
        assert!(matches!(
            parse(&file).unwrap(),
            Some(ServiceTokenSource::StaticFile(_))
        ));
        assert!(parse_prod(&file).unwrap_err().contains("development only"));
    }

    #[test]
    fn test_secret_is_redacted_in_debug() {
        let src = parse(&[
            ("CITADEL_BARBICAN_CLIENT_ID", "citadel"),
            ("CITADEL_BARBICAN_CLIENT_SECRET", "s3cret-value"),
        ])
        .unwrap()
        .unwrap();
        let provider = crate::auth::ServiceTokenProvider::new(src);
        let shown = format!("{provider:?}");
        assert!(!shown.contains("s3cret-value"), "{shown}");
        assert!(shown.contains("[REDACTED]"), "{shown}");
    }
}

#[cfg(all(test, feature = "test-utils"))]
mod provider_tests {
    use crate::auth::service_token::{SecretString, ServiceTokenProvider, ServiceTokenSource};
    use crate::test_utils::{
        TEST_CLIENT_SECRET, TestKeycloak, sign_test_jwt, start_test_keycloak, test_claims,
    };
    use std::sync::atomic::Ordering;

    fn credentials(kc: &TestKeycloak, secret: &str) -> ServiceTokenSource {
        ServiceTokenSource::ClientCredentials {
            token_url: kc.auth_config("x").token_url(),
            client_id: "citadel".into(),
            client_secret: SecretString::new(secret),
        }
    }

    #[tokio::test]
    async fn test_token_is_cached() {
        let kc = start_test_keycloak("test").await;
        let p = ServiceTokenProvider::new(credentials(&kc, TEST_CLIENT_SECRET));
        let a = p.bearer().await.unwrap();
        let b = p.bearer().await.unwrap();
        assert_eq!(a, b);
        assert_eq!(kc.token_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_invalidate_forces_refresh() {
        let kc = start_test_keycloak("test").await;
        let p = ServiceTokenProvider::new(credentials(&kc, TEST_CLIENT_SECRET));
        let a = p.bearer().await.unwrap();
        p.invalidate().await;
        let b = p.bearer().await.unwrap();
        assert_ne!(a, b);
        assert_eq!(kc.token_requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_short_lived_token_is_refreshed() {
        let kc = start_test_keycloak("test").await;
        // 2 s lifetime → refresh after 1 s (half-life cap on the margin).
        kc.token_ttl_secs.store(2, Ordering::SeqCst);
        let p = ServiceTokenProvider::new(credentials(&kc, TEST_CLIENT_SECRET));
        p.bearer().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        p.bearer().await.unwrap();
        assert_eq!(kc.token_requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_bad_secret_is_error() {
        let kc = start_test_keycloak("test").await;
        let p = ServiceTokenProvider::new(credentials(&kc, "wrong"));
        assert!(p.bearer().await.is_err());
    }

    #[tokio::test]
    async fn test_static_file_reread_after_invalidate() {
        let dir = tempdir();
        let path = dir.join("token");
        let t1 = sign_test_jwt(&test_claims("iss", "aud", "svc", &[], 300));
        std::fs::write(&path, &t1).unwrap();
        let p = ServiceTokenProvider::new(ServiceTokenSource::StaticFile(path.clone()));
        assert_eq!(p.bearer().await.unwrap(), t1);

        let t2 = sign_test_jwt(&test_claims("iss", "aud2", "svc", &[], 300));
        std::fs::write(&path, &t2).unwrap();
        // Still cached until expiry or invalidation.
        assert_eq!(p.bearer().await.unwrap(), t1);
        p.invalidate().await;
        assert_eq!(p.bearer().await.unwrap(), t2);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A fractional `exp` is read, so an expired token is re-read from the
    /// file at once instead of being kept for the fallback interval.
    #[tokio::test]
    async fn test_static_file_with_fractional_exp() {
        let dir = tempdir();
        let path = dir.join("token");
        let mut expired = test_claims("iss", "aud", "svc", &[], -600);
        expired["exp"] = serde_json::json!(expired["exp"].as_f64().unwrap() + 0.25);
        std::fs::write(&path, sign_test_jwt(&expired)).unwrap();
        let p = ServiceTokenProvider::new(ServiceTokenSource::StaticFile(path.clone()));
        p.bearer().await.unwrap();

        let fresh = sign_test_jwt(&test_claims("iss", "aud", "svc", &[], 300));
        std::fs::write(&path, &fresh).unwrap();
        assert_eq!(p.bearer().await.unwrap(), fresh);
        std::fs::remove_dir_all(dir).ok();
    }

    fn tempdir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("svc-token-{}", uuid_like()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn uuid_like() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }
}

/// Refreshing the service token does not block callers while the
/// cached token is still valid.
#[cfg(test)]
mod refresh_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
    use serde_json::json;

    use crate::auth::service_token::{SecretString, ServiceTokenProvider, ServiceTokenSource};

    /// A token endpoint whose delay, status and token lifetime the test sets.
    #[derive(Clone)]
    struct Endpoint {
        delay: Arc<Mutex<Duration>>,
        fail: Arc<Mutex<bool>>,
        requests: Arc<AtomicUsize>,
        url: String,
    }

    impl Endpoint {
        /// Tokens live `lifetime_secs`; with the 30 s margin capped at half
        /// the lifetime, refresh starts half-way through.
        async fn start(lifetime_secs: u64) -> Self {
            let mut ep = Endpoint {
                delay: Arc::new(Mutex::new(Duration::ZERO)),
                fail: Arc::new(Mutex::new(false)),
                requests: Arc::new(AtomicUsize::new(0)),
                url: String::new(),
            };
            let app = Router::new()
                .route(
                    "/token",
                    post(move |State(ep): State<Endpoint>| async move {
                        let n = ep.requests.fetch_add(1, Ordering::SeqCst) + 1;
                        let delay = *ep.delay.lock().unwrap();
                        tokio::time::sleep(delay).await;
                        if *ep.fail.lock().unwrap() {
                            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
                        }
                        (
                            StatusCode::OK,
                            Json(json!({ "access_token": format!("token-{n}"), "expires_in": lifetime_secs })),
                        )
                    }),
                )
                .with_state(ep.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            ep.url = format!("http://{}/token", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            ep
        }

        fn provider(&self) -> Arc<ServiceTokenProvider> {
            Arc::new(ServiceTokenProvider::new(
                ServiceTokenSource::ClientCredentials {
                    token_url: self.url.clone(),
                    client_id: "svc".into(),
                    client_secret: SecretString::new("secret"),
                },
            ))
        }
    }

    /// Past the refresh point but before expiry, a slow Keycloak delays at
    /// most the one caller that refreshes; the others get the valid token at
    /// once. (The lock used to be held across the request, so all waited.)
    #[tokio::test]
    async fn test_slow_refresh_does_not_block_while_token_valid() {
        let ep = Endpoint::start(4).await; // refresh after 2 s, expires at 4 s
        let provider = ep.provider();
        assert_eq!(provider.bearer().await.unwrap(), "token-1");

        tokio::time::sleep(Duration::from_millis(2100)).await;
        *ep.delay.lock().unwrap() = Duration::from_millis(1500);

        let started = Instant::now();
        let calls: Vec<_> = (0..8)
            .map(|_| {
                let p = provider.clone();
                tokio::spawn(async move {
                    let token = p.bearer().await.unwrap();
                    (token, started.elapsed())
                })
            })
            .collect();
        let mut fast = 0;
        for c in calls {
            let (token, took) = c.await.unwrap();
            if took < Duration::from_millis(500) {
                assert_eq!(token, "token-1", "fast callers use the still-valid token");
                fast += 1;
            }
        }
        assert!(
            fast >= 7,
            "only the refreshing caller may wait, {fast} were fast"
        );
        assert_eq!(ep.requests.load(Ordering::SeqCst), 2, "a single refresh");
    }

    /// A failed early refresh keeps the still-valid token.
    #[tokio::test]
    async fn test_failed_early_refresh_keeps_valid_token() {
        let ep = Endpoint::start(4).await;
        let provider = ep.provider();
        assert_eq!(provider.bearer().await.unwrap(), "token-1");
        tokio::time::sleep(Duration::from_millis(2100)).await;
        *ep.fail.lock().unwrap() = true;

        assert_eq!(provider.bearer().await.unwrap(), "token-1");
    }

    /// Once expired, callers wait for one shared fetch and get the new token.
    #[tokio::test]
    async fn test_expired_token_is_fetched_once_for_all_waiters() {
        let ep = Endpoint::start(1).await;
        let provider = ep.provider();
        provider.bearer().await.unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        *ep.delay.lock().unwrap() = Duration::from_millis(300);

        let calls: Vec<_> = (0..10)
            .map(|_| {
                let p = provider.clone();
                tokio::spawn(async move { p.bearer().await.unwrap() })
            })
            .collect();
        for c in calls {
            assert_eq!(c.await.unwrap(), "token-2");
        }
        assert_eq!(ep.requests.load(Ordering::SeqCst), 2);
    }
}
