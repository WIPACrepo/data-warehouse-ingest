//! A stub Citadel HTTP server for Barbican tests.
//!
//! Publish and delete wait for Citadel's answer (D-B1.2), so handler tests
//! need something on the other end. The stub answers every trigger
//! (`POST /api/v1/inbox/{id}/{create,publish,delete}`) with a fixed status and
//! JSON body, and records the request paths it saw.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::post,
};
use serde_json::{Value, json};

use crate::{AppState, Config, clients::CitadelClient};
use common::MockInboxStore;

/// A running stub; dropped servers keep running until the test ends.
#[derive(Clone)]
pub struct StubCitadel {
    pub url: String,
    /// `"{op} {inbox_id}"` for every trigger received, in order.
    pub requests: Arc<Mutex<Vec<String>>>,
}

impl StubCitadel {
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

/// Shared stub state: recorded requests, and the fixed status + body.
type StubState = (Arc<Mutex<Vec<String>>>, StatusCode, Value);

/// Start a stub that answers every trigger with `status` and `body`.
pub async fn start_stub_citadel(status: StatusCode, body: Value) -> StubCitadel {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let shared = (requests.clone(), status, body);
    let app = Router::new()
        .route(
            "/api/v1/inbox/{id}/{op}",
            post(
                |State((reqs, status, body)): State<StubState>,
                 Path((id, op)): Path<(String, String)>| async move {
                    reqs.lock().unwrap().push(format!("{op} {id}"));
                    (status, Json(body))
                },
            ),
        )
        .with_state(shared);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    StubCitadel { url, requests }
}

/// Citadel's 202 body for a started job (`common::api::JobStartedResponse`).
pub fn job_started_body(job_type: &str, job_id: &str) -> Value {
    json!({
        "job_id": job_id,
        "inbox_id": "stub",
        "status": "running",
        "job_type": job_type,
        "message": format!("{job_type} job submitted"),
    })
}

/// Citadel's error body (`common::api::ErrorBody`).
pub fn error_body(code: &str, message: &str) -> Value {
    json!({ "error": code, "message": message })
}

/// A URL nothing listens on (connection refused).
pub async fn unreachable_url() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    url
}

/// Test state whose Citadel client points at `citadel_url` (no service
/// token, one attempt, short timeout).
pub fn create_test_state_with_citadel(
    store: Arc<MockInboxStore>,
    citadel_url: &str,
) -> Arc<AppState> {
    let config = Config {
        citadel_api_url: citadel_url.to_string(),
        citadel_api_retry_max: 1,
        citadel_api_timeout_secs: 5,
        ..Config::default()
    };
    let citadel_client = CitadelClient::new(&config, None).expect("client");
    Arc::new(AppState {
        store,
        citadel_client: Some(citadel_client),
        config,
        auth_state: super::test_auth_state(),
        metrics: Arc::new(crate::metrics::BarbicanMetrics::new().unwrap()),
    })
}
