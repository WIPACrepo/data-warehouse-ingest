//! `BarbicanClient` service-token behaviour against a stub Barbican.

use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::State, http::HeaderMap, http::StatusCode, routing::post};
use mongodb::bson::oid::ObjectId;

use crate::config::CitadelConfig;
use crate::integrations::barbican::BarbicanClient;
use common::test_utils::{TEST_CLIENT_SECRET, create_test_inbox_with_id, start_test_keycloak};
use common::{SecretString, ServiceTokenProvider, ServiceTokenSource};

#[derive(Clone, Default)]
struct Stub {
    /// Authorization headers seen, in order.
    seen: Arc<Mutex<Vec<Option<String>>>>,
    /// Number of initial requests to answer with 401.
    reject_first: usize,
}

async fn start_stub(reject_first: usize) -> (String, Stub) {
    let stub = Stub {
        reject_first,
        ..Stub::default()
    };
    let app = Router::new()
        .route(
            "/api/v1/inbox/{id}/create/start",
            post(|State(st): State<Stub>, headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_string());
                let n = {
                    let mut seen = st.seen.lock().unwrap();
                    seen.push(auth);
                    seen.len()
                };
                if n <= st.reject_first {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                Ok(Json(create_test_inbox_with_id(ObjectId::new(), "x", 0)))
            }),
        )
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, stub)
}

async fn client(barbican_url: &str) -> (BarbicanClient, common::test_utils::TestKeycloak) {
    let kc = start_test_keycloak("test").await;
    let provider = ServiceTokenProvider::new(ServiceTokenSource::ClientCredentials {
        token_url: kc.auth_config("x").token_url(),
        client_id: "citadel".into(),
        client_secret: SecretString::new(TEST_CLIENT_SECRET),
    });
    let config = CitadelConfig {
        barbican_api_url: barbican_url.to_string(),
        barbican_api_retry_max: 0,
        barbican_api_retry_backoff_ms: 1,
        ..CitadelConfig::default()
    };
    let client = BarbicanClient::new(config).with_token_provider(Arc::new(provider));
    (client, kc)
}

#[tokio::test]
async fn test_sends_bearer_token() {
    let (url, stub) = start_stub(0).await;
    let (client, _kc) = client(&url).await;
    client
        .create_start(&ObjectId::new(), "job-1")
        .await
        .unwrap();
    let seen = stub.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].as_deref().unwrap().starts_with("Bearer "),
        "{seen:?}"
    );
}

#[tokio::test]
async fn test_401_refreshes_token_and_retries_once() {
    let (url, stub) = start_stub(1).await;
    let (client, kc) = client(&url).await;
    client
        .create_start(&ObjectId::new(), "job-1")
        .await
        .unwrap();
    let seen = stub.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "exactly one retry");
    assert_ne!(seen[0], seen[1], "retry must use a fresh token");
    assert_eq!(
        kc.token_requests.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}

#[tokio::test]
async fn test_persistent_401_is_an_error_without_looping() {
    let (url, stub) = start_stub(usize::MAX).await;
    let (client, _kc) = client(&url).await;
    let err = client
        .create_start(&ObjectId::new(), "job-1")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("401"), "{err}");
    // retry_max = 0: one attempt + one token-refresh retry.
    assert_eq!(stub.seen.lock().unwrap().len(), 2);
}

// ---------------------------------------------------------------------------
// Retry / circuit-breaker classification (REVIEW.md B6)
// ---------------------------------------------------------------------------

/// A stub Barbican whose `publish/start` always answers `status` with a
/// `common::api::ErrorBody`, counting requests.
async fn start_status_stub(status: StatusCode) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/api/v1/inbox/{id}/publish/start",
            post(
                move |State(hits): State<Arc<std::sync::atomic::AtomicUsize>>| async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (
                        status,
                        Json(common::api::ErrorBody {
                            error: "some_code".into(),
                            message: "stub detail".into(),
                        }),
                    )
                },
            ),
        )
        .with_state(hits.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, hits)
}

