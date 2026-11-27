//! Router-level tests for job-route authentication (admin JWT *or* callback
//! secret + timestamp + nonce) and the user-route JWT gate.
//!
//! Requests that pass authentication continue into the handler and hit the
//! deliberately unreachable MongoDB, returning `database_error`. Asserting
//! that code (instead of an auth code) proves which layer accepted them.

use axum::http::StatusCode;
use axum_test::TestServer;
use chrono::Utc;
use serde_json::{Value, json};

use super::test_utils::{TEST_CALLBACK_SECRET, test_app_state};
use common::test_utils::{TestKeycloak, start_test_keycloak};

async fn server() -> (TestServer, TestKeycloak) {
    let kc = start_test_keycloak("test").await;
    let auth_state = common::build_auth_state(&kc.auth_config("citadel"), "citadel");
    let app = crate::create_app(test_app_state(auth_state).await);
    (TestServer::new(app).unwrap(), kc)
}

fn callback_body(with_replay_fields: bool) -> Value {
    let mut body = json!({ "job_id": "job-1", "status": "completed" });
    if with_replay_fields {
        body["timestamp"] = json!(Utc::now());
        body["nonce"] = json!(uuid::Uuid::new_v4().to_string());
    }
    body
}

fn progress_body(with_replay_fields: bool) -> Value {
    let mut body = json!({ "job_id": "job-1", "phase": "transferring" });
    if with_replay_fields {
        body["timestamp"] = json!(Utc::now());
        body["nonce"] = json!(uuid::Uuid::new_v4().to_string());
    }
    body
}

