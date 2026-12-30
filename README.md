# data-warehouse-ingest

Data warehouse ingestion services.

**Rust Version Requirement**: 1.85+ (edition 2024)

![Architecture Diagram](whiteboard_mvp.jpg)

## Quick Navigation

System-wide design goals, requirements, design decisions and known gaps:
[DESIGN_GOALS.md](DESIGN_GOALS.md).

| Component | Documentation | API Reference | Architecture |
|-----------|---------------|---------------|--------------|
| Barbican (Frontend) | [Docs](barbican/src/docs/README.md) | [API](barbican/src/docs/api-reference.md) | [Architecture](barbican/src/docs/architecture.md) |
| Citadel (Backend) | [Docs](citadel/src/docs/README.md) | [API](citadel/src/docs/api-reference.md) | [Architecture](citadel/src/docs/architecture.md) |
| Common (Shared Lib) | [Docs](common/src/docs/README.md) | [Wire types](common/src/docs/api.md) | [Overview](common/src/docs/overview.md) |
| End-to-end tests | [README](e2e/README.md) | N/A | N/A |

## Project Overview

This is a Rust workspace containing three crates, plus a test-only crate:

- **Barbican**: User-facing frontend service managing inbox metadata.
- **Citadel**: Backend service controlling protected data areas. Ships two
  binaries — `citadel` (long-running HTTP service) and `citadel-job` (one-shot
  job executor, using Kubernetes in production).
- **Common**: Shared library with data models, the Barbican ↔ Citadel wire
  types (`common::api`), storage abstractions, and infrastructure utilities.
- **e2e** (test-only, `publish = false`): end-to-end tests that run Barbican
  and Citadel together. Neither service depends on the other; only this
  crate sees both. See [e2e/README.md](e2e/README.md).

Both services share the `common` crate via workspace dependencies.

## Build & Development

Requires **Rust 1.85+** (every crate uses edition 2024). MongoDB is needed at
runtime and for the integration tests; Kubernetes for Citadel's job executor in
production.

```bash
cargo build                         # all crates
cargo test                          # no services needed
cargo test-integration --workspace  # needs MongoDB
```

Setup, single-crate commands, feature flags, code style, the container image
and contributing: [Development Guide](common/src/docs/development.md). Test
utilities and conventions: [Testing Guide](common/src/docs/testing.md).

## Architecture

Both services are coordinated around the shared `common` crate: Barbican
exposes the user-facing inbox API, and Citadel performs the protected-area
operations behind the scenes.

See detailed architecture docs:

- [Barbican Architecture](barbican/src/docs/architecture.md)
- [Citadel Architecture](citadel/src/docs/architecture.md)
- [Common Overview](common/src/docs/overview.md)

## Barbican

A user frontend for writing files to the Citadel.

MVP: An API allowing limited operations:

| Method | Path | Description |
| ------ | ---- | ----------- |
| `POST` | `/api/v1/inbox` | Create a new inbox |
| `GET`  | `/api/v1/inbox/[id]` | Get info on inbox |
| `DELETE` | `/api/v1/inbox/[id]` | Delete inbox |
| `POST` | `/api/v1/inbox/[id]/publish` | Publish inbox to data warehouse |

### Creating an Inbox

Creating an inbox takes various parameters:

* Destination (optional; a named warehouse area, default `BARBICAN_DEFAULT_DESTINATION`)
* Final data warehouse path (within the destination)
* Estimated size
* Expected lifetime of inbox
* Should data be archived via LTA?
  * If so, which sites to archive the data at

Additional metadata may be added here in the future.

> Note: if an existing inbox exists for the specified data warehouse path
> in the same destination, the new request is rejected — the fast in-process
> check returns `400`, and the unique `{destination, warehouse_path}` index
> (`uniq_destination_warehouse_path`, created at startup) turns a concurrent race or soft-deleted duplicate into a
> `409 Conflict`.

### Using an Inbox

Once an inbox has been created, files can be uploaded to it via normal methods.

An inbox is exclusive to a single user, and will not allow group writes.

### Publishing an Inbox

