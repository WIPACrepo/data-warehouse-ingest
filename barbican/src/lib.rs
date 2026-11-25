//! Barbican - Data Warehouse Ingestion Frontend Service
//!
//! Barbican is a long-running HTTP service that provides a secure API for managing
//! inbox metadata and coordinating data ingestion operations with the Citadel backend.
//!
//! # Documentation
//!
//! For comprehensive documentation, see the [`docs`] module:
//!
//! - [`docs::architecture`](crate::docs) - System architecture and design
//! - [`docs::api-reference`](crate::docs) - Complete API documentation
//! - [`docs::state-machine`](crate::docs) - Inbox lifecycle
//! - [`docs::authentication`](crate::docs) - JWT auth and RBAC
//! - [`docs::citadel-integration`](crate::docs) - Backend coordination
//! - [`docs::configuration`](crate::docs) - Environment variables
//! - [`docs::development`](crate::docs) - Development guide
//!
//! # Architecture
//!
//! ```text
//! +-------------+      JWT      +-------------+
//! |  External   | ------------> |  Barbican   |
//! |  Clients    |               |  (Frontend) |
//! +-------------+               +------+------+
//!                                   |       ^
//!            JWT, Citadel `write` role  |       |  JWT, Barbican `citadel` role
//!            (create/publish/delete)    v       |  (*/start, progress, complete, failure)
//!                               +-------------+
//!                               |  Citadel    |
//!                               |  (Backend)  |
//!                               +------+------+
//! ```
//!
//! # Key Features
//!
//! - **Inbox Metadata Management**: CRUD operations for inbox records in MongoDB
//! - **State Machine Orchestration**: Manages inbox lifecycle through well-defined states
//! - **JWT Authentication**: Keycloak-based authentication with role authorization
//! - **Automatic Citadel Triggers**: Coordinates backend operations transparently
//! - **Progress Tracking**: Real-time updates during long-running operations
//! - **Optimistic Locking**: Prevents concurrent modification conflicts
//!
//! # API Endpoints
//!
//! ## External (Client-Facing)
//!
//! - `POST /api/v1/inbox` - Create inbox metadata
//! - `GET /api/v1/inbox/{id}` - Get inbox details
//! - `GET /api/v1/inbox` - List all inboxes
//! - `DELETE /api/v1/inbox/{id}` - Request inbox deletion
//! - `POST /api/v1/inbox/{id}/publish` - Publish inbox to warehouse
//!
//! ## Internal (Citadel Callbacks)
//!
//! - `/api/v1/inbox/{id}/create/{start,progress,complete,failure}`
//! - `/api/v1/inbox/{id}/publish/{start,progress,complete,failure}`
//! - `/api/v1/inbox/{id}/delete/{start,progress,complete,failure}`
//!
//! # Configuration
//!
//! Configuration is loaded from environment variables. See [`config::Config`]
//! for service settings and [`AuthConfig::from_env_prefixed`] (with prefix
//! `BARBICAN`) for Keycloak/JWT settings.
//!
//! # Example
//!
//! ```rust,no_run
//! use barbican::{AuthConfig, Config, serve};
//! use mongodb::Client;
//!
//! #[tokio::main]
//! async fn main() {
//!     let config = Config::from_env().expect("Failed to load configuration");
//!     // Reads BARBICAN_KEYCLOAK_URL, BARBICAN_REQUIRED_ROLES, ... (D10)
//!     let auth_config = AuthConfig::from_env_prefixed("BARBICAN")
//!         .expect("Failed to load auth configuration");
//!     let client = Client::with_uri_str(&config.mongodb_uri)
//!         .await
//!         .expect("Failed to connect to MongoDB");
//!
//!     let citadel_token =
//!         barbican::ServiceTokenSource::from_env("BARBICAN", "CITADEL", &auth_config)
//!             .expect("Invalid Citadel service-token configuration");
//!
//!     serve(client, config, auth_config, citadel_token).await;
//! }
//! ```

pub mod clients;
pub mod config;
pub mod db;
pub mod docs;
pub mod handlers;
pub mod metrics;
pub mod middleware;

#[cfg(test)]
pub mod test_utils;

#[cfg(test)]
pub mod tests;

