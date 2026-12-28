//! Citadel - Backend service for protected data area management
//!
//! So far only the privileged storage helpers: [`storage::mkinbox`] (the
//! setuid `citadel-mkinbox` binary) and [`storage::ownership`].

pub mod storage;

#[cfg(test)]
pub mod tests;
