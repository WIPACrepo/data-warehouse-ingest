//! JWKS cache behaviour against a controllable JWKS server: refresh on an unknown `kid`, single-flight fetches, timeouts,
//! failure backoff, and bounded use of stale keys.

#[cfg(all(test, feature = "test-utils"))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
    use serde_json::{Value, json};

    use crate::auth::jwks_cache::{JwksCache, backoff_secs};
    use crate::auth::{AuthConfig, JwtValidator};
    use crate::test_utils::{sign_test_jwt, test_claims, test_signing_jwks};

    #[derive(Clone)]
    struct Server {
        body: Arc<Mutex<Value>>,
        status: Arc<Mutex<StatusCode>>,
        delay: Arc<Mutex<Duration>>,
        hits: Arc<AtomicUsize>,
        url: String,
    }

    impl Server {
        async fn start(body: Value) -> Self {
            let mut server = Server {
                body: Arc::new(Mutex::new(body)),
                status: Arc::new(Mutex::new(StatusCode::OK)),
                delay: Arc::new(Mutex::new(Duration::ZERO)),
                hits: Arc::new(AtomicUsize::new(0)),
                url: String::new(),
            };
            let app = Router::new()
                .route(
                    "/certs",
                    get(|State(s): State<Server>| async move {
                        s.hits.fetch_add(1, Ordering::SeqCst);
                        let delay = *s.delay.lock().unwrap();
                        tokio::time::sleep(delay).await;
                        let status = *s.status.lock().unwrap();
                        let body = s.body.lock().unwrap().clone();
                        (status, Json(body))
                    }),
                )
                .with_state(server.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            server.url = format!("http://{}/certs", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            server
        }
        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
        fn fail(&self) {
            *self.status.lock().unwrap() = StatusCode::INTERNAL_SERVER_ERROR;
        }
    }

    /// The JWKS client does not follow redirects: a redirect could take
    /// the fetch to plain http or to another host serving forged keys.
    #[tokio::test]
    async fn test_jwks_fetch_does_not_follow_redirects() {
        let keys = Server::start(test_signing_jwks()).await;
        let target = keys.url.clone();
        let app = Router::new().route(
            "/certs",
            get(move || {
                let target = target.clone();
                async move { axum::response::Redirect::temporary(&target) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/certs", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let cache = JwksCache::new(url, 3600);
        cache.initialize().await.unwrap(); // logs the failed fetch
        assert!(
            cache.get_jwks().await.is_err(),
            "no keys: the redirect must not be followed"
        );
        assert_eq!(keys.hits(), 0, "the redirect target was fetched");
    }

    /// A key set that does not contain the test signing key.
    fn other_keys() -> Value {
        let mut jwks = test_signing_jwks();
        jwks["keys"][0]["kid"] = json!("old-key");
        jwks
    }

    /// After key rotation, a token signed with the new key validates at
    /// once: the unknown `kid` forces a refresh (it used to wait for the
    /// refresh interval).
    #[tokio::test]
    async fn test_unknown_kid_refreshes_immediately() {
        let server = Server::start(other_keys()).await;
        let cache = Arc::new(JwksCache::new(server.url.clone(), 3600));
        cache.initialize().await.unwrap();
        assert_eq!(server.hits(), 1);

        // Keycloak rotates: the new key appears.
        *server.body.lock().unwrap() = test_signing_jwks();

        let config = AuthConfig {
            keycloak_url: "http://kc".into(),
            keycloak_realm: "r".into(),
            keycloak_client_id: "svc".into(),
            allowed_algorithms: ["RS256".to_string()].into_iter().collect(),
            jwks_refresh_secs: 3600,
            jwks_max_stale_secs: 86_400,
            leeway_ms: 0,
        };
        let validator = JwtValidator::new(cache, config.clone());
        let token = sign_test_jwt(&test_claims(&config.issuer(), "svc", "svc", &["read"], 300));
        let claims = validator
            .validate(&token)
            .await
            .expect("rotated key accepted");
        assert_eq!(claims.sub, "test-subject");
        assert_eq!(server.hits(), 2);
    }

    /// Unknown `kid`s force at most one fetch per interval.
    #[tokio::test]
    async fn test_unknown_kid_refresh_is_rate_limited() {
        let server = Server::start(other_keys()).await;
        let cache = JwksCache::new(server.url.clone(), 3600);
        cache.initialize().await.unwrap();

        cache.refresh_on_unknown_kid("made-up-1").await.ok();
        assert_eq!(server.hits(), 2);
        cache.refresh_on_unknown_kid("made-up-2").await.ok();
        cache.refresh_on_unknown_kid("made-up-3").await.ok();
        assert_eq!(
            server.hits(),
            2,
            "second forced refresh within the interval"
        );
    }

    /// The endpoint fails: the last good keys keep working, and further
    /// attempts back off instead of hitting the endpoint on every request.
    #[tokio::test]
    async fn test_stale_keys_served_with_backoff() {
        let server = Server::start(test_signing_jwks()).await;
        // Refresh interval 0: every read wants a refresh.
        let cache = JwksCache::new(server.url.clone(), 0).with_max_stale_secs(3600);
        cache.initialize().await.unwrap();
        server.fail();

        for _ in 0..5 {
            let jwks = cache.get_jwks().await.expect("stale keys served");
            assert_eq!(jwks.keys.len(), 1);
        }
        assert_eq!(server.hits(), 2, "one failed attempt, then backoff");
    }

    /// Past the stale limit, validation fails instead of using old keys.
    #[tokio::test]
    async fn test_stale_limit_is_enforced() {
        let server = Server::start(test_signing_jwks()).await;
        let cache = JwksCache::new(server.url.clone(), 0).with_max_stale_secs(0);
        cache.initialize().await.unwrap();
        server.fail();

        assert!(cache.get_jwks().await.is_err());
    }

    /// Concurrent requests on an empty cache cause a single fetch.
    #[tokio::test]
    async fn test_concurrent_refreshes_are_collapsed() {
        let server = Server::start(test_signing_jwks()).await;
        *server.delay.lock().unwrap() = Duration::from_millis(200);
        let cache = Arc::new(JwksCache::new(server.url.clone(), 3600));

        let tasks: Vec<_> = (0..20)
            .map(|_| {
                let cache = cache.clone();
                tokio::spawn(async move { cache.get_jwks().await })
            })
            .collect();
        for t in tasks {
            t.await.unwrap().expect("keys");
        }
        assert_eq!(server.hits(), 1);
    }

    /// An unknown-`kid` refresh never queues behind one already running:
    /// the second caller fails at once instead of waiting for the slow
    /// fetch.
    #[tokio::test]
    async fn test_unknown_kid_does_not_wait_for_a_running_fetch() {
        let server = Server::start(other_keys()).await;
        let cache = Arc::new(JwksCache::new(server.url.clone(), 3600));
        cache.initialize().await.unwrap();
        *server.delay.lock().unwrap() = Duration::from_millis(500);

        let first = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.refresh_on_unknown_kid("k1").await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await; // first holds the lock
        let started = Instant::now();
        assert!(cache.refresh_on_unknown_kid("k2").await.is_err());
        assert!(started.elapsed() < Duration::from_millis(200), "it waited");
        let _ = first.await.unwrap();
        assert_eq!(server.hits(), 2, "initialize + one forced fetch");
    }

    /// A stalled endpoint times out instead of hanging requests.
    #[tokio::test]
    async fn test_stalled_endpoint_times_out() {
        let server = Server::start(test_signing_jwks()).await;
        *server.delay.lock().unwrap() = Duration::from_secs(30);
        let cache =
            JwksCache::new(server.url.clone(), 3600).with_fetch_timeout(Duration::from_millis(300));

        let started = Instant::now();
        assert!(cache.get_jwks().await.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn test_backoff_doubles_up_to_a_minute() {
        let seq: Vec<i64> = (0..10).map(backoff_secs).collect();
        assert_eq!(seq, vec![0, 1, 2, 4, 8, 16, 32, 60, 60, 60]);
    }

    /// The stale limit may not be shorter than the refresh interval.
    #[test]
    fn test_max_stale_must_cover_refresh_interval() {
        let lookup = |name: &str| match name {
            "SVC_JWKS_REFRESH_SECS" => Some("120".to_string()),
            "SVC_JWKS_MAX_STALE_SECS" => Some("60".to_string()),
            "CI_TESTING" => Some("1".to_string()),
            _ => None,
        };
        let err = AuthConfig::from_lookup("SVC", lookup).unwrap_err();
        assert!(err.to_string().contains("SVC_JWKS_MAX_STALE_SECS"), "{err}");
        let ok =
            AuthConfig::from_lookup("SVC", |n| (n == "CI_TESTING").then(|| "1".into())).unwrap();
        assert_eq!(ok.jwks_max_stale_secs, 86_400);
    }

    // ---------------------------------------------------------------------
    // Nbf, ES384, and 401 vs 503 for key problems
    // ---------------------------------------------------------------------

    fn validator(server: &Server, algorithms: &[&str]) -> (JwtValidator, AuthConfig) {
        let config = AuthConfig {
            keycloak_url: "http://kc".into(),
            keycloak_realm: "r".into(),
            keycloak_client_id: "svc".into(),
            allowed_algorithms: algorithms.iter().map(|a| a.to_string()).collect(),
            jwks_refresh_secs: 3600,
            jwks_max_stale_secs: 86_400,
            leeway_ms: 0,
        };
        let cache = Arc::new(JwksCache::new(server.url.clone(), 3600));
        (JwtValidator::new(cache, config.clone()), config)
    }

    /// Only access tokens: Keycloak ID and refresh tokens (same keys,
    /// issuer and possibly audience) carry another `typ` and are refused,
    /// as is a token without `typ`.
    #[tokio::test]
    async fn test_only_access_tokens_are_accepted() {
        let server = Server::start(test_signing_jwks()).await;
        let (validator, config) = validator(&server, &["RS256"]);
        let token = |typ: Option<&str>| {
            let mut c = test_claims(&config.issuer(), "svc", "svc", &["read"], 300);
            match typ {
                Some(t) => c["typ"] = json!(t),
                None => {
                    c.as_object_mut().unwrap().remove("typ");
                }
            }
            sign_test_jwt(&c)
        };
        assert!(validator.validate(&token(Some("Bearer"))).await.is_ok());
        for typ in [Some("ID"), Some("Refresh"), None] {
            let err = validator.validate(&token(typ)).await.unwrap_err();
            assert!(
                matches!(err, crate::auth::AuthError::InvalidToken(_)),
                "{typ:?}: {err:?}"
            );
        }
    }

    /// A key published for encryption (`use: enc`) never verifies a token.
    #[tokio::test]
    async fn test_encryption_keys_are_not_used_for_signatures() {
        let mut jwks = test_signing_jwks();
        jwks["keys"][0]["use"] = json!("enc");
        let server = Server::start(jwks).await;
        let (validator, config) = validator(&server, &["RS256"]);
        let token = sign_test_jwt(&test_claims(&config.issuer(), "svc", "svc", &["read"], 300));
        let err = validator.validate(&token).await.unwrap_err();
        assert!(
            matches!(err, crate::auth::AuthError::UnknownKeyId(_)),
            "{err:?}"
        );
    }

    /// `nbf` in the future is rejected; in the past, or absent, is fine.
    #[tokio::test]
    async fn test_nbf_is_checked() {
        let server = Server::start(test_signing_jwks()).await;
        let (validator, config) = validator(&server, &["RS256"]);
        let claims = |nbf: Option<i64>| {
            let mut c = test_claims(&config.issuer(), "svc", "svc", &["read"], 300);
            if let Some(nbf) = nbf {
                c["nbf"] = json!(nbf);
            }
            sign_test_jwt(&c)
        };
        let now = chrono::Utc::now().timestamp();
        let err = validator
            .validate(&claims(Some(now + 600)))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, crate::auth::AuthError::InvalidToken(m) if m.contains("nbf")),
            "{err:?}"
        );
        assert!(validator.validate(&claims(Some(now - 600))).await.is_ok());
        assert!(validator.validate(&claims(None)).await.is_ok());
    }

    /// ES384 (P-384) tokens validate; they always failed before (only P-256
    /// keys were built).
    #[tokio::test]
    async fn test_es384_token_validates() {
        use crate::test_utils::{sign_test_jwt_es384, test_es384_jwk};
        let server = Server::start(json!({ "keys": [test_es384_jwk()] })).await;
        let (validator, config) = validator(&server, &["ES384"]);
        let token =
            sign_test_jwt_es384(&test_claims(&config.issuer(), "svc", "svc", &["read"], 300));
        let claims = validator.validate(&token).await.expect("ES384 accepted");
        assert_eq!(claims.sub, "test-subject");
    }

    /// A key whose curve does not match its algorithm is unusable: a
    /// server-side problem (503), not the caller's token (401).
    #[tokio::test]
    async fn test_curve_algorithm_mismatch_is_invalid_key() {
        let mut jwk = crate::test_utils::test_es384_jwk();
        jwk["crv"] = json!("P-256");
        let server = Server::start(json!({ "keys": [jwk] })).await;
        let cache = JwksCache::new(server.url.clone(), 3600);
        let err = cache
            .get_decoding_key(crate::test_utils::TEST_ES384_KID)
            .await
            .err()
            .expect("mismatch must fail");
        assert!(
            matches!(err, crate::auth::AuthError::InvalidKey(_)),
            "{err:?}"
        );
        assert!(err.is_server_side());
    }

    /// One mapping: token problems are 401, server-side problems 503.
    #[test]
    fn test_auth_error_status_mapping() {
        use crate::auth::AuthError as E;
        use axum::http::StatusCode as S;
        let client_side = [
            E::TokenExpired,
            E::InvalidToken("x".into()),
            E::MissingKeyId,
            E::InvalidIssuer,
            E::InvalidAudience,
            E::AlgorithmNotAllowed("x".into()),
            E::UnknownKeyId("x".into()),
        ];
        for e in client_side {
            assert_eq!(S::from(&e), S::UNAUTHORIZED, "{e:?}");
            assert!(!e.is_server_side());
        }
        let server_side = [
            E::JwksNotAvailable,
            E::JwksFetchFailed("x".into()),
            E::JwksParseFailed("x".into()),
            E::InvalidKey("x".into()),
            E::UnsupportedAlgorithm("x".into()),
            E::UnsupportedKeyType("x".into()),
            E::UnsupportedCurve("x".into()),
        ];
        for e in server_side {
            assert_eq!(S::from(&e), S::SERVICE_UNAVAILABLE, "{e:?}");
            assert!(e.is_server_side());
        }
    }

    /// Through the middleware: a token whose key Keycloak published in an
    /// unusable form gets 503 (it used to get 401).
    #[tokio::test]
    async fn test_middleware_returns_503_for_unusable_key() {
        use crate::auth::middleware::{AuthMiddlewareState, auth_middleware};
        use tower::ServiceExt;
        let mut jwk = test_signing_jwks()["keys"][0].clone();
        jwk["kty"] = json!("oct"); // a key type we cannot verify with
        let server = Server::start(json!({ "keys": [jwk] })).await;
        let (validator, config) = validator(&server, &["RS256"]);
        let state = Arc::new(AuthMiddlewareState {
            validator: Arc::new(validator),
            required_roles: vec!["read".into()],
            service_name: "svc".into(),
        });
        let app = Router::new()
            .route("/x", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(state, auth_middleware));
        let token = sign_test_jwt(&test_claims(&config.issuer(), "svc", "svc", &["read"], 300));
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/x")
                    .header("Authorization", format!("Bearer {token}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
