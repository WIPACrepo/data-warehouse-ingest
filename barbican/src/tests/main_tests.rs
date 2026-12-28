use std::sync::Arc;

use crate::{AppState, Config, create_app};
use common::test_utils::create_test_store;

#[tokio::test]
async fn test_health_endpoint() {
    let mock_store = Arc::new(create_test_store());
    let config = Config::default();

    let auth_state = crate::test_utils::test_auth_state();

    let metrics = Arc::new(crate::metrics::BarbicanMetrics::new().unwrap());

    let state = Arc::new(AppState {
        store: mock_store,
        citadel_client: None,
        config,
        auth_state,
        metrics,
    });

    let router = create_app(state);

    let server = axum_test::TestServer::new(router).unwrap();

    // Health endpoint should be accessible without auth
    let response = server.get("/health").await;
    response.assert_status_ok();
}

/// Barbican's 12 internal `*/{start,progress,complete,failure}` transition
/// routes require a valid JWT with the `citadel` role or `admin`. An unauthenticated request must get a 401 with a JSON error body
/// (D7), not a bare status code and certainly not 200.
#[tokio::test]
async fn test_internal_action_route_requires_bearer_token() {
    let mock_store = Arc::new(create_test_store());
    let config = Config::default();

    let auth_state = crate::test_utils::test_auth_state();

    let metrics = Arc::new(crate::metrics::BarbicanMetrics::new().unwrap());

    let state = Arc::new(AppState {
        store: mock_store,
        citadel_client: None,
        config,
        auth_state,
        metrics,
    });

    let router = create_app(state);
    let server = axum_test::TestServer::new(router).unwrap();

    // No Authorization header → 401, not 200/403-without-body.
    let response = server
        .post("/api/v1/inbox/000000000000000000000000/publish/start")
        .await;

    let status = response.status_code();
    assert_eq!(
        status, 401,
        "internal route must reject unauthenticated calls"
    );

    // D7: the rejection body is JSON {error, message}, not an empty shell.
    let body = response.text();
    let json: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|_| panic!("expected JSON error body, got: {body}"));
    assert_eq!(json["error"], "auth_error");
    assert!(
        json["message"].as_str().is_some_and(|m| !m.is_empty()),
        "auth_error message must be non-empty"
    );
}

/// An invalid Bearer token (not a valid JWT) is also rejected with a
/// 401 JSON body on an internal route.
#[tokio::test]
async fn test_internal_action_route_rejects_invalid_bearer_token() {
    let mock_store = Arc::new(create_test_store());
    let config = Config::default();

    let auth_state = crate::test_utils::test_auth_state();

    let metrics = Arc::new(crate::metrics::BarbicanMetrics::new().unwrap());

    let state = Arc::new(AppState {
        store: mock_store,
        citadel_client: None,
        config,
        auth_state,
        metrics,
    });

    let router = create_app(state);
    let server = axum_test::TestServer::new(router).unwrap();

    let response = server
        .post("/api/v1/inbox/000000000000000000000000/publish/start")
        .authorization_bearer("definitely.not.a.jwt")
        .await;

    let status = response.status_code();
    assert_eq!(status, 401, "invalid bearer must be rejected with 401");

    let body = response.text();
    let json: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|_| panic!("expected JSON error body, got: {body}"));
    assert_eq!(json["error"], "auth_error");
    assert!(
        json["message"].as_str().is_some_and(|m| !m.is_empty()),
        "auth_error message must be non-empty"
    );
}

/// Router state whose validator trusts a mock Keycloak, so tests can send
/// real signed tokens with chosen roles.
async fn signed_token_server() -> (axum_test::TestServer, common::test_utils::TestKeycloak) {
    let kc = common::test_utils::start_test_keycloak("test").await;
    let state = Arc::new(AppState {
        store: Arc::new(create_test_store()),
        citadel_client: None,
        config: Config::default(),
        auth_state: common::build_auth_state(&kc.auth_config("barbican"), "barbican"),
        metrics: Arc::new(crate::metrics::BarbicanMetrics::new().unwrap()),
    });
    (axum_test::TestServer::new(create_app(state)).unwrap(), kc)
}

/// POST an internal route with no body. When auth passes, the JSON extractor
/// rejects the missing body (415) before the handler touches the store.
async fn internal_status(server: &axum_test::TestServer, token: &str) -> u16 {
    server
        .post("/api/v1/inbox/000000000000000000000000/publish/complete")
        .authorization_bearer(token)
        .await
        .status_code()
        .as_u16()
}

/// Ordinary users (no role, `read`, `write`) are forbidden on the internal
/// routes; they could otherwise fabricate inbox state.
#[tokio::test]
async fn test_internal_routes_forbid_user_roles() {
    let (server, kc) = signed_token_server().await;
    for roles in [&[][..], &["read"][..], &["read", "write"][..]] {
        let token = kc.token("barbican", "barbican", roles, 300);
        assert_eq!(
            internal_status(&server, &token).await,
            403,
            "roles {roles:?} must not reach an internal route"
        );
    }
}

/// The role on another client (here Citadel's own `admin`) does not count.
#[tokio::test]
async fn test_internal_routes_ignore_other_clients_roles() {
    let (server, kc) = signed_token_server().await;
    let token = kc.token("barbican", "citadel", &["admin", "citadel"], 300);
    assert_eq!(internal_status(&server, &token).await, 403);
}

