//! Tests for the auth module

#[cfg(test)]
pub mod claims_tests;
#[cfg(test)]
pub mod config_tests;
mod identity_tests;
#[cfg(test)]
pub mod jwks_cache_tests;
#[cfg(test)]
pub mod jwt_validator_tests;
#[cfg(test)]
pub mod middleware_tests;
mod service_token_tests;
mod signed_token_tests;
