//! JWKS cache behaviour against a controllable JWKS server (REVIEW.md rev. 2,
//! B18): refresh on an unknown `kid`, single-flight fetches, timeouts,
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
            required_roles: vec!["read".into()],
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
}