/// Citadel's service account (`citadel` role) and `admin` pass the gate.
#[tokio::test]
async fn test_internal_routes_admit_citadel_role_and_admin() {
    let (server, kc) = signed_token_server().await;
    for roles in [&[crate::INTERNAL_ROLE][..], &["admin"][..]] {
        let token = kc.token("barbican", "barbican", roles, 300);
        assert_eq!(
            internal_status(&server, &token).await,
            415,
            "roles {roles:?} must pass auth (415 = body rejected after auth)"
        );
    }
}

/// The `citadel` role is for the internal routes only; it grants nothing
/// on the user API.
#[tokio::test]
async fn test_citadel_role_cannot_use_user_api() {
    let (server, kc) = signed_token_server().await;
    let token = kc.token("barbican", "barbican", &[crate::INTERNAL_ROLE], 300);
    let status = server
        .get("/api/v1/inbox")
        .authorization_bearer(&token)
        .await
        .status_code();
    assert_eq!(status, 403);
}

/// Citadel's service token with a list `aud` (as Keycloak issues once
/// an audience mapper adds `barbican` next to `account`) reaches the
/// internal routes.
#[tokio::test]
async fn test_internal_routes_accept_list_audience() {
    let (server, kc) = signed_token_server().await;
    let token = kc.token_with_audiences(
        &["barbican", "account"],
        "barbican",
        &[crate::INTERNAL_ROLE],
        300,
    );
    assert_eq!(internal_status(&server, &token).await, 415);
}

/// Whether the role gate (not the handler) refused the request. A request
/// that passes the gate may still fail in the handler (the test store has no
/// expectations); only the gate's 403 matters here.
async fn denied_by_role(
    server: &axum_test::TestServer,
    method: &str,
    path: &str,
    token: &str,
) -> bool {
    let req = match method {
        "GET" => server.get(path),
        "POST" => server.post(path),
        "DELETE" => server.delete(path),
        other => panic!("unexpected method {other}"),
    };
    let resp = req.authorization_bearer(token).await;
    resp.status_code() == 403 && resp.text().contains("Missing required role")
}

/// Roles are set per route: `read` may only read; `write` and `admin` may
/// also create, publish and delete. (A `read` user used to pass the gate
/// on every user route, and no handler checked for `write`.)
#[tokio::test]
async fn test_user_api_roles_per_route() {
    let (server, kc) = signed_token_server().await;
    let id = "000000000000000000000000";
    let reads = [
        ("GET", "/api/v1/inbox".to_string()),
        ("GET", format!("/api/v1/inbox/{id}")),
    ];
    let writes = [
        ("POST", "/api/v1/inbox".to_string()),
        ("DELETE", format!("/api/v1/inbox/{id}")),
        ("POST", format!("/api/v1/inbox/{id}/publish")),
    ];
    // (roles, may read, may write)
    let cases: [(&[&str], bool, bool); 5] = [
        (&[], false, false),
        (&["read"], true, false),
        (&["write"], true, true),
        (&["read", "write"], true, true),
        (&["admin"], true, true),
    ];
    for (roles, may_read, may_write) in cases {
        let token = kc.token("barbican", "barbican", roles, 300);
        for (method, path) in &reads {
            assert_eq!(
                denied_by_role(&server, method, path, &token).await,
                !may_read,
                "{roles:?} {method} {path}"
            );
        }
        for (method, path) in &writes {
            assert_eq!(
                denied_by_role(&server, method, path, &token).await,
                !may_write,
                "{roles:?} {method} {path}"
            );
        }
    }
}

/// Request metrics stay bounded for unauthenticated junk: random paths are
/// all counted under `endpoint="unmatched"` and extension methods under
/// `method="other"`, never as new label values.
#[tokio::test]
async fn test_request_metrics_labels_are_bounded() {
    use prometheus::core::Collector;
    let metrics = Arc::new(crate::metrics::BarbicanMetrics::new().unwrap());
    let state = Arc::new(AppState {
        store: Arc::new(create_test_store()),
        citadel_client: None,
        config: Config::default(),
        auth_state: crate::test_utils::test_auth_state(),
        metrics: metrics.clone(),
    });
    let server = axum_test::TestServer::new(create_app(state)).unwrap();

    for i in 0..20 {
        server.get(&format!("/probe-{i}")).await;
    }
    server
        .method(axum::http::Method::from_bytes(b"BREW").unwrap(), "/health")
        .await;
    server.get("/health").await;

    let mut labels = std::collections::BTreeSet::new();
    for family in metrics.api_requests_total.collect() {
        for m in family.get_metric() {
            let get = |name: &str| {
                m.get_label()
                    .iter()
                    .find(|l| l.get_name() == name)
                    .map(|l| l.get_value().to_string())
                    .unwrap()
            };
            labels.insert((get("endpoint"), get("method")));
        }
    }
    assert!(
        labels.contains(&("unmatched".to_string(), "GET".to_string())),
        "{labels:?}"
    );
    assert!(
        labels.contains(&("/health".to_string(), "GET".to_string())),
        "{labels:?}"
    );
    assert!(
        labels.contains(&("/health".to_string(), "other".to_string())),
        "{labels:?}"
    );
    assert!(
        labels.iter().all(|(e, _)| !e.starts_with("/probe")),
        "{labels:?}"
    );
    assert!(labels.len() <= 3, "{labels:?}");
}
