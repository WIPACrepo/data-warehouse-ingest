//! Citadel Documentation
//!
//! This module contains comprehensive documentation for the Citadel crate.
//!
//! # Documentation Structure
//!
//! - [`README.md`](docs/README.md) - Main index with quick start and overview
//! - [`architecture.md`](docs/architecture.md) - System architecture and design
//! - [`api-reference.md`](docs/api-reference.md) - Complete API endpoint documentation
//! - [`state-machine.md`](docs/state-machine.md) - Job lifecycle and inbox state coordination
//! - [`authentication.md`](docs/authentication.md) - Roles per route and job-route (callback) security
//! - [`barbican-integration.md`](docs/barbican-integration.md) - Frontend service coordination
//! - [`configuration.md`](docs/configuration.md) - Environment variables and settings
//! - [`development.md`](docs/development.md) - Running, testing, and extending Citadel
//! - [`recursive-transfer.md`](docs/recursive-transfer.md) - Recursive transfer engine and symlink safety
//! - [`symlink-limitations.md`](docs/symlink-limitations.md) - Symlink edge cases and accepted limits
//! - [`security-considerations.md`](docs/security-considerations.md) - Threat model, hardening, and incident response
//!
//! What both services share (tokens, data model, wire types, the contract
//! between the services, tooling) is in `common/src/docs`.
//!
//! This module exists primarily to provide documentation references.
//! See the `src/docs` directory for comprehensive documentation.
