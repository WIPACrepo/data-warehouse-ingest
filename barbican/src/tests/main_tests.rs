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

/// Router state whose validator trusts a mock Keycloak, so tests can send
/// real signed tokens with chosen roles.
async fn signed_token_server() -> (axum_test::TestServer, common::test_utils::TestKeycloak) {
    let kc = common::test_utils::start_test_keycloak("test").await;
    let state = Arc::new(AppState {
        store: Arc::new(create_test_store()),
        config: Config::default(),
        auth_state: common::build_auth_state(&kc.auth_config("barbican"), "barbican"),
        metrics: Arc::new(crate::metrics::BarbicanMetrics::new().unwrap()),
    });
    (axum_test::TestServer::new(create_app(state)).unwrap(), kc)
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
/// also create. (A `read` user used to pass the gate
/// on every user route, and no handler checked for `write`.)
#[tokio::test]
async fn test_user_api_roles_per_route() {
    let (server, kc) = signed_token_server().await;
    let id = "000000000000000000000000";
    let reads = [
        ("GET", "/api/v1/inbox".to_string()),
        ("GET", format!("/api/v1/inbox/{id}")),
    ];
    let writes = [("POST", "/api/v1/inbox".to_string())];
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
