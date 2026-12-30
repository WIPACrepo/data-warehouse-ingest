use axum::Router;
use axum::response::{IntoResponse, Response};
use std::time::Duration;
use tower_http::{catch_panic::CatchPanicLayer, timeout::TimeoutLayer, trace::TraceLayer};
use tracing::info_span;

/// Turn a panic inside a handler into a JSON `500`.
///
/// Without this, a panicking handler dropped the connection with no
/// response. The panic message is logged, not returned.
fn panic_response(panic: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let detail = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("non-string panic payload");
    tracing::error!("Request handler panicked: {}", detail);
    crate::AppError::InternalError("Internal server error".to_string()).into_response()
}

/// Router logging, timeout and panic layers: tracing spans, a request
/// timeout, and a JSON `500` instead of a dropped connection when a handler
/// panics.
///
/// `request_timeout` must exceed the longest request a service serves. It
/// used to be a fixed 10 s, which cut off Barbican's publish/delete (they wait
/// for Citadel) and Citadel's trigger routes (they wait for Barbican's
/// `*/start`) while the operation still started; each service now passes its
/// configured `{P}_REQUEST_TIMEOUT_SECS`.
pub fn router_logging_layer<T>(router: Router<T>, request_timeout: Duration) -> Router<T>
where
    T: std::clone::Clone + std::marker::Send + 'static + std::marker::Sync,
{
    router.layer((
        TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<axum::body::Body>| {
            let method = req.method();
            let uri = req.uri();

            // axum automatically adds this extension.
            let matched_path = req
                .extensions()
                .get::<axum::extract::MatchedPath>()
                .map(|matched_path| matched_path.as_str());

            info_span!("request", %method, %uri, matched_path)
        }),
        // Graceful shutdown will wait for outstanding requests to complete. Add a timeout so
        // requests don't hang forever.
        // 504, not 500: the request did not finish in time, but the work
        // may still complete (trigger routes run it in a detached task).
        TimeoutLayer::with_status_code(axum::http::StatusCode::GATEWAY_TIMEOUT, request_timeout),
        CatchPanicLayer::custom(panic_response),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    #[test]
    fn router_logging_layer_applies_layers() {
        // Build a minimal router and apply the logging layer.
        // This is a compile-time check that `router_logging_layer` accepts a generic Router<T>
        // and returns a Router<T> with TraceLayer + TimeoutLayer applied.
        let handler = || async { "ok" };
        let base: Router<()> = Router::new().route("/ping", get(handler));
        let layered = router_logging_layer(base, Duration::from_secs(10));

        // Verify the layered router still compiles and is a Router.
        let _: Router<()> = layered;
    }

    /// A panicking handler returns a JSON 500 instead of dropping the
    /// connection.
    #[tokio::test]
    async fn panicking_handler_returns_json_500() {
        use tower::ServiceExt;
        async fn boom() -> &'static str {
            panic!("handler bug")
        }
        let app = router_logging_layer(
            Router::<()>::new().route("/boom", get(boom)),
            Duration::from_secs(10),
        );
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/boom")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "internal_error");
        assert!(!json["message"].as_str().unwrap().contains("handler bug"));
    }

    /// The request timeout is the one passed in, not a fixed 10 s.
    #[tokio::test]
    async fn request_timeout_is_configurable() {
        use tower::ServiceExt;
        async fn slow() -> &'static str {
            tokio::time::sleep(Duration::from_millis(300)).await;
            "done"
        }
        let call = |timeout| async move {
            router_logging_layer(Router::<()>::new().route("/slow", get(slow)), timeout)
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/slow")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        };
        assert_eq!(
            call(Duration::from_millis(100)).await,
            axum::http::StatusCode::GATEWAY_TIMEOUT
        );
        assert_eq!(
            call(Duration::from_secs(2)).await,
            axum::http::StatusCode::OK
        );
    }
}
