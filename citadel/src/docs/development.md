# Development Guide

How to run, test and extend Citadel. Setup, build commands, code style, common
problems, the container image and the contribution process are the same for
every crate: see the [Workspace Development Guide](../../../common/src/docs/development.md).

## Table of Contents

- [Binaries](#binaries)
- [Running Locally](#running-locally)
- [`citadel-job` Worker](#citadel-job-worker)
- [Testing](#testing)
- [Code Style](#code-style)
- [Adding New Features](#adding-new-features)
- [Deployment](#deployment)

---

## Binaries

| Binary | Purpose |
|--------|---------|
| `citadel` | HTTP service |
| `citadel-job` | One-shot transfer worker |
| `citadel-mkinbox` | Setuid helper that gives a new inbox directory to its user |

```bash
cargo build --package citadel                       # all of them
cargo build --package citadel --bin citadel-job     # one
```

---

## Running Locally

### Environment Setup

Set `CITADEL_JOB_EXECUTOR=mock` so no Kubernetes cluster is required, and
`CI_TESTING=1` for testing mode (Citadel runs in production mode otherwise,
which requires a Keycloak URL and Barbican client credentials):

```bash
export CI_TESTING=1
export CITADEL_BIND_ADDRESS=127.0.0.1:8081
export CITADEL_PROMETHEUS_PORT=9090
export CITADEL_INBOX_BASE_PATH=./data/inboxes
export CITADEL_DESTINATIONS=warehouse=./data/protected   # mock executor; must match BARBICAN_DESTINATIONS
export CITADEL_MONGODB_URI=mongodb://localhost:27017
export CITADEL_MONGODB_DATABASE=data_warehouse
export CITADEL_KEYCLOAK_URL=http://localhost:8080
export CITADEL_KEYCLOAK_REALM=data-warehouse
export CITADEL_KEYCLOAK_CLIENT_ID=citadel
export CITADEL_JOB_EXECUTOR=mock
export CITADEL_BARBICAN_API_URL=http://localhost:8080
export CITADEL_JOB_CALLBACK_SECRET_FILE=./dev/callback-secret   # master for per-job keys; required, Citadel exits without it
# mkdir -p dev && head -c 32 /dev/urandom | base64 > dev/callback-secret
# Service token for Barbican (without one Barbican rejects Citadel's calls)
export CITADEL_BARBICAN_CLIENT_ID=citadel
export CITADEL_BARBICAN_CLIENT_SECRET=...           # or CITADEL_BARBICAN_SERVICE_TOKEN_FILE (dev only)
export RUST_LOG=info,citadel=debug
```

### Run the Service

```bash
# From the workspace root
cargo run --package citadel --bin citadel
```

The service is now listening on `http://127.0.0.1:8081`.

- `GET /health` → liveness
- `GET /ready` → readiness (requires MongoDB)
- `GET /metrics` → on the metrics port (default 9090)

### Verify Endpoints

```bash
# Health (public)
curl http://127.0.0.1:8081/health

# Ready (checks MongoDB)
curl http://127.0.0.1:8081/ready

# Metrics
curl http://127.0.0.1:9090/metrics

# A protected endpoint without a token → 401
curl -i http://127.0.0.1:8081/api/v1/jobs
```

---

## `citadel-job` Worker

`citadel-job` performs the actual file transfer and reports back. It can be exercised directly for storage testing:

```bash
# Create a test inbox
mkdir -p /tmp/citadel-test/inbox
echo "hello" > /tmp/citadel-test/inbox/a.txt

# The job's own key: HMAC-SHA256(master, "citadel job key v1\0" || JOB_ID), hex.
# Same as citadel::jobs::job_key::derive_job_key(master, job_id).
printf 'citadel job key v1\0%s' test-1 \
  | openssl dgst -sha256 -hmac "$(cat ./dev/callback-secret)" | awk '{print $NF}' \
  > /tmp/citadel-test/job-key && chmod 600 /tmp/citadel-test/job-key

# Run the worker (JOB_ID, JOB_TYPE, INBOX_ID, INBOX_PATH, WAREHOUSE_PATH required)
JOB_ID=test-1 \
JOB_TYPE=publish_inbox \
INBOX_ID=507f1f77bcf86cd799439011 \
INBOX_PATH=/tmp/citadel-test/inbox \
WAREHOUSE_PATH=/tmp/citadel-test/protected/example \
CITADEL_CALLBACK_URL=http://127.0.0.1:8081/api/v1/job/callback \
CITADEL_JOB_KEY_FILE=/tmp/citadel-test/job-key \
CITADEL_TRANSFER_PARALLELISM=4 \
CITADEL_TRANSFER_CHUNK_SIZE_MB=16 \
  cargo run --package citadel --bin citadel-job
```

The worker:
1. Loads config from the environment (including `CITADEL_PROTECTED_BASE_PATH`, its destination path set per job by the executor, and the `CITADEL_INBOX_*` security settings)
2. Runs `storage::transfer::transfer_files` (integrity scan → recursive symlink-safe collect → parallel copy+verify → atomic commit → delete sources)
3. Sends a callback with the result, signed with its key (`X-Citadel-Signature`)
4. Exits `0` on success / `1` on failure

---

## Testing

### Running Tests

```bash
cargo test --package citadel                                # no services needed
cargo test --package citadel --features integration-tests   # needs MongoDB
```

Test layout, shared utilities and other options are in
[common: Testing](../../../common/src/docs/testing.md) and
[common: Running Tests](../../../common/src/docs/development.md#running-tests).

### Current State

- `mockall` and `axum-test` are available as dev-dependencies for unit tests
- A full unit-test suite lives in [`src/tests/`](../tests/) with helpers in `src/tests/test_utils/`
- The **recursive transfer engine** has a dedicated suite (`tests::recursive_transfer_tests`) covering symlink loops, external symlinks, depth/count limits, error thresholds, atomic rollback, and cleanup — all pure filesystem tests (no services), gated `#[cfg(unix)]` because they use symlinks

### Router-Level Auth Tests

`citadel::create_app(AppState) -> Router` builds the real router, so auth wiring is tested end to end with `axum-test` ([`tests/job_auth_tests.rs`](../tests/job_auth_tests.rs)):

- `common::test_utils::start_test_keycloak` serves a JWKS for an RSA key **generated at runtime** (no key in the repository) and signs test JWTs with chosen roles/audience.
- `tests::test_utils::test_app_state` uses `UNREACHABLE_MONGO_URI` (port 1, 200 ms server selection). A request that passes authentication reaches MongoDB and fails with `database_error` — asserting that code proves auth passed, without a running database.
- Covered: signed worker request accepted, a job's signature rejected for another job, signature bound to body and path, missing `timestamp`/`nonce`, no master loaded (`503`; admin JWT still works), admin JWT without signature, non-admin (`403`) / invalid (`401`) JWT rejected even with a valid signature, malformed header, and user routes still requiring a JWT.
- End to end: [`tests/job_signing.rs`](../../tests/job_signing.rs) (`integration-tests`, MongoDB) runs the real `citadel-job` with its own key (accepted) and with another job's key (refused).

Related unit suites: `compensate_tests` (compensation against `MockInboxTransitioner`; job update swallowed) and `barbican_client_tests` (service token attached, refresh-and-retry on `401` against a stub Barbican).

### MongoDB Integration Tests

[`citadel/tests/compensation.rs`](../../tests/compensation.rs) checks the start sequence's failure handling against a recording `InboxTransitioner`:
- an executor submission failure calls `publish_failure` and takes the job out of the in-flight quota;
- a definite `*_start` rejection (404/409/422) removes the job row and passes the status through;
- an ambiguous `*_start` failure keeps the job, marks it `failed` and calls `*_failure`.

It needs MongoDB:

```bash
cargo test -p citadel --test compensation --features integration-tests
```

### Cross-Service (End-to-End) Tests

See the test-only [`e2e/`](../../../e2e/README.md) crate.

### Transfer Test Suite

```bash
# Run just the recursive-transfer tests
cargo test --package citadel --lib recursive_transfer_tests

# A single scenario
cargo test --package citadel --lib test_directory_symlink_loop_detected
```

The suite builds real inbox/warehouse trees in `tempfile::TempDir`s and
exercises the full `storage::transfer::transfer_files` path. When adding a
scenario:

1. Build the fixture tree **before** calling `transfer_files` (in
   production the job takes ownership of the inbox first, so the user can
   no longer change it mid-run; see `storage::ownership`).
2. Create symlinks with `std::os::unix::fs::symlink` (relative targets are
   fine and more realistic).
3. Override only the config knobs under test via `cfg.inbox.*` (the
   `TestFixture` gives security-hardened defaults).
4. On **failure**, assert: the specific error variant is present
   (`TransferError::TransferFailed { errors, .. }`), the inbox is untouched
   (use `fs::symlink_metadata`, **not** `Path::exists` — the latter follows
   links and reports `false` for broken symlinks), and no `*.citadel-*`
   temp dirs leaked into the protected base.
5. On **success**, assert the warehouse structure/content, `total_bytes`,
   and that the inbox directory was removed.

### Security Testing Procedures

The symlink-security behaviors are unit-testable without any network:

```bash
# Symlink loop (dir link back to ancestor)
mkdir -p /tmp/sec/inbox/sub
ln -s /tmp/sec/inbox /tmp/sec/inbox/sub/loop          # active-chain loop

# Chain cycle (a -> b -> a)
ln -s /tmp/sec/inbox/b /tmp/sec/inbox/a
ln -s /tmp/sec/inbox/a /tmp/sec/inbox/b               # visited-link loop

# External symlink (default deny)
ln -s /etc/hostname /tmp/sec/inbox/ext                # rejected unless allowed

# Symlink farm (same inode, many links)
for i in 1 2 3 4 5; do ln -s /tmp/sec/inbox/target /tmp/sec/inbox/link$i; done

# Invalid target (traversal)
ln -s ../../etc/passwd /tmp/sec/inbox/traverse        # InvalidSymlinkTarget
```

Run each against `transfer_files` with `pre_transfer_integrity_scan` both
on and off, and confirm: the correct `TransferError` variant, a matching
`SecurityAuditEvent`, an `error_type` metric increment (no paths in
labels), the warehouse left clean, and the inbox untouched. See
[Security Considerations](security-considerations.md) for the full threat
model and the runbook for investigating a real violation.

---

## Code Style

The [workspace rules](../../../common/src/docs/development.md#code-style) apply. In Citadel also:

- Return `crate::error::Result<T>` from fallible operations (`crate::error` re-exports `common::AppError`).
- Use `tokio::sync::{Semaphore, RwLock}` for shared state, and prefer `Arc<T>` in `AppState` (it derives `Clone`).

---

## Adding New Features

### Example: New Job Type

**1. Add the variant** in [`src/jobs/types.rs`](../jobs/types.rs):

```rust
pub enum JobType {
    PublishInbox { inbox_id, notify_catalog, notify_lta },
    DeleteInbox { inbox_id },
    // New: MyNewOperation { inbox_id }
}
```

**2. Reuse the start sequence**: add a `JobOp` variant in [`src/handlers/job_start.rs`](../handlers/job_start.rs) (job type, `job_type.type` tag, queue limit) and call `start_job(state, JobOp::MyNew, inbox_id)` from the handler. It inserts the `JobDB`, enforces the in-flight quota, calls Barbican `*_start`, submits to the executor, handles start failures (rollback vs. compensation), and runs detached so a client disconnect cannot interrupt it. Add a `CITADEL_QUEUE_<TYPE>_RATE_LIMIT` setting if it needs its own limit.

**3. Add a handler** in [`src/handlers/`](../handlers/) and register the route in [`src/main.rs`](../main.rs).

**4. Handle it in the callback** in [`src/handlers/job_callback.rs`](../handlers/job_callback.rs) if it has terminal semantics.

**5. Write tests** (new `src/tests/` module).

**6. Update docs**: [`api-reference.md`](api-reference.md), [`state-machine.md`](state-machine.md), and [`README.md`](README.md) table of contents.

### Example: New Configuration

Add the field to `CitadelConfig` in [`src/config.rs`](../config.rs), a default, and an env override in `from_env`. Then add it to the [Configuration](configuration.md) reference.

---

## Deployment

### Docker

See [common: Container Image](../../../common/src/docs/development.md#container-image). Without a cluster, use `CITADEL_JOB_EXECUTOR=mock`.

### Kubernetes (planned)

- The service is intended to run as a Deployment with `/health` and `/ready` probes
- Jobs are executed as Kubernetes Jobs in `CITADEL_KUBE_NAMESPACE`
- The callback (master) secret is mounted as a file from a Kubernetes Secret into the Citadel pod only; each job pod gets just its own key from a per-job Secret `citadel-job-{job_id}-key` (needs `create`/`patch`/`delete` on `secrets` in the job namespace); `CITADEL_BARBICAN_CLIENT_SECRET` is injected as an env var via `env.valueFrom.secretKeyRef` (rotation = pod restart)
- Callback endpoint is intended to be restricted by a NetworkPolicy (deployment-level, not yet wired)

### Health Checks

```bash
curl http://127.0.0.1:8081/health     # liveness
curl http://127.0.0.1:8081/ready      # readiness (MongoDB)
curl http://127.0.0.1:9090/metrics    # Prometheus
```

---

*See also:*
- [Workspace Development Guide](../../../common/src/docs/development.md) - Setup, build, style, contributing
- [Architecture](architecture.md) - System design
- [Configuration](configuration.md) - Environment variables
