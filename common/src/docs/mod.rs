//! Common Documentation
//!
//! This module contains comprehensive documentation for the `common` crate —
//! the shared library used by the Barbican (frontend) and Citadel (backend)
//! services of the data warehouse ingestion system.
//!
//! # Documentation Structure
//!
//! - [`README.md`](docs/README.md) - Main index with overview and quick start
//! - [`overview.md`](docs/overview.md) - How `common` fits into the architecture
//! - [`models.md`](docs/models.md) - Shared data model (inboxes, statuses, progress)
//! - [`api.md`](docs/api.md) - Barbican ↔ Citadel wire types (`common::api`, DD-8)
//! - [`infrastructure.md`](docs/infrastructure.md) - Shared utilities (config, db, error, metrics, middleware)
//! - [`auth.md`](docs/auth.md) - JWT/Keycloak auth: prefixed `AuthConfig`, `build_auth_state` (DD-28)
//! - [`service-integration.md`](docs/service-integration.md) - The Barbican ↔ Citadel contract
//! - [`development.md`](docs/development.md) - Workspace setup, build, test, contributing
//! - [`testing.md`](docs/testing.md) - Test utilities and conventions
//!
//! # Related Documentation
//!
//! - [`barbican`](../../barbican/src/docs/README.md) - Frontend service documentation
//! - [`citadel`](../../citadel/src/docs/README.md) - Backend service documentation

// This module exists primarily to provide documentation references.
// See the `src/docs` directory for comprehensive documentation.
