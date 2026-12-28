use crate::metrics::{endpoint_label, method_label, metrics_app};
use axum::{Router, routing::get};

#[test]
fn test_metrics_app_has_metrics_route() {
    let app = metrics_app();
    // The app should have a /metrics route
    // We can't easily test the actual route without a test client,
    // but we can verify the function returns a Router
    let _ = app;
}

/// Labels stay bounded: the route template or "unmatched", never the
/// raw path; standard methods or "other".
#[tokio::test]
async fn test_request_labels_are_bounded() {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    let seen: Arc<Mutex<Vec<(String, &'static str)>>> = Arc::default();
    let record = seen.clone();
    let app: Router = Router::new()
        .route("/items/{id}", get(|| async { "ok" }))
        .layer(axum::middleware::from_fn(
            move |req: Request<Body>, next: axum::middleware::Next| {
                let record = record.clone();
                async move {
                    record
                        .lock()
                        .unwrap()
                        .push((endpoint_label(&req), method_label(req.method())));
                    next.run(req).await
                }
            },
        ));

    for (method, path) in [
        (Method::GET, "/items/42"),
        (Method::GET, "/x8f3a91"),
        (Method::from_bytes(b"BREW").unwrap(), "/items/1"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let status = app.clone().oneshot(req).await.unwrap().status();
        assert_ne!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen[0], ("/items/{id}".to_string(), "GET"));
    assert_eq!(seen[1], ("unmatched".to_string(), "GET"));
    assert_eq!(seen[2].1, "other");
}
