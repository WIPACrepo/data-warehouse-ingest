# Common Crate Overview

This document explains how the `common` crate fits into the data warehouse ingestion system, the ownership boundary it respects, what it provides, and how the two services consume it.

## Table of Contents

- [Role in the Architecture](#role-in-the-architecture)
- [Ownership Boundary](#ownership-boundary)
- [What `common` Provides](#what-common-provides)
- [Module-by-Module Overview](#module-by-module-overview)
- [How the Services Consume `common`](#how-the-services-consume-common)
- [Dependencies & Policy](#dependencies--policy)
- [Design Principles](#design-principles)
- [See also](#see-also)

---

## Role in the Architecture

The data warehouse ingestion system has two services:

- [**Barbican**](../../../barbican/src/docs/README.md) — the user-facing frontend that manages **inbox metadata** (CRUD) and orchestrates lifecycle operations.
- [**Citadel**](../../../citadel/src/docs/README.md) — the backend that controls the **protected data areas** (file creation, transfer, deletion, job execution) and notifies downstream systems.

Barbican and Citadel must agree on a single vocabulary for inboxes: what an inbox is, what states it can be in, how progress is reported, and how errors are shaped. If these types drifted between the two services, coordination (state transitions, job callbacks, shared MongoDB collections) would break silently.

`common` exists to **prevent that drift**. It is a workspace library crate (declared in the root `Cargo.toml` as `common = { path = "common" }`) that both services depend on, and it contains only the shared types and utilities — no service business logic.

```
barbican/  ──┐
citadel/  ──┤──> depend on `common` (shared types + utilities)
common/   ──┘
```

---

## Ownership Boundary

Even though `common` is shared, it intentionally stays out of the business rules:

| Concern | Owned by | Where |
|---------|----------|-------|
| Inbox metadata CRUD & state machine | **Barbican** | `barbican/src/handlers`, `barbican/src/docs/state-machine.md` |
| Physical file operations & job execution | **Citadel** | `citadel/src/storage`, `citadel/src/jobs` |
| Shared data model (types, statuses, progress) | **`common`** | `common/src/models.rs` |
| Barbican ↔ Citadel JSON bodies (wire contract) | **`common`** | `common/src/api.rs` |
| Storage abstraction & MongoDB adapter | **`common`** | `common/src/traits.rs`, `common/src/adapters.rs` |
| Error contract & HTTP plumbing | **`common`** | `common/src/error.rs`, `common/src/middleware.rs`, etc. |
| JWT validation, auth config parsing, role middleware | **`common`** (feature `auth`) | `common/src/auth/` |
| Auth env-var namespace (`BARBICAN_*` / `CITADEL_*`) and route-level role policy | **Each service** | `barbican/src/main.rs`, `citadel/src/main.rs`, `barbican/src/lib.rs` |

The rule of thumb: **if both services need it, it belongs in `common`; if only one service needs it, it belongs in that service.** This is why, for example, JWT validation and auth-config parsing live in `common/src/auth/` (both services need identical behavior), while each service chooses its own env-var prefix and decides which routes require which roles (decision D10, see [auth.md](auth.md)).

---

## What `common` Provides

### 1. The Shared Data Model

The single source of truth for the inbox:

- `InboxDB` — the persisted MongoDB document
- `InboxStatus` — the 8-state lifecycle shared by both services
- `InboxProgress` — progress reporting for long-running operations
- `InboxError` — failure information recorded on an inbox
- `CreateInbox` — the request payload for creating an inbox

Documented in detail in [models.md](models.md).

The JSON bodies the two services send each other (trigger requests and
responses, `*/start|progress|complete|failure` requests, and the shared
`ErrorBody`) live in `common::api`, so a shape mismatch is a compile error.
See [api.md](api.md).

`common::warehouse` holds the `warehouse_path` rules both services apply:
`relative_warehouse_path` (the path under the
warehouse root; plain segments only, no `.`/`..`, no `.citadel-` (reserved,
`RESERVED_INFIX`), not empty) and
`canonical_warehouse_path` (the single stored spelling, `/a/b`), plus the
nesting rules between inboxes, within one destination:
`conflict_filter(destination, path)` (one MongoDB filter for every inbox
of that destination that blocks a new path: the same path ever, an open inbox above
or below it, a published inbox below it), `conflict_message`,
`ancestor_paths` and `descendant_regex` (an anchored, escaped prefix regex).
Barbican validates, canonicalises and checks conflicts at create; Citadel validates at publish and
builds the job's target `{destination path}/{relative}` for the inbox's
destination (Citadel architecture decision 28).

### 2. The Storage Abstraction

- `InboxStore` trait — the async interface handlers depend on (ping/insert/find/count/update/delete)
- `MongoInboxStore` — the MongoDB-backed implementation
- `MockInboxStore` — generated by `mockall::automock`, only under `cfg(test)` or the `test-utils` feature (so `mockall` is not in production dependency graphs)

Documented in [infrastructure.md](infrastructure.md).

### 3. Error Handling

- `AppError` — the unified error enum with HTTP status mapping
- `AppJson` — a JSON extractor/response wrapper that formats rejections consistently
- `log_app_errors` — middleware hook for error logging

### 4. Infrastructure Utilities

- `db_setup`, `db_database`, `db_collection` — MongoDB client/database/collection helpers
- `logging_setup` — `tracing`/`tracing-subscriber` initialization with env-var filter control
- `shutdown_signal` — graceful shutdown (SIGINT/SIGTERM)
- `router_logging_layer(router, timeout)` — `tower-http` trace + request timeout + panic → JSON 500
- `metrics_app`, `endpoint_label`, `method_label`, `start_metrics_server` — Prometheus metrics

### 5. Authentication (feature `auth`)

- `AuthConfig::from_env_prefixed(prefix)` / `AuthConfig::from_lookup(prefix, lookup)` — parse `{PREFIX}_KEYCLOAK_*` etc.
- `build_auth_state(&config, service_name)` — JWKS cache + validator + `AuthMiddlewareState`
- `auth_middleware`, `Claims`, `ClaimsExtractor`, `JwtValidator`, `JwksCache`
- `ServiceTokenSource`, `ServiceTokenProvider`, `SecretString` — outgoing service-to-service tokens (Citadel ↔ Barbican)
- Auth Prometheus metrics (`auth/metrics.rs`), re-exported as `common::metrics::*` and `common::init_auth_metrics`

Documented in [auth.md](auth.md).

### 6. Test Utilities

- `InboxBuilder`, `CreateInboxBuilder` — builder pattern for fixtures
- Fixture/helper functions (`create_test_inbox`, `create_test_store`, ...)
- `MockInboxStore` (re-exported from the crate root under `cfg(test)` / `test-utils`)
- With `test-utils`: auth mocks (`mock_jwks`, `generate_test_token`) and real RS256 and ES384 signing with run-time generated keys (`sign_test_jwt`, `sign_test_jwt_es384`, `test_claims`, `start_test_keycloak`)

The `test_utils` module itself is compiled only under `cfg(test)` or the `test-utils` feature.

Documented in [testing.md](testing.md).

---

## Module-by-Module Overview

```
common/src/
├── lib.rs               # Public API surface (re-exports the shared types)
├── adapters.rs          # MongoInboxStore: MongoDB InboxStore implementation
├── api.rs               # Barbican ↔ Citadel wire types + ErrorBody (D-B1.5)
├── auth/                # (feature `auth`) AuthConfig, build_auth_state, JWKS, validator, middleware,
│                        #   service_token (peer Bearer tokens), metrics (auth Prometheus metrics)
├── config.rs            # logging_setup, shutdown_signal
├── db.rs                # db_setup, db_database, db_collection
├── error.rs             # AppError, AppJson, log_app_errors
├── metrics.rs           # metrics_app, endpoint_label, method_label, start_metrics_server (+ re-exports auth metrics under `auth`)
├── middleware.rs        # router_logging_layer (trace + 10s timeout)
├── models.rs            # InboxDB, InboxStatus, InboxProgress, InboxError, CreateInbox
├── traits.rs            # InboxStore trait (+ MockInboxStore via mockall, test/test-utils only)
├── test_utils/          # Builders, fixtures, helpers (cfg(test) or feature `test-utils`)
│   ├── mod.rs
│   ├── auth_mock.rs     # (feature `test-utils`) mock JWKS, runtime RSA key, signed tokens, mock Keycloak
│   ├── builders.rs      # InboxBuilder, CreateInboxBuilder
│   ├── fixtures.rs      # create_test_inbox, create_test_store, create_test_request, ...
│   └── helpers.rs       # create_default_test_inbox, assert_inboxes_equal_*, ...
├── tests/               # Unit tests (per-module, mirroring src/)
│   ├── mod.rs
│   ├── adapters_tests.rs
│   ├── auth/            # (feature `auth`) config/middleware/claims/JWKS/service-token tests
│   ├── config_tests.rs
│   ├── db_tests.rs
│   ├── error_tests.rs
│   ├── metrics_tests.rs
│   └── models_tests.rs
├── tests/db_tests.rs    # Integration tests (feature: integration-tests)
└── docs/                # This documentation directory
```

---

## How the Services Consume `common`

### Barbican

Barbican re-exports and uses `common` heavily:

```rust
// barbican/src/lib.rs
pub use common::{
    AuthConfig, AuthError, AuthMiddlewareState, Claims, ClaimsExtractor, ConfigError, CreateInbox,
    InboxDB, InboxStatus, InboxStore, Jwk, Jwks, JwksCache, JwtValidator, MongoInboxStore,
    auth_middleware,
};
```

In handlers it uses `common::AppError`, `common::AppJson`, `common::InboxDB`, `common::InboxProgress`, `common::InboxStatus`, and `common::InboxError`. In `main.rs` it uses `common::{db_setup, logging_setup, start_metrics_server}` and loads auth with `AuthConfig::from_env_prefixed("BARBICAN")`; `serve` builds the middleware state with `common::build_auth_state`. Its `/ready` probe calls `InboxStore::ping`. The router is wrapped with `common::router_logging_layer(...)` and `common::log_app_errors`, and the server shuts down via `common::shutdown_signal()`.

Barbican is the **writer** of inbox metadata: it creates `InboxDB` documents, performs state transitions, and persists progress — all through the `InboxStore` abstraction (in production, `MongoInboxStore`).

### Citadel

Citadel is the physical operator. It reads the shared model and works against the same MongoDB collection:

```rust
// citadel/src/db.rs
pub fn inboxes_collection(client: &Client, config: &CitadelConfig) -> Collection<common::models::InboxDB>
```

It uses `common::models::InboxDB` in its integrations (`barbican.rs`, `catalog.rs`, `lta.rs`) whenever it fetches or passes around inbox metadata. Citadel reads inbox metadata directly from the shared MongoDB `inboxes` collection (using `common::db::db_collection`), but transitions inbox state **only** through the Barbican API. Both services share the same `InboxStatus` vocabulary and `InboxDB` shape via `common`. Its `main.rs` loads auth with `AuthConfig::from_env_prefixed("CITADEL")` and `build_auth_state(&auth_config, "citadel")`.

### The Shared MongoDB Collection

Because `` `common` `` defines a single `InboxDB` type and both services connect to the same `inboxes` collection through the same MongoDB helpers, a document written by Barbican can be read by Citadel (and vice versa) with no transformation layer.

---

## Dependencies & Policy

`common` depends on shared workspace dependencies (declared in the root `Cargo.toml` `[workspace.dependencies]`):

- `axum`, `axum-prometheus` — HTTP, router, metrics
- `mongodb` — database (BSON types come from its `mongodb::bson` re-export; there is no direct `bson` dependency)
- `serde`, `serde_json` — serialization
- `tokio`, `tower-http`, `tracing`, `tracing-subscriber` — async, middleware, logging
- `async-trait`, `chrono`, `futures-util`, `reqwest`, `thiserror` — async traits, time, streams, HTTP client (JWKS, service tokens), errors
- Optional, feature `auth`: `jsonwebtoken`, `prometheus`, `once_cell`
- Optional, feature `test-utils` (implies `auth`): `mockall`, `rsa` (feature `getrandom`), `p384` (feature `pkcs8`), `base64`
- Dev-dependencies: `mockall` (for `cfg(test)` mocks), `tower`

Features (none on by default): `auth`; `test-utils` (= `auth` + mocks/keygen); `integration-tests` (implies `test-utils`, gates `common/tests/`). The crate builds with `--no-default-features` and `cargo test -p common` runs standalone; CI checks both.

Per the workspace `AGENTS.md`:

- Package versions are set in the workspace `Cargo.toml`, then referenced from workspace packages/libraries.
- Each crate keeps its own `src/tests/` directory with `test_utils/`.
- Integration tests requiring services (e.g., MongoDB) live in `tests/` and are gated behind the `integration-tests` feature flag.

> **Policy note:** `common` should not pull in service-specific logic (filesystem operations, job executors). JWT handling is shared by both services and therefore lives here, but behind the optional `auth` feature; test-only crates (`mockall`, `rsa`, `p384`, `base64`) are optional and only enabled by `test-utils`. Keeping the dependency surface small keeps the shared library easy to reason about and fast to compile.

---

## Design Principles

1. **Single Source of Truth** — the inbox model and status set exist in exactly one place.
2. **Abstraction over Infrastructure** — code depends on `InboxStore`, not MongoDB, enabling fast unit tests.
3. **Consistent Error Contract** — `AppError` maps every failure to an HTTP status uniformly.
4. **Ownership by Need** — shared concerns live here; single-service concerns live in the service.
5. **Leverage the Workspace** — deps are shared; `common` is just another workspace member, not a published crate.

---

## See also

- [README.md](README.md) - Main index and quick start
- [models.md](models.md) - The shared data model
- [api.md](api.md) - Barbican ↔ Citadel wire types
- [infrastructure.md](infrastructure.md) - Shared utilities
- [testing.md](testing.md) - Test utilities and conventions
- [auth.md](auth.md) - Authentication configuration (D10)
- [Barbican Documentation](../../../barbican/src/docs/README.md) - Frontend service
- [Citadel Documentation](../../../citadel/src/docs/README.md) - Backend service
