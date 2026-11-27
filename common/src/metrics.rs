//! Prometheus metrics helpers
//!
//! The HTTP metrics helpers here build without any optional feature. The auth
//! metrics live in `crate::auth::metrics` (feature `auth`) and are re-exported
//! below so `common::metrics::AUTH_REGISTRY` etc. keep resolving.

use axum::{Router, routing::get};
use axum_prometheus::metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
use axum_prometheus::{AXUM_HTTP_REQUESTS_DURATION_SECONDS, utils::SECONDS_DURATION_BUCKETS};

use crate::error::AppError;

#[cfg(feature = "auth")]
pub use crate::auth::metrics::*;

/// Create a standalone metrics router that serves `/metrics`
pub fn metrics_app() -> Router {
    // This is the default if you use `PrometheusMetricLayer::pair`.
    let metric_handle = PrometheusBuilder::new()
        .set_buckets_for_metric(
            Matcher::Full(AXUM_HTTP_REQUESTS_DURATION_SECONDS.to_string()),
            SECONDS_DURATION_BUCKETS,
        )
        .unwrap()
        .install_recorder()
        .unwrap();
    Router::new().route("/metrics", get(|| async move { metric_handle.render() }))
}

/// Start a background metrics server on the given port
pub async fn start_metrics_server(port: u16) -> Result<(), AppError> {
    let app = metrics_app();
    start_metrics_server_with_router(port, app).await
}

/// Start a background metrics server on the given port using a custom router.
///
/// Use this when the service has its own prometheus registry (e.g. Citadel's
/// `CitadelMetrics`) and needs a `/metrics` endpoint that renders it.
pub async fn start_metrics_server_with_router(port: u16, app: Router) -> Result<(), AppError> {
    let bind_addr = format!("0.0.0.0:{port}");
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .map_err(|e| {
            AppError::InternalError(format!("Failed to bind metrics server on {bind_addr}: {e}"))
        })?;

    tracing::info!("Metrics server listening on {}", bind_addr);

    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!(error = ?e, "Metrics server failed");
        }
    });

    Ok(())
}

/// Label for unmatched requests in [`endpoint_label`].
pub const UNMATCHED_ENDPOINT: &str = "unmatched";
/// Label for non-standard methods in [`method_label`].
pub const OTHER_METHOD: &str = "other";

/// The `endpoint` label of a request: the matched route template (e.g.
/// `/api/v1/inbox/{id}`), or [`UNMATCHED_ENDPOINT`].
///
/// Never the raw path: requests are counted before authentication, so a
/// raw path would let anyone create a new time series per request
/// (`GET /x<random>`), growing memory in the service and in Prometheus
/// without bound.
pub fn endpoint_label<B>(req: &axum::http::Request<B>) -> String {
    req.extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|mp| mp.as_str().to_string())
        .unwrap_or_else(|| UNMATCHED_ENDPOINT.to_string())
}

/// The `method` label: one of the nine standard methods, else
/// [`OTHER_METHOD`] (hyper accepts any extension method, which would be
/// another unbounded label).
pub fn method_label(method: &axum::http::Method) -> &'static str {
    use axum::http::Method;
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        Method::CONNECT => "CONNECT",
        Method::PATCH => "PATCH",
        Method::TRACE => "TRACE",
        _ => OTHER_METHOD,
    }
}