When all data has been uploaded to an inbox and it is ready to be moved into
the data warehouse, the publish action will instruct the Citadel to proceed.
Barbican waits until Citadel has **started** the publish job, then answers
`202` with the job id; the inbox is then `publishing`. If Citadel refuses
(e.g. its queue is full: `429`), that error is returned and the inbox is
unchanged ([call sequence](common/src/docs/service-integration.md#operation-flows)).

The transfer itself is asynchronous and takes some time. The inbox status is
updated as it progresses.

When publishing completes, the inbox is left in the `Published` state, which
is final: `DELETE /api/v1/inbox/{id}` is allowed only from `ready` or
`failed`, so a published inbox is not deleted, automatically or through the
API. See [Barbican State Machine](barbican/src/docs/state-machine.md).

See full documentation: [Barbican Docs](barbican/src/docs/README.md)

## Citadel

Controls the protected data areas of the data warehouse. This is a backend
service that should not be called by users.

Some available operations:
1. Create a temporary inbox for new data.
2. Move data from an inbox into a protected area.
3. Delete / cleanup an inbox.
4. Inform a file catalog of the newly controlled files.
5. Inform the Long Term Archive of new data that should be archived.

Citadel provides two binaries:

- `citadel`: Long-running HTTP service.
- `citadel-job`: One-shot job executor for file transfers (uses Kubernetes in production).

See full documentation: [Citadel Docs](citadel/src/docs/README.md)

## Common Library

The `common` crate provides shared types and utilities:

- Inbox data model (`InboxDB`, `InboxStatus`, `InboxProgress`, `InboxError`)
- Storage abstraction (`InboxStore` trait)
- Error handling (`AppError`, `AppJson`)
- Infrastructure utilities (logging, metrics, shutdown signals)
- JWT/Keycloak authentication behind the `auth` feature (`AuthConfig`,
  `build_auth_state`, `auth_middleware`) — see [Authentication](common/src/docs/auth.md)

See full documentation: [Common Docs](common/src/docs/README.md)

## Configuration

Key environment variables by service:

- **Barbican**: See [Configuration](barbican/src/docs/configuration.md)
- **Citadel**: See [Configuration](citadel/src/docs/configuration.md)
- **Common**: See [Infrastructure](common/src/docs/infrastructure.md)
  (logging: `LOG_LEVEL`, `HTTP_LOG_LEVEL`, `THIRD_PARTY_LOG_LEVEL`)

### Authentication Variables

Both services read the same Keycloak and service-token settings, each under its
own prefix (`BARBICAN_`, `CITADEL_`):
[variables](common/src/docs/auth.md#environment-variables),
[service tokens](common/src/docs/auth.md#service-to-service-tokens),
[production and testing mode](common/src/docs/auth.md#run-mode-production-by-default).

## CI/CD

The CI pipeline (`.github/workflows/ci.yaml`) runs:
`cargo machete`, `cargo fmt -- --check`, `cargo clippy -- --deny warnings`,
`cargo verify-project`, `cargo doc --no-deps`, `cargo build`,
`cargo check -p common --no-default-features`, `cargo test -p common`,
`cargo test-integration`, and `cargo tarpaulin`
(with a `mongo:8.0` service container for tests).

## Health & Readiness Endpoints

| Service | Health | Readiness |
|---------|--------|-----------|
| Barbican | `GET /health` | `GET /ready` |
| Citadel | `GET /health` | `GET /ready` |

## Contributing

See [AGENTS.md](AGENTS.md) for development conventions and the
[Development Guide](common/src/docs/development.md#contributing) for the process.

## Additional Resources

- [Barbican State Machine](barbican/src/docs/state-machine.md)
- [Citadel State Machine](citadel/src/docs/state-machine.md)
- [Citadel Recursive Transfer](citadel/src/docs/recursive-transfer.md)
- [Citadel Security Considerations](citadel/src/docs/security-considerations.md)
- [Citadel Symlink Limitations](citadel/src/docs/symlink-limitations.md)
- [Common Data Model](common/src/docs/models.md)
- [Common Authentication](common/src/docs/auth.md)
- [Barbican ↔ Citadel Integration](common/src/docs/service-integration.md)