fn error_code(body: &str) -> String {
    serde_json::from_str::<Value>(body).unwrap()["error"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

const JOB_ROUTES: [&str; 2] = ["/api/v1/job/callback", "/api/v1/job/progress"];

fn body_for(route: &str, with_replay_fields: bool) -> Value {
    if route.ends_with("callback") {
        callback_body(with_replay_fields)
    } else {
        progress_body(with_replay_fields)
    }
}

#[tokio::test]
async fn test_job_secret_path_accepted() {
    let (server, _kc) = server().await;
    for route in JOB_ROUTES {
        let resp = server
            .post(route)
            .add_header("X-Callback-Secret", TEST_CALLBACK_SECRET)
            .json(&body_for(route, true))
            .await;
        // Auth passed; the nonce store (MongoDB) is unreachable.
        assert_eq!(error_code(&resp.text()), "database_error", "{route}");
    }
}

#[tokio::test]
async fn test_job_secret_path_wrong_secret_rejected() {
    let (server, _kc) = server().await;
    for route in JOB_ROUTES {
        let resp = server
            .post(route)
            .add_header("X-Callback-Secret", "wrong")
            .json(&body_for(route, true))
            .await;
        resp.assert_status(StatusCode::UNAUTHORIZED);
        assert_eq!(
            error_code(&resp.text()),
            "invalid_callback_secret",
            "{route}"
        );
    }
}

#[tokio::test]
async fn test_job_secret_path_requires_timestamp_and_nonce() {
    let (server, _kc) = server().await;
    for route in JOB_ROUTES {
        let resp = server
            .post(route)
            .add_header("X-Callback-Secret", TEST_CALLBACK_SECRET)
            .json(&body_for(route, false))
            .await;
        resp.assert_status(StatusCode::UNAUTHORIZED);
        assert_eq!(error_code(&resp.text()), "auth_error", "{route}");
    }
}

#[tokio::test]
async fn test_admin_jwt_accepted_without_secret_timestamp_or_nonce() {
    let (server, kc) = server().await;
    let token = kc.token("citadel", "citadel", &["admin"], 300);
    for route in JOB_ROUTES {
        let resp = server
            .post(route)
            .authorization_bearer(&token)
            .json(&body_for(route, false))
            .await;
        // Auth passed; the job lookup (MongoDB) is unreachable.
        assert_eq!(error_code(&resp.text()), "database_error", "{route}");
    }
}

#[tokio::test]
async fn test_non_admin_jwt_forbidden_even_with_valid_secret() {
    let (server, kc) = server().await;
    let token = kc.token("citadel", "citadel", &["write"], 300);
    for route in JOB_ROUTES {
        let resp = server
            .post(route)
            .authorization_bearer(&token)
            .add_header("X-Callback-Secret", TEST_CALLBACK_SECRET)
            .json(&body_for(route, true))
            .await;
        resp.assert_status(StatusCode::FORBIDDEN);
        assert_eq!(error_code(&resp.text()), "forbidden", "{route}");
    }
}

#[tokio::test]
async fn test_invalid_jwt_rejected_even_with_valid_secret() {
    let (server, kc) = server().await;
    let expired = kc.token("citadel", "citadel", &["admin"], -600);
    for token in [expired.as_str(), "not-a-jwt"] {
        for route in JOB_ROUTES {
            let resp = server
                .post(route)
                .authorization_bearer(token)
                .add_header("X-Callback-Secret", TEST_CALLBACK_SECRET)
                .json(&body_for(route, true))
                .await;
            resp.assert_status(StatusCode::UNAUTHORIZED);
            assert_eq!(error_code(&resp.text()), "auth_error", "{route}");
        }
    }
}

#[tokio::test]
async fn test_malformed_authorization_header_rejected() {
    let (server, _kc) = server().await;
    let resp = server
        .post("/api/v1/job/callback")
        .add_header("Authorization", "Basic dXNlcjpwYXNz")
        .add_header("X-Callback-Secret", TEST_CALLBACK_SECRET)
        .json(&callback_body(true))
        .await;
    resp.assert_status(StatusCode::UNAUTHORIZED);
    assert_eq!(error_code(&resp.text()), "auth_error");
}

#[tokio::test]
async fn test_user_routes_still_require_jwt() {
    let (server, _kc) = server().await;
    let resp = server
        .post("/api/v1/inbox/000000000000000000000000/create")
        .add_header("X-Callback-Secret", TEST_CALLBACK_SECRET)
        .json(&json!({ "warehouse_path": "/x" }))
        .await;
    resp.assert_status(StatusCode::UNAUTHORIZED);
    assert_eq!(error_code(&resp.text()), "auth_error");
}

/// A server whose state has **no** callback secret loaded.
async fn server_without_secret() -> (TestServer, TestKeycloak) {
    let kc = start_test_keycloak("test").await;
    let auth_state = common::build_auth_state(&kc.auth_config("citadel"), "citadel");
    let state = test_app_state(auth_state).await;
    *state.callback_secret.write().await = None;
    (TestServer::new(crate::create_app(state)).unwrap(), kc)
}

/// With no secret loaded, the secret path is closed (503), whatever the
/// caller sends. It used to let every request through.
#[tokio::test]
async fn test_job_secret_path_rejected_when_no_secret_loaded() {
    let (server, _kc) = server_without_secret().await;
    for route in JOB_ROUTES {
        for header in [None, Some(""), Some(TEST_CALLBACK_SECRET)] {
            let mut req = server.post(route).json(&body_for(route, true));
            if let Some(value) = header {
                req = req.add_header("X-Callback-Secret", value);
            }
            let resp = req.await;
            assert_eq!(
                resp.status_code(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{route} {header:?}"
            );
            assert_eq!(error_code(&resp.text()), "service_unavailable");
            assert!(resp.text().contains("callback secret"), "{}", resp.text());
        }
    }
}

/// Operators can still act on jobs with an admin JWT when no secret is
/// loaded.
#[tokio::test]
async fn test_admin_jwt_still_works_without_secret() {
    let (server, kc) = server_without_secret().await;
    let token = kc.token("citadel", "citadel", &["admin"], 300);
    for route in JOB_ROUTES {
        let resp = server
            .post(route)
            .authorization_bearer(&token)
            .json(&body_for(route, false))
            .await;
        // Auth passed; the job lookup (MongoDB) is unreachable.
        assert_eq!(error_code(&resp.text()), "database_error", "{route}");
    }
}

/// Roles are set per route group in `create_app`: `read`/`write` may read
/// jobs, only `write` may create/publish/delete, only `admin` may cancel.
/// Requests that pass the gate fail later in the handler (unreachable
/// MongoDB); only the gate's 403 is asserted.
#[tokio::test]
async fn test_user_routes_roles_per_route() {
    let (server, kc) = server().await;
    let id = "000000000000000000000000";
    let routes = [
        // (method, path, needs) where needs is "read", "write" or "admin"
        ("GET", "/api/v1/job/job-1".to_string(), "read"),
        ("GET", "/api/v1/jobs".to_string(), "read"),
        ("POST", format!("/api/v1/inbox/{id}/create"), "write"),
        ("POST", format!("/api/v1/inbox/{id}/publish"), "write"),
        ("POST", format!("/api/v1/inbox/{id}/delete"), "write"),
        ("POST", "/api/v1/job/job-1/cancel".to_string(), "admin"),
    ];
    let cases: [(&[&str], &[&str]); 4] = [
        (&[], &[]),
        (&["read"], &["read"]),
        (&["write"], &["read", "write"]),
        (&["admin"], &["read", "write", "admin"]),
    ];
    for (roles, allowed) in cases {
        let token = kc.token("citadel", "citadel", roles, 300);
        for (method, path, needs) in &routes {
            let req = match *method {
                "GET" => server.get(path),
                _ => server.post(path).json(&json!({})),
            };
            let resp = req.authorization_bearer(&token).await;
            let denied = resp.status_code() == StatusCode::FORBIDDEN
                && resp.text().contains("Missing required role");
            assert_eq!(
                denied,
                !allowed.contains(needs),
                "{roles:?} {method} {path}: {} {}",
                resp.status_code(),
                resp.text()
            );
        }
    }
}
