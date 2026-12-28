pub mod handlers;

#[cfg(test)]
pub mod test_utils;

#[cfg(test)]
pub mod tests;

#[cfg(test)]
pub use common::MockInboxStore;
pub use common::{CreateInbox, InboxDB, InboxStatus, InboxStore, MongoInboxStore};

use axum::{
    Router,
    middleware::from_fn,
    routing::{delete, get, post},
};
use common::{db_collection, log_app_errors};
use mongodb::Collection;
use std::sync::Arc;

/// Create the application router with the given store
pub fn create_app(store: Arc<dyn InboxStore>) -> Router {
    let mut router = Router::new()
        .route("/api/v1/inbox", post(handlers::create_inbox))
        .route("/api/v1/inbox/{id}", get(handlers::get_inbox))
        .route("/api/v1/inbox/{id}", delete(handlers::delete_inbox))
        .route("/api/v1/inbox/{id}/publish", post(handlers::publish_inbox));
    router = common::router_logging_layer(router, std::time::Duration::from_secs(10));
    router.layer(from_fn(log_app_errors)).with_state(store)
}

/// Serve the application on the given address
pub async fn serve(client: mongodb::Client, db_name: &str, bind_address: &str) {
    let listener = tokio::net::TcpListener::bind(bind_address).await.unwrap();
    tracing::info!("Listening on {}", listener.local_addr().unwrap());
    let collection: Collection<InboxDB> = db_collection(&client, db_name, "inbox");
    let store = Arc::new(MongoInboxStore::new(collection));
    let _ = axum::serve(listener, create_app(store))
        .with_graceful_shutdown(common::shutdown_signal())
        .await;
}
