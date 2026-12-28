//! Common - Shared library for the data warehouse ingestion system
//!
//! `common` is a workspace library crate shared by the two services of the data
//! warehouse ingestion system:
//!
//! - [**Barbican**](../barbican/index.html) - user-facing frontend that manages inbox metadata
//! - [**Citadel**](../citadel/index.html) - backend that controls protected data areas
//!
//! It defines the shared inbox data model, the storage abstraction, unified error
//! handling, and a set of infrastructure utilities (config/logging, database
//! helpers, metrics, and HTTP middleware) so the services never drift apart.
//!
//! # Key Exports
//!
//! - **Wire types**: [`api`] — every Barbican↔Citadel JSON body
//! - **Warehouse paths**: [`warehouse`] — `warehouse_path` validation and canonical form
//! - **Models**: [`CreateInbox`], [`InboxDB`], [`InboxError`], [`InboxProgress`], [`InboxStatus`]
//! - **Storage**: [`InboxStore`] trait, [`MongoInboxStore`] adapter
//! - **Errors**: [`AppError`], [`AppJson`], [`log_app_errors`]
//! - **Infrastructure**: [`db_collection`], [`db_setup`], [`logging_setup`], [`shutdown_signal`],
//!   [`metrics_app`], [`endpoint_label`], [`method_label`], [`start_metrics_server`], [`router_logging_layer`]

pub mod adapters;
pub mod api;
pub mod config;
pub mod db;
pub mod error;
pub mod ids;
pub mod metrics;
pub mod middleware;
pub mod models;
#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;
pub mod traits;
pub mod warehouse;

pub use adapters::MongoInboxStore;
pub use config::{logging_setup, shutdown_signal};
pub use db::{db_collection, db_database, db_setup, db_setup_with_shutdown};
pub use error::{AppError, AppJson, log_app_errors};
pub use metrics::{
    endpoint_label, method_label, metrics_app, start_metrics_server,
    start_metrics_server_with_router,
};
pub use middleware::router_logging_layer;
pub use models::{CreateInbox, InboxDB, InboxError, InboxOwner, InboxProgress, InboxStatus};
pub use traits::InboxStore;

#[cfg(any(test, feature = "test-utils"))]
pub use traits::MockInboxStore;

#[cfg(test)]
mod tests;