pub use common::{
    AuthConfig, AuthError, AuthMiddlewareState, Claims, ClaimsExtractor, ConfigError, CreateInbox,
    InboxDB, InboxStatus, InboxStore, Jwk, Jwks, JwksCache, JwtValidator, MongoInboxStore,
    ServiceTokenProvider, ServiceTokenSource, auth_middleware,
};
pub use config::Config;

use crate::clients::CitadelClient;
use axum::{
    Router,
    routing::{delete, get, post},
};
use common::{db_collection, log_app_errors};
use mongodb::Collection;
use std::sync::Arc;

/// Application state shared across all handlers
#[derive(Clone)]
pub struct AppState {
    pub store: Arc<dyn InboxStore>,
    pub citadel_client: Option<CitadelClient>,
    pub config: Config,
    pub auth_state: Arc<AuthMiddlewareState>,
    pub metrics: Arc<metrics::BarbicanMetrics>,
}

impl AppState {
    /// Build the application state.
    ///
    /// `auth_state` is built by the caller (see [`serve`]) from
    /// `AuthConfig::from_env_prefixed("BARBICAN")` via
    /// [`common::build_auth_state`], so configuration errors surface at
    /// startup as a `Result` instead of a panic here.
    pub fn new(
        store: Arc<dyn InboxStore>,
        config: Config,
        auth_state: Arc<AuthMiddlewareState>,
        citadel_token: Option<Arc<common::ServiceTokenProvider>>,
    ) -> Self {
        // Without a client, create stays `active` and publish/delete return
        // 503 (handlers/trigger.rs), so make a construction failure loud.
        // Failing startup instead is a separate decision (HANDOFF.md).
        let citadel_client = match CitadelClient::new(&config, citadel_token) {
            Ok(client) => Some(client),
            Err(e) => {
                tracing::error!(
                    "Citadel client could not be created; publish/delete will return 503 \
                     until Barbican is restarted with a working configuration: {}",
                    e
                );
                None
            }
        };

        let metrics = Arc::new(
            metrics::BarbicanMetrics::new().expect("Failed to initialize Barbican metrics"),
        );
        metrics.spawn_inbox_refresh_loop(store.clone(), 30);

        Self {
            store,
            citadel_client,
            config,
            auth_state,
            metrics,
        }
    }
}

/// Barbican client role required on the internal
/// `*/{start,progress,complete,failure}` routes, in addition to `admin`.
///
/// Grant it only to Citadel's service account. It is deliberately not
/// configurable (like `admin`), and it does not grant access to the user API.
pub const INTERNAL_ROLE: &str = "citadel";

