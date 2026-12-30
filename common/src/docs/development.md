# Workspace Development Guide

How to set up, build, check and contribute to any crate in the workspace.
What is specific to one service (its environment, binaries and test suites) is
in [Barbican development](../../../barbican/src/docs/development.md) and
[Citadel development](../../../citadel/src/docs/development.md).

In the commands below, `<crate>` is `barbican`, `citadel`, `common` or `e2e`.

## Table of Contents

- [Prerequisites](#prerequisites)
- [Workspace Structure](#workspace-structure)
- [Building](#building)
- [Running Tests](#running-tests)
- [Feature Flags](#feature-flags)
- [Code Style](#code-style)
- [Debugging](#debugging)
- [Common Issues](#common-issues)
- [Container Image](#container-image)
- [Contributing](#contributing)
- [See also](#see-also)

---

## Prerequisites

Required:

- **Rust 1.85+** (every crate uses edition 2024) with Cargo
- **MongoDB** (to run a service, and for integration tests)
- **Keycloak** (to run a service with real tokens; tests use a mock)
- **Git**

Optional: **Docker** (container image), **kubectl** (Citadel's Kubernetes
executor), **cargo-watch** (rebuild on change), **rust-analyzer** (IDE support).

```bash
# Rust toolchain
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Verify
cargo --version
rustc --version
```

---

## Workspace Structure

```
data-warehouse-ingest/
├── Cargo.toml          # Workspace configuration and all dependency versions
├── barbican/           # Frontend service
├── citadel/            # Backend service, citadel-job and citadel-mkinbox
├── common/             # Shared library (incl. `common::api` wire types)
└── e2e/                # Test-only crate: Barbican + Citadel end-to-end tests
```

Set a dependency's version in the workspace `Cargo.toml`, then reference it
from the crates that need it.

---

## Building

```bash
cargo build                                  # whole workspace
cargo build --package <crate>                # one crate
cargo build --package citadel --bin citadel-job   # one binary
cargo check --package <crate>                # compile errors only (faster)
cargo doc --package <crate> --no-deps --open # Rustdoc
cargo watch -x 'run --package barbican'      # rebuild and rerun on change
```

Binaries are in `target/debug/` or, with `--release`, `target/release/`.

---

## Running Tests

```bash
cargo test                                   # whole workspace, no services needed
cargo test --package <crate>                 # one crate
cargo test --package <crate> --lib           # unit tests only
cargo test --package <crate> <test name>     # one test
cargo test --package <crate> -- --nocapture  # show output

# Integration tests: need MongoDB
cargo test --package <crate> --features integration-tests
cargo test-integration --workspace           # alias in .cargo/config.toml

# common on its own (CI runs these too)
cargo check -p common --no-default-features
cargo test -p common --features test-utils   # with the auth and signed-token tests

# Coverage (needs cargo-tarpaulin)
cargo tarpaulin --package <crate> --out html
```

Conventions, builders, mocks and signed test tokens are in
[testing.md](testing.md).

---

## Feature Flags

| Crate | Feature | Effect |
|-------|---------|--------|
| `common` | `auth`, `test-utils`, `integration-tests` | See [testing.md](testing.md#overview) |
| `barbican` | `integration-tests` | Marker only, so the workspace alias resolves for every crate |
| `citadel` | `integration-tests` | Marker only; gates the tests in `citadel/tests/` that need MongoDB |
| `e2e` | `integration-tests` | Marker only; without it the crate compiles to nothing |

Both services depend on `common` with `auth`, and again as a
**dev-dependency** with `test-utils`. Cargo merges the features for test builds
only, so `cargo test -p <service>` sees the test utilities without a flag and
production builds do not contain `mockall`, `rsa`, `p384` or `base64` from
`test-utils`. Check with `cargo tree -p barbican --edges normal`.

---

## Code Style

```bash
cargo fmt --all                              # format
cargo fmt --all -- --check                   # check only
cargo clippy --package <crate> -- -D warnings
cargo clippy --package <crate> --fix
```

1. Log with `tracing` and structured fields:
   `tracing::info!(inbox_id = %id, "Inbox created")`.
2. Return `common::AppError` from handlers
   ([infrastructure.md](infrastructure.md#error-handling)); define other error
   types with `thiserror`.
3. Use async/await (tokio); do not block the runtime.
4. Document public items with `///`.
5. Write tests for public functions.

---

## Debugging

`RUST_LOG` sets the log filter; without it the variables in
[infrastructure.md](infrastructure.md#configuration--logging) apply.

```bash
RUST_LOG=debug cargo run --package barbican
RUST_LOG=citadel::handlers=debug,common::auth=trace cargo run --package citadel --bin citadel
```

Add a span to a handler with `tracing::instrument`:

```rust
#[instrument(skip(state, input), fields(inbox_id))]
pub async fn create_inbox(/* ... */) -> Result<AppJson<CreateInboxResponse>, AppError> {
    // ...
    tracing::Span::current().record("inbox_id", id.to_string());
}
```

---

## Common Issues

| Problem | Check |
|---------|-------|
| `401`/`503` on every authenticated request | [auth.md: Troubleshooting](auth.md#troubleshooting) |
| The service exits at startup with a configuration error | The message names the variable. Without `CI_TESTING` the service is in production mode ([run mode](auth.md#run-mode-production-by-default)) |
| "Failed to connect to MongoDB", or `/ready` reports `disconnected` | MongoDB is running (`systemctl status mongod`), `{P}_MONGODB_URI` is right, the port is reachable |
| "Address already in use" | `lsof -i :<port>`; or change `{P}_BIND_ADDRESS` / `{P}_PROMETHEUS_PORT` |
| Unexpected compile errors | `rustc --version` is 1.85+; then `cargo clean` |

---

## Container Image

The repository [`Dockerfile`](../../../Dockerfile) builds every workspace
binary (`barbican`, `citadel`, `citadel-job`, `citadel-mkinbox`) into one
image:

```bash
docker build -t data-warehouse-ingest:dev .
docker run -p 8080:8080 data-warehouse-ingest:dev barbican
```

Set `CITADEL_JOB_IMAGE` to the same tag the deployment uses.

How the build is pinned
([DD-39](../../../DESIGN_GOALS.md#dd-39-pinned-reproducible-image-builds)):

- **Base images** by tag and **multi-arch index digest**
  (`FROM rust:<version>@sha256:...`), which resolves to the native image on x86
  and ARM. Look one up with `docker buildx imagetools inspect <image:tag>` (the
  top-level `Digest`).
- **Dependencies**: every `cargo install` uses `--locked`, so the build uses
  exactly `Cargo.lock`.
- **Release version**: the `VERSION` build argument is applied by
  [`scripts/set-version.py`](../../../scripts/set-version.py) to the
  workspace's `Cargo.toml` files and `Cargo.lock`.
- **Updates** arrive as weekly grouped Dependabot PRs
  ([`.github/dependabot.yml`](../../../.github/dependabot.yml)).

---

## Contributing

1. Create a branch: `git checkout -b feature/my-feature`.
2. Make the change, with tests.
3. Run `cargo fmt --all`, `cargo clippy` and `cargo test`.
4. Update the documentation ([standards](STRUCTURE.md#documentation-standards)).
5. Open a pull request with a clear description.

Commit message format, as used for most commits:

```
[nobump] area: subject

body (optional)
```

`area` is the crate or topic, e.g. `common`, `barbican`, `citadel`, `docs`.

The release parser also accepts `type(scope): subject`, with the types `feat`,
`fix`, `docs`, `style`, `refactor`, `test` and `chore`.

---

## See also

- [testing.md](testing.md) - Test utilities and conventions
- [STRUCTURE.md](STRUCTURE.md) - Documentation standards
- [Barbican development](../../../barbican/src/docs/development.md)
- [Citadel development](../../../citadel/src/docs/development.md)
- [e2e tests](../../../e2e/README.md)
