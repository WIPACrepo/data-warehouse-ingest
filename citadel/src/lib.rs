//! Citadel - Backend service for protected data area management
//!
//! The HTTP service itself is not wired up yet; this crate holds its building
//! blocks.

pub mod config;
pub mod db;
pub mod error;
pub mod integrations;
pub mod jobs;
pub mod metrics;
pub mod models;
pub mod secret_reloader;
pub mod storage;

#[cfg(test)]
pub mod tests;

pub use config::CitadelConfig;
pub use error::{AppError, Result};