/// Create the application router with the given state
pub fn create_app(state: Arc<AppState>) -> Router {
    // External, client-facing routes — role-gated via `state.auth_state`
    // (the configured `required_roles`).
    let external_routes = Router::new()
        .route("/api/v1/inbox", post(handlers::create_inbox))
        .route("/api/v1/inbox", get(handlers::list_inboxes))
        .route("/api/v1/inbox/{id}", get(handlers::get_inbox))
        .route("/api/v1/inbox/{id}", delete(handlers::delete_inbox))
        .route("/api/v1/inbox/{id}/publish", post(handlers::publish_inbox))
        .with_state(state.clone());

    // Internal (Citadel callback) routes: gated on `INTERNAL_ROLE`, which only
    // Citadel's service account holds; `admin` also passes (REVIEW.md rev. 2,
    // B3). These routes share the public listener, so the role is the only
    // thing keeping ordinary users from fabricating inbox state.
    let internal_auth_state = Arc::new(AuthMiddlewareState {
        validator: state.auth_state.validator.clone(),
        required_roles: vec![INTERNAL_ROLE.to_string()],
        service_name: state.auth_state.service_name.clone(),
    });

    let internal_routes = Router::new()
        // Create operation
        .route(
            "/api/v1/inbox/{id}/create/start",
            post(handlers::create_start),
        )
        .route(
            "/api/v1/inbox/{id}/create/progress",
            post(handlers::create_progress),
        )
        .route(
            "/api/v1/inbox/{id}/create/complete",
            post(handlers::create_complete),
        )
        .route(
            "/api/v1/inbox/{id}/create/failure",
            post(handlers::create_failure),
        )
        // Publish operation
        .route(
            "/api/v1/inbox/{id}/publish/start",
            post(handlers::publish_start),
        )
        .route(
            "/api/v1/inbox/{id}/publish/progress",
            post(handlers::publish_progress),
        )
        .route(
            "/api/v1/inbox/{id}/publish/complete",
            post(handlers::publish_complete),
        )
        .route(
            "/api/v1/inbox/{id}/publish/failure",
            post(handlers::publish_failure),
        )
        // Delete operation
        .route(
            "/api/v1/inbox/{id}/delete/start",
            post(handlers::delete_start),
        )
        .route(
            "/api/v1/inbox/{id}/delete/progress",
            post(handlers::delete_progress),
        )
        .route(
            "/api/v1/inbox/{id}/delete/complete",
            post(handlers::delete_complete),
        )
        .route(
            "/api/v1/inbox/{id}/delete/failure",
            post(handlers::delete_failure),
        )
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            internal_auth_state,
            common::auth_middleware,
        ));

    // Apply the role-gated auth middleware to external routes
    let external_routes_with_auth = external_routes.layer(axum::middleware::from_fn_with_state(
        state.auth_state.clone(),
        common::auth_middleware,
    ));

    // Public routes (no auth required)
    let public_routes = Router::new()
        .route("/health", get(handlers::health))
        .route("/ready", get(handlers::ready))
        .with_state(state.clone());

    // Combine routes
    let router = public_routes
        .merge(external_routes_with_auth)
        .merge(internal_routes);

    // Record per-request metrics (endpoint template + method + status). Applied
    // after auth so the counter only sees requests that reached routing.
    let router = router.layer(axum::middleware::from_fn_with_state(
        state.metrics.clone(),
        metrics::record_request_metrics,
    ));

    // Add logging layer
    let router = common::router_logging_layer(
        router,
        std::time::Duration::from_secs(state.config.request_timeout_secs),
    );

    // Add error logging layer - need to use the store from state
    router
        .layer(axum::middleware::from_fn(log_app_errors))
        .with_state(state.store.clone())
}

/// Serve the application on the given address
///
/// `auth_config` is loaded by the caller with
/// `AuthConfig::from_env_prefixed("BARBICAN")` (decision D10);
/// `citadel_token` with
/// `ServiceTokenSource::from_env("BARBICAN", "CITADEL", &auth_config)`.
pub async fn serve(
    client: mongodb::Client,
    config: Config,
    auth_config: AuthConfig,
    citadel_token: Option<common::ServiceTokenSource>,
) {
    let listener = tokio::net::TcpListener::bind(&config.bind_address)
        .await
        .unwrap();
    tracing::info!("Listening on {}", listener.local_addr().unwrap());

    let collection: Collection<InboxDB> = db_collection(
        &client,
        &config.mongodb_database,
        &config.mongodb_inbox_collection,
    );

    // Ensure the unique warehouse_path index (P1.5, decision D3) so that
    // concurrent duplicate-path creates are rejected with a 409, not just the
    // fast in-process check. Idempotent; failures are logged, not fatal.
    crate::db::ensure_inbox_indexes(&collection).await;

    let store = Arc::new(MongoInboxStore::new(collection));

    let auth_state = common::build_auth_state(&auth_config, "barbican");
    let citadel_token =
        citadel_token.map(|source| Arc::new(common::ServiceTokenProvider::new(source)));
    let state = Arc::new(AppState::new(store, config, auth_state, citadel_token));
    let app = create_app(state.clone());

    // Serve Barbican's own prometheus registry on the metrics port (P4.3).
    // Citadel's metrics server renders its registry the same way; Barbican
    // previously used the plain start_metrics_server (default registry), which
    // did not include barbican_inboxes_total / barbican_api_requests_total.
    let metrics_router = metrics::metrics_router(state.metrics.clone());
    if let Err(e) =
        common::start_metrics_server_with_router(state.config.prometheus_port, metrics_router).await
    {
        tracing::error!("Failed to start metrics server: {e}");
    }

    let _ = axum::serve(listener, app)
        .with_graceful_shutdown(common::shutdown_signal())
        .await;
}
