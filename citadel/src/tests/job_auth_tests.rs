//! Router-level tests for job-route authentication (admin JWT *or* the
//! job's signature + timestamp + nonce) and the user-route JWT gate.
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

/// A request to `route` with `body` (exact bytes), signed with the key of
/// the body's job under `master`, as `citadel-job` sends it.
fn signed(server: &TestServer, route: &str, body: &Value, master: &str) -> axum_test::TestRequest {
    signed_as(
        server,
        route,
        body,
        master,
        body["job_id"].as_str().unwrap(),
    )
}

/// As [`signed`], but with the key of job `key_job_id`.
fn signed_as(
    server: &TestServer,
    route: &str,
    body: &Value,
    master: &str,
    key_job_id: &str,
) -> axum_test::TestRequest {
    use crate::jobs::job_key::{SIGNATURE_HEADER, derive_job_key, sign_request};
    let bytes = serde_json::to_vec(body).unwrap();
    let key = derive_job_key(master, key_job_id);
    server
        .post(route)
        .add_header(SIGNATURE_HEADER, sign_request(&key, "POST", route, &bytes))
        .content_type("application/json")
        .bytes(bytes.into())
}

fn assert_bad_signature(resp: &axum_test::TestResponse, what: &str) {
    resp.assert_status(StatusCode::UNAUTHORIZED);
    assert_eq!(
        error_code(&resp.text()),
        "invalid_callback_signature",
        "{what}"
    );
}

#[tokio::test]
async fn test_signed_job_request_accepted() {
    let (server, _kc) = server().await;
    for route in JOB_ROUTES {
        let resp = signed(&server, route, &body_for(route, true), TEST_CALLBACK_SECRET).await;
        // Auth passed; the nonce store (MongoDB) is unreachable.
        assert_eq!(error_code(&resp.text()), "database_error", "{route}");
    }
}

/// Architecture decision 25: a job cannot act for another job. A request
/// about job-1 signed with job-2's key (what a compromised job-2 pod has) is
/// refused, as are a key under another master and a missing signature.
#[tokio::test]
async fn test_job_cannot_act_for_another_job() {
    let (server, _kc) = server().await;
    for route in JOB_ROUTES {
        let body = body_for(route, true);
        let resp = signed_as(&server, route, &body, TEST_CALLBACK_SECRET, "job-2").await;
        assert_bad_signature(&resp, &format!("{route}: other job's key"));

        let resp = signed(&server, route, &body, "another-master").await;
        assert_bad_signature(&resp, &format!("{route}: other master"));

        let resp = server.post(route).json(&body).await;
        assert_bad_signature(&resp, &format!("{route}: unsigned"));
    }
}

/// The signature covers the exact body (job id, status, timestamp, nonce)
/// and the path: changing either after signing is refused.
#[tokio::test]
async fn test_signature_covers_body_and_path() {
    use crate::jobs::job_key::{SIGNATURE_HEADER, derive_job_key, sign_request};
    let (server, _kc) = server().await;
    let key = derive_job_key(TEST_CALLBACK_SECRET, "job-1");
    let body = callback_body(true);
    let signature = sign_request(
        &key,
        "POST",
        "/api/v1/job/callback",
        &serde_json::to_vec(&body).unwrap(),
    );

    let mut changed = body.clone();
    changed["status"] = json!("failed");
    let resp = server
        .post("/api/v1/job/callback")
        .add_header(SIGNATURE_HEADER, signature.clone())
        .json(&changed)
        .await;
    assert_bad_signature(&resp, "changed body");

    let resp = server
        .post("/api/v1/job/progress")
        .add_header(SIGNATURE_HEADER, signature)
        .content_type("application/json")
        .bytes(serde_json::to_vec(&body).unwrap().into())
        .await;
    assert_bad_signature(&resp, "other path");
}

#[tokio::test]
async fn test_signed_job_request_requires_timestamp_and_nonce() {
    let (server, _kc) = server().await;
    for route in JOB_ROUTES {
        let resp = signed(
            &server,
            route,
            &body_for(route, false),
            TEST_CALLBACK_SECRET,
        )
        .await;
        resp.assert_status(StatusCode::UNAUTHORIZED);
        assert_eq!(error_code(&resp.text()), "auth_error", "{route}");
    }
}

#[tokio::test]
async fn test_admin_jwt_accepted_without_signature_timestamp_or_nonce() {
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
async fn test_non_admin_jwt_forbidden_even_with_valid_signature() {
    let (server, kc) = server().await;
    let token = kc.token("citadel", "citadel", &["write"], 300);
    for route in JOB_ROUTES {
        let resp = signed(&server, route, &body_for(route, true), TEST_CALLBACK_SECRET)
            .authorization_bearer(&token)
            .await;
        resp.assert_status(StatusCode::FORBIDDEN);
        assert_eq!(error_code(&resp.text()), "forbidden", "{route}");
    }
}

#[tokio::test]
async fn test_invalid_jwt_rejected_even_with_valid_signature() {
    let (server, kc) = server().await;
    let expired = kc.token("citadel", "citadel", &["admin"], -600);
    for token in [expired.as_str(), "not-a-jwt"] {
        for route in JOB_ROUTES {
            let resp = signed(&server, route, &body_for(route, true), TEST_CALLBACK_SECRET)
                .authorization_bearer(token)
                .await;
            resp.assert_status(StatusCode::UNAUTHORIZED);
            assert_eq!(error_code(&resp.text()), "auth_error", "{route}");
        }
    }
}

#[tokio::test]
async fn test_malformed_authorization_header_rejected() {
    let (server, _kc) = server().await;
    let resp = signed(
        &server,
        "/api/v1/job/callback",
        &callback_body(true),
        TEST_CALLBACK_SECRET,
    )
    .add_header("Authorization", "Basic dXNlcjpwYXNz")
    .await;
    resp.assert_status(StatusCode::UNAUTHORIZED);
    assert_eq!(error_code(&resp.text()), "auth_error");
}

#[tokio::test]
async fn test_user_routes_still_require_jwt() {
    let (server, _kc) = server().await;
    let resp = signed(
        &server,
        "/api/v1/inbox/000000000000000000000000/create",
        &json!({ "job_id": "job-1", "warehouse_path": "/x" }),
        TEST_CALLBACK_SECRET,
    )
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

/// With no secret loaded, the signed path is closed (503), whatever the
/// caller sends.
#[tokio::test]
async fn test_job_signed_path_rejected_when_no_secret_loaded() {
    let (server, _kc) = server_without_secret().await;
    for route in JOB_ROUTES {
        let body = body_for(route, true);
        for resp in [
            server.post(route).json(&body).await,
            signed(&server, route, &body, TEST_CALLBACK_SECRET).await,
        ] {
            assert_eq!(
                resp.status_code(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{route}"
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