/// A client with `retry_max` retries, 1 ms backoff and no service token.
fn plain_client(barbican_url: &str, retry_max: u32) -> BarbicanClient {
    BarbicanClient::new(CitadelConfig {
        barbican_api_url: barbican_url.to_string(),
        barbican_api_retry_max: retry_max,
        barbican_api_retry_backoff_ms: 1,
        ..CitadelConfig::default()
    })
}

fn hits(counter: &std::sync::atomic::AtomicUsize) -> usize {
    counter.load(std::sync::atomic::Ordering::SeqCst)
}

/// 4xx rejections: one request, a typed error carrying Barbican's message,
/// and the breaker stays closed even after many of them.
#[tokio::test]
async fn test_4xx_is_typed_not_retried_and_never_trips_breaker() {
    use common::AppError;
    // (Barbican status, check on the resulting error)
    type Case = (StatusCode, fn(&AppError) -> bool);
    let cases: [Case; 5] = [
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            |e| matches!(e, AppError::InvalidStateTransition(m) if m == "stub detail"),
        ),
        (StatusCode::NOT_FOUND, |e| {
            matches!(e, AppError::InboxNotFound(_))
        }),
        (StatusCode::CONFLICT, |e| matches!(e, AppError::Conflict(_))),
        (StatusCode::BAD_REQUEST, |e| {
            matches!(e, AppError::BadGateway(_))
        }),
        // B3: a 403 most likely means the missing Barbican `citadel` role.
        (
            StatusCode::FORBIDDEN,
            |e| matches!(e, AppError::BadGateway(m) if m.contains("'citadel'")),
        ),
    ];
    for (status, is_expected) in cases {
        let (url, counter) = start_status_stub(status).await;
        let client = plain_client(&url, 3);
        // More calls than the breaker threshold (retry_max = 3).
        for _ in 0..5 {
            let err = client
                .publish_start(&ObjectId::new(), "job-1")
                .await
                .unwrap_err();
            assert!(is_expected(&err), "{status}: unexpected {err:?}");
        }
        assert_eq!(
            hits(&counter),
            5,
            "{status}: one request per call, no retries"
        );
    }
}

/// 5xx is retried `retry_max` times, then counts toward the breaker; after
/// `barbican_breaker_threshold` such failures (independent of the retry
/// count, B25) the breaker is open and calls fail fast without reaching
/// Barbican.
#[tokio::test]
async fn test_5xx_is_retried_and_trips_breaker() {
    let (url, counter) = start_status_stub(StatusCode::SERVICE_UNAVAILABLE).await;
    let client = BarbicanClient::new(CitadelConfig {
        barbican_api_url: url.clone(),
        barbican_api_retry_max: 1,
        barbican_api_retry_backoff_ms: 1,
        barbican_breaker_threshold: 2,
        ..CitadelConfig::default()
    });

    for call in 1..=2 {
        let err = client
            .publish_start(&ObjectId::new(), "job-1")
            .await
            .unwrap_err();
        assert!(matches!(err, common::AppError::BadGateway(_)), "{err:?}");
        assert_eq!(
            hits(&counter),
            2 * call,
            "1 attempt + retry_max (1) retries"
        );
    }

    // Threshold 2 reached: now open.
    let err = client
        .publish_start(&ObjectId::new(), "job-1")
        .await
        .unwrap_err();
    assert!(
        matches!(err, common::AppError::ServiceUnavailable(_)),
        "{err:?}"
    );
    assert_eq!(hits(&counter), 4, "open breaker must not send");
}

/// 429 is retryable (Barbican is overloaded, not refusing).
#[tokio::test]
async fn test_429_is_retried() {
    let (url, counter) = start_status_stub(StatusCode::TOO_MANY_REQUESTS).await;
    let client = plain_client(&url, 2);
    client
        .publish_start(&ObjectId::new(), "job-1")
        .await
        .unwrap_err();
    assert_eq!(hits(&counter), 3, "1 attempt + 2 retries");
}
