# Citadel Architecture

This document describes the system architecture, component relationships, and module structure of the Citadel service. The reasons behind the design are in [Design Decisions](../../../DESIGN_GOALS.md#8-design-decisions).

## Table of Contents

- [System Overview](#system-overview)
- [High-Level Architecture](#high-level-architecture)
- [Component Flow](#component-flow)
- [Binaries](#binaries)
- [Module Structure](#module-structure)
- [Data Flow](#data-flow)
- [Implementation Status](#implementation-status)
- [Scalability Considerations](#scalability-considerations)
- [Security Architecture](#security-architecture)

---

## System Overview

**Citadel** is the backend service in the data warehouse ingestion system. It controls the protected data areas of the data warehouse and is not meant to be called by end users — user-facing traffic flows through [Barbican](../../../barbican/src/docs/README.md) (the frontend).

### Primary Responsibilities

1. **Inbox Directory Management**: Create temporary inbox directories for inbox metadata
2. **File Transfers**: Move data from inboxes into protected areas (copy-verify-then-delete-all)
3. **Cleanup**: Delete / clean up inbox directories after successful transfer
4. **Job Orchestration**: Run transfers asynchronously as jobs via a pluggable executor
5. **Downstream Notifications**: Notify the file catalog and the Long Term Archive (LTA)
6. **Barbican Coordination**: Transition inbox state strictly through the Barbican API

### Ownership Boundary

Barbican owns inbox metadata and state; Citadel owns the directories (inbox base path and destination paths, [DD-23](../../../DESIGN_GOALS.md#dd-23-named-destinations-and-a-volume-catalog)), the `jobs` collection and the callback nonces. See [common: Ownership](../../../common/src/docs/service-integration.md#ownership).

---------|-------|-------|
| Inbox metadata CRUD | Barbican | Single source of truth for inbox state |
| Inbox MongoDB writes | Barbican | Citadel never writes to the inbox collection directly |
| Inbox reads | Both | Citadel reads metadata from the shared MongoDB (`inboxes`, read-only); state transitions via the Barbican API |
| Inbox state transitions | Barbican (via API) | Citadel calls Barbican to transition state |
| Physical directories | Citadel | Inbox base path, destination paths ([DD-23](../../../DESIGN_GOALS.md#dd-23-named-destinations-and-a-volume-catalog)) |
| Jobs collection (`jobs`) | Citadel | Citadel-owned collection |
| Callback nonces (`callback_nonces`) | Citadel | Citadel-owned collection |

---

## High-Level Architecture

```
+-------------+      JWT      +-------------+
|  Barbican   | ------------> |  Citadel    |
|  (Frontend) |               |  (Backend)  |
+-------------+               +------+------+
        |                            |
        | (shared MongoDB)           |
        +------------+---------------+
                     |
        +------------+------------+
        |            |            |
        v            v            v
+-------------+ +-----------+ +------------+
|  MongoDB    | |  POSIX    | |  Executor  |
|(inboxes+jobs)| | Storage   | |(K8s/mock)  |
+-------------+ +-----------+ +------------+
                                       |
                              +--------+--------+
                              |                 |
                              v                 v
                       +-----------+    +------------+
                       | citadel-job|   | citadel-job|
                       | (prod K8s) |   | (test proc)|
                       +-----------+    +------------+
                              |                 |
                              +--------+--------+
                                       |
                              (callback to Citadel API)
```

### Architecture Principles

- **Separation of Concerns**: Barbican handles metadata and the user-facing API; Citadel handles physical operations
- **Shared Data Model**: Both services share the MongoDB inbox collection; Barbican owns all writes
- **Async Job Execution**: Transfer and delete operations run as jobs, decoupled from HTTP requests
- **Pluggable Execution**: The same job model runs on Kubernetes (production) or local mock processes (testing)
- **Fail-Fast Coordination**: Barbican API retries are bounded; conflicts fail the job immediately
- **Data Integrity First**: Copy-verify-delete-all; source files are never deleted before verification

### External Dependencies

| Dependency | Purpose | Usage |
|------------|---------|-------|
| MongoDB | Inbox, job, and nonce persistence | `jobs`, `callback_nonces` (owned); `inboxes` (read) |
| POSIX filesystem | Inbox and warehouse storage (named destinations, [DD-23](../../../DESIGN_GOALS.md#dd-23-named-destinations-and-a-volume-catalog)) | `CITADEL_INBOX_BASE_PATH`, `CITADEL_DESTINATIONS` or `CITADEL_KUBE_JOB_VOLUMES_FILE` |
| Keycloak | JWT issuance and JWKS endpoint | Token validation, role extraction |
| Kubernetes (prod) | Job execution | `citadel-job` pods, job status polling |
| Barbican API | Inbox state coordination | State transitions |
| File Catalog API | *Planned* | Notification of newly controlled files |
| LTA API | *Planned* | Notification of data to archive |

---

## Component Flow

### Inbox Creation Flow

1. Barbican creates inbox metadata (`status: active`) and triggers Citadel
2. Client calls `POST /api/v1/inbox/{id}/create` with a `warehouse_path`
3. Citadel auth middleware validates the JWT and `write` role
4. Handler reads inbox metadata directly from MongoDB
5. Handler validates the inbox has no `inbox_path` yet
6. Handler calls Barbican `create_start` (inbox → `creating`); from here on the work runs in a detached task. A definite rejection is returned unchanged; an ambiguous failure is compensated with `create_failure`
7. `StorageManager::create_inbox` creates the physical directory (`0700`) and, with ownership enforced, runs the setuid helper `citadel-mkinbox` to give it to the inbox owner ([DD-26](../../../DESIGN_GOALS.md#dd-26-a-setuid-helper-gives-new-inboxes-to-their-users))
8. Handler calls Barbican `create_complete`; if step 7 or 8 fails it compensates with `create_failure` (see [Barbican Integration](barbican-integration.md#compensation))
9. Handler returns `201 Created` with the `inbox_id` and `inbox_path`

### Publish Flow

1. Files are uploaded to the inbox directory out of band
2. Barbican (for a user, waiting for the answer) or a client calls `POST /api/v1/inbox/{id}/publish` with a `write` JWT
3. Handler reads inbox metadata from MongoDB and validates `inbox_path` is set
4. `job_start::start_job` takes over in a detached task: it creates a `PublishInbox` job record (`queued`) and checks the queue limit (429)
5. It transitions the inbox `ready → publishing` via Barbican `publish_start` — the only place this happens. Barbican's 404/409/422 are passed through and the job row is removed; an ambiguous failure is compensated (`publish_failure` + job `failed`)
6. It submits the job to the executor (`KubernetesExecutor` or `MockExecutor`); if submission fails it compensates (`publish_failure` + job `failed`), then returns `202` with `common::api::JobStartedResponse`
7. Executor (K8s) launches a `citadel-job` process that performs the transfer
8. `citadel-job` executes recursive copy-verify-delete on the storage tree with the atomic transfer pattern
9. `citadel-job` calls back to `POST /api/v1/job/callback` with the result (`X-Citadel-Signature` made with the job's own key + timestamp + nonce; no JWT; [DD-33](../../../DESIGN_GOALS.md#dd-33-each-job-signs-with-its-own-key))
10. Handler updates the job record (`completed` / `failed`) and records the result

> **Note:** Downstream notifications to the catalog / LTA are triggered from the callback handler but the notifier implementations are `NoOp` stubs (see [Implementation Status](#implementation-status)).

### Delete Flow

1. Barbican (for a user, waiting for the answer) or a client calls `POST /api/v1/inbox/{id}/delete` with a `write` JWT
2. Handler checks that the inbox exists in MongoDB (no `inbox_path` needed: an inbox whose create failed can be deleted)
3. `job_start::start_job` (detached) creates a `DeleteInbox` job record (`queued`) and checks the queue limit
4. It transitions the inbox `ready|failed → deleting` via Barbican `delete_start` (same failure handling as publish)
5. It submits the job to the executor; if submission fails it compensates (`delete_failure` + job `failed`)
6. The worker cleans up the inbox directory

### Job Status Flow

1. Client calls `GET /api/v1/job/{job_id}` or `GET /api/v1/jobs` with a `read` JWT
2. Handler queries the `jobs` collection and returns a summary

### Job Cancellation Flow (admin only)

1. Admin calls `POST /api/v1/job/{job_id}/cancel` with an `admin` JWT
2. Handler accepts a `running` job (or a `queued` one stuck for over 300 s), sets it to `cancelling`, asks the executor to stop it, and returns `202`
3. `citadel-job` stops on SIGTERM and reports `interrupted` (or `completed` if it had committed), which Citadel records as `cancelled` for a `cancelling` job; the poller finishes the cancel if it does not report ([DD-15](../../../DESIGN_GOALS.md#dd-15-a-cancel-is-a-request-the-job-reports-the-outcome))

---

## Binaries

All three binaries are built from the same `citadel` crate (see [`Cargo.toml`](../../Cargo.toml)).

### `citadel` — HTTP Service

- Long-lived main service
- Serves the API on `CITADEL_BIND_ADDRESS` (default `127.0.0.1:8081`)
- Serves Prometheus metrics on `CITADEL_PROMETHEUS_PORT` (default `9090`)
- Owns: job queueing, executor selection, Barbican coordination, callback handling

### `citadel-job` — Transfer Worker

- One-shot command-line worker (`src/job_main.rs`)
- Reads job parameters from environment variables (`JOB_ID`, `JOB_TYPE`, `INBOX_ID`, `INBOX_PATH`, `WAREHOUSE_PATH`, etc.)
- Executes the file transfer via the shared `storage::transfer` module
- During a publish, stops the transfer when Citadel's answer to a progress report says so (`stop: true`: the inbox left `publishing`; [DD-13](../../../DESIGN_GOALS.md#dd-13-citadel-is-a-jobs-only-coordination-channel)). It has no database access
- Sends progress reports and a completion callback to the Citadel API (`CITADEL_CALLBACK_URL`), minting a fresh timestamp + nonce for every send attempt
- Exits `0` on success, `1` on failure
- In production runs as a Kubernetes Job; in development it can be run directly or by the mock executor
- `citadel-job take-ownership`: the job pod's init container; takes the inbox over for the service account and writes a report for the main run ([DD-25](../../../DESIGN_GOALS.md#dd-25-take-ownership-of-the-inbox-before-working-on-it))

### `citadel-mkinbox` — Setuid Helper

- `citadel-mkinbox <inbox-id-hex> <uid> <gid>` (`src/mkinbox_main.rs`, logic in `storage::mkinbox`)
- Installed setuid root; the Citadel service runs it to give a new inbox directory to its user ([DD-26](../../../DESIGN_GOALS.md#dd-26-a-setuid-helper-gives-new-inboxes-to-their-users))
- Reads only `/etc/citadel/mkinbox.conf` (root-owned); no environment

---

## Module Structure

```
citadel/src/
├── main.rs              # citadel service entry point: tracing, config, Barbican token, create_app, metrics server
├── job_main.rs          # citadel-job binary entry point (transfer worker + callback)
├── lib.rs               # Library exports, AppState, create_app (router + per-group auth)
├── config.rs            # CitadelConfig (+ nested InboxConfig): CITADEL_* environment loading
├── error.rs             # Thin re-export of common::AppError (+ Result alias)
├── db.rs                # MongoDB client setup, collection helpers, collection name constants
├── models.rs            # JobDB, JobError, JobResult, CallbackNonceDB, FileInfo, TransferResult
├── metrics.rs           # CitadelMetrics: Prometheus registry + counters/histogram/gauge
├── secret_reloader.rs   # Callback (master) secret file loading + notify-based hot reload
├── middleware/          # Re-exports (auth lives in common::auth)
│   ├── mod.rs           # Module exports
│   ├── auth.rs          # Re-exports common::auth_middleware / ClaimsExtractor
│   ├── job_auth.rs      # Job-route auth: admin JWT or per-job signature
│   └── logging.rs       # Request logging middleware
├── handlers/            # HTTP handlers
│   ├── mod.rs           # Module exports
│   ├── create_inbox.rs  # POST /api/v1/inbox/{id}/create
│   ├── publish_inbox.rs # POST /api/v1/inbox/{id}/publish
│   ├── delete_inbox.rs  # POST /api/v1/inbox/{id}/delete
│   ├── get_job.rs       # GET /api/v1/job/{job_id}
│   ├── list_jobs.rs     # GET /api/v1/jobs
│   ├── cancel_job.rs    # POST /api/v1/job/{job_id}/cancel
│   ├── compensate.rs    # Best-effort *_failure + job `failed` after a post-start failure
│   ├── job_start.rs     # Shared publish/delete start sequence, run detached
│   ├── job_callback.rs  # POST /api/v1/job/callback (authenticate_job_caller; same job + timestamp + nonce)
│   ├── job_progress.rs  # POST /api/v1/job/progress (progress forwarding → Barbican)
│   ├── health.rs        # GET /health
│   └── ready.rs         # GET /ready
├── jobs/                # Job model and execution
│   ├── mod.rs           # Module exports
│   ├── types.rs         # JobType, JobStatus, JobProgress, JobExecutorInfo, ExecutorJobState, Job
│   ├── finish.rs        # finish_job: the one path that ends a job (callback, poller); storage evidence
│   ├── job_key.rs       # per-job key derivation + request signing
│   ├── metadata_poll.rs # publish bail-out: observe inbox status, decide continue/warn/cancel (run by the progress handler)
│   └── executor/
│       ├── mod.rs       # JobExecutor trait (submit/cancel/status); job_path_env (INBOX_PATH/WAREHOUSE_PATH/CITADEL_PROTECTED_BASE_PATH per job)
│       ├── job_volumes.rs # CITADEL_KUBE_JOB_VOLUMES_FILE: volume catalog + inbox/destination/link-source places; mounts_for
│       ├── kubernetes.rs# KubernetesExecutor: K8s Job spec (catalog volumes at their mount paths: inbox + own destination read-write, link-only read-only; per-job key Secret) + submit/cancel/status
│       └── mock.rs      # MockExecutor: spawns local citadel-job processes for testing
├── storage/             # Filesystem operations
│   ├── mod.rs           # Module exports (transfer types re-exported)
│   ├── manager.rs       # StorageManager: create/delete inbox, transfer_files, validate_path
│   ├── transfer.rs      # Recursive transfer engine: scan → collect (symlink-safe) →
│   │                    #   parallel copy+verify → atomic commit → cleanup; audit events
│   ├── checksum.rs      # SHA-512 checksum utilities
│   └── progress.rs      # ProgressTracker: wired into citadel-job + submitted through Citadel
├── integrations/        # External integrations
│   ├── mod.rs           # Module exports
│   ├── barbican.rs      # BarbicanClient: state transitions (retry/backoff + circuit breaker); InboxTransitioner trait
│   ├── catalog.rs       # CatalogNotifier trait + NoOp/HTTP implementations
│   └── lta.rs           # LtaNotifier trait + NoOp/HTTP implementations
├── polling/             # Background reconciliation
│   └── job_status.rs    # JobStatusPoller: settle missed callbacks, timeouts, stale queued/cancelling jobs, Barbican self-heal
└── docs/                # This documentation directory
```

### Shared Application State

All handlers receive the application state via Axum's `State` extractor:

```rust
pub struct AppState {
    pub config: Arc<CitadelConfig>,
    pub auth_state: Arc<AuthMiddlewareState>,
    pub storage_manager: Arc<StorageManager>,
    pub barbican_client: Arc<dyn InboxTransitioner>,
    pub executor: Arc<dyn JobExecutor>,
    pub catalog_notifier: Arc<dyn CatalogNotifier>,
    pub lta_notifier: Arc<dyn LtaNotifier>,
    pub metrics: Arc<CitadelMetrics>,
    pub db_client: Arc<Client>,
    pub callback_secret: Arc<RwLock<Option<String>>>, // hot-reloaded via notify
}
```

See [`lib.rs`](../lib.rs) for the full definition.

---

## Data Flow

### Storage Layout

```
CITADEL_INBOX_BASE_PATH/     (default ./data/inboxes)
└── {inbox_id}/              # Physical inbox directory, named by ObjectId
    └── files...             # Uploaded content

{destination path}/         (CITADEL_DESTINATIONS or the job volumes file;
│                             default warehouse=./data/protected)
└── {warehouse_path}         # Where the inbox's data is published
    └── files...             # Transferred content (verified)
```

- Inbox directories are created by `StorageManager::create_inbox` using the inbox `ObjectId` as the directory name
- Publishes land at `{destination path}/{warehouse_path}` for the inbox's destination ([DD-23](../../../DESIGN_GOALS.md#dd-23-named-destinations-and-a-volume-catalog)); the publish job stores the inbox's `destination` and `warehouse_path` when it is created, and both executors build `INBOX_PATH`/`WAREHOUSE_PATH` with one function (`job_path_env`, [DD-14](../../../DESIGN_GOALS.md#dd-14-job-pods-use-citadels-paths))
- `warehouse_path` may only contain plain segments (`common::warehouse`), checked at Barbican create and again at Citadel publish
- All paths are validated with `validate_path` (canonicalization) to prevent traversal
- Inbox trees are transferred **recursively**: subdirectories are preserved in
  the warehouse, symlinks are resolved safely (see
  [Recursive Transfer](recursive-transfer.md))

### Transfer Pipeline (`storage/transfer.rs`)

```
START
  │
  ▼
Validate warehouse path          // must stay inside CITADEL_PROTECTED_BASE_PATH (the job's destination path)
  │
  ▼
(Before this pipeline starts, the job's init container has taken
 ownership of the inbox and made it 0700/0600.)
  │
  ▼
Pre-transfer integrity scan?     // optional read-only security walk (fail fast)
  │  └► sums sizes ──► disk space check (statvfs, +10% buffer)
  ▼
Prepare target base              // atomic: {name}.citadel-transfer-{ms}-{rand} temp dir
  ▼
Producer (inline, backpressured) ────── bounded channel ──────► Copy workers
  │  collect_directory_tree:                                   (Semaphore =
  │  - active-chain (dev,ino) loop detection                       parallelism)
  │  - symlink chain resolution (read_link + lstat, depth-bounded)
  │  - multi-layer external check (canonical prefix + st_dev)
  │  - global inode reference counting (symlink farm)
  │  - depth / path-length / file / symlink limits
  │  - pre-creates warehouse dirs (empty subdirs preserved)
  ▼                                                        chunked copy + SHA-512
All files copied & verified                                verify on-disk target
  │                                                        atomic rename temp→target
  ├─ failure ─────────────────────────────────────► ROLLBACK: delete temp dir /
  │                                                 manifest files; inbox untouched;
  │                                                 return TransferFailed{errors,audit}
  ▼
COMMIT: rename temp dir → warehouse (atomic)   [atomic mode]
  │
  ▼
Delete sources + remove inbox
  │
  ▼
Return TransferResult (files, bytes, audit_events, sub-threshold errors)
```

Key safety invariants (see [`transfer.rs`](../storage/transfer.rs),
[Recursive Transfer](recursive-transfer.md), and
[Security Considerations](security-considerations.md)):

- **NEVER delete source files until ALL files are copied AND verified**
- **No partial warehouse data**: atomic mode writes to a sibling temp dir and
  commits with a single `rename()`; failure deletes the temp dir
- **Symlink safety**: loops detected via active-chain `(dev, ino)` tracking;
  external symlinks rejected unless the target is under an allowed root
  and outside Citadel's areas (multi-layer canonical + `st_dev` check,
  [DD-22](../../../DESIGN_GOALS.md#dd-22-external-symlinks-only-into-allowed-roots)); chain resolution is depth-bounded and validated per hop (TOCTOU
  mitigation via non-following `read_link`/`lstat`)
- **Error collection**: the run continues past up to
  `CITADEL_INBOX_MAX_ERRORS_BEFORE_FAIL - 1` errors to collect more
  diagnostics; the Nth cancels via a shared `CancellationToken`. **Any**
  collected error fails the transfer (nothing is committed with files
  skipped); structural failures (loops, limits) always fail
- **Chunked streaming**: files copied in `CITADEL_TRANSFER_CHUNK_SIZE_MB`
  chunks; per-file SHA-512 verified against the on-disk target after copy
- **Memory bound**: peak memory ≈ `CHUNK_SIZE_MB × PARALLELISM` per job

### Job Submission Pipeline

```
POST /api/v1/inbox/{id}/publish (or delete)
  │
  ▼
Validate JWT (write role)
  │
  ▼
Read inbox metadata (shared MongoDB, `inboxes` collection, read-only)
  │
  ▼
Validate state (inbox_path present)
  │
  ▼
── detached task from here (job_start.rs) ──
  │
Create JobDB record (jobs collection)  ──► status=Queued
  │
  ▼
Quota check (MongoDB in-flight count)  ──► 429 if at/above limit; job row removed
  │
  ▼
Transition inbox state (Barbican API)   ──► publishing/deleting
  │                                         404/409/422 → job row removed, status passed through
  │                                         ambiguous   → compensate, 502
  ▼
executor.submit(&job, &job_key)          ──► Kubernetes (K8s Job) | Mock
  │                                         error → compensate
  ▼
Update job: executor_id + status=Running ──► 202 JobStartedResponse
  │
  ▼
Worker runs; callback → /api/v1/job/callback
  │
  ▼
Update job: Completed / Failed / TimedOut
```

---

## Implementation Status

The source tree implements the full core framework plus the recursive,
symlink-safe transfer engine. Everything below is as it stands in the code
today.

### Implemented

- HTTP server with routing, `/health`, `/ready` (axum 0.8)
- JWT validation with JWKS caching, algorithm whitelist, `alg: none` rejection
- Role-based authorization (`admin` / `write` / `read`)
- Auth config parsed by `common::AuthConfig::from_env_prefixed("CITADEL")`
- Job routes accept an admin JWT or a `citadel-job` request signed with its own job key ([DD-33](../../../DESIGN_GOALS.md#dd-33-each-job-signs-with-its-own-key)); router built by `create_app`
- Citadel → Barbican service token (client credentials, cached, refresh-on-401)
- Compensation (`*_failure` + job `failed`) after post-start failures in create/publish/delete
- MongoDB connectivity and `jobs` / `callback_nonces` collection helpers
- Job model (`JobDB`); per-type in-flight quota (`count_in_flight_jobs`, 429 when saturated)
- Barbican client (`InboxTransitioner`) with exponential-backoff retry, 409 conflict handling, and a circuit breaker (30 s cooldown, then a single half-open test call)
- Storage manager with path traversal validation
- **Inbox take-over** before every publish/delete (init container, [DD-25](../../../DESIGN_GOALS.md#dd-25-take-ownership-of-the-inbox-before-working-on-it))
- **Recursive file transfer engine**: recursive tree walk with
  symlink loop detection (active-chain `(dev, ino)`), multi-layer external
  symlink validation, TOCTOU-safe chain resolution, producer/consumer
  pipeline over a bounded channel, parallel chunked copy, SHA-512 verify,
  temp-dir + rename **atomic commit**, manifest
  rollback, delete-after-verify
- **Inbox security configuration** (`InboxConfig` nested in `CitadelConfig`):
  external-symlink policy, recursion/symlink-depth, path-length,
  file/symlink count, and symlink-farm limits, error threshold, atomic
  transfer toggle, pre-transfer integrity scan
- **Security audit events** (`SecurityAuditEvent`) emitted for every
  security-relevant incident and carried to callers on success *and* failure
- **Pre-transfer integrity scan** (read-only fail-fast) + disk-space check
  (`statvfs`, 10% buffer)
- `citadel-job` worker binary with environment-driven config (numeric
  settings strictly validated) and callback reporting
- Callback handler with **per-job signature** (constant-time, [DD-33](../../../DESIGN_GOALS.md#dd-33-each-job-signs-with-its-own-key)) +
  timestamp + nonce validation, job status updates, catalog/LTA notify hooks
- **Kubernetes executor**: real K8s Job spec creation, `submit`/`cancel`/`status`
- **Mock executor**: spawns local `citadel-job` processes for end-to-end tests
- **Catalog / LTA notifiers**: `NoOp` + `Http` implementations (wired as
  `NoOp` in `main.rs` by default)
- **Background job poller** (`polling/job_status.rs`): settles jobs whose
  callback was missed from executor state and storage evidence, timeouts,
  stale `queued`/`cancelling` jobs, and Barbican self-heal ([DD-16](../../../DESIGN_GOALS.md#dd-16-missed-callbacks-are-settled-from-evidence))
- **Master secret hot-reload** via the `notify` file watcher
- Sanitized error responses with mapping to generic HTTP error codes
- Prometheus metrics (jobs, transfer files/bytes/errors/duration/rollbacks,
  security events, Barbican errors, callback errors)

### Known Gaps / Not Fully Wired

- **Catalog / LTA notifiers** are `NoOp` in the running service by default
  (`main.rs` constructs `NoOpCatalogNotifier` / `NoOpLtaNotifier`); the HTTP
  implementations exist but are not enabled without configuration.
- **Delete progress**: `execute_delete` in `citadel-job` does not send
  progress reports (the forwarding path to Barbican `delete/progress` exists).

The list above is the authoritative implementation-status log; keep it in
sync with the code.

---

## Scalability Considerations

### Horizontal Scaling

- **Stateless Design**: Citadel instances share state via MongoDB; instances can be scaled
- **Shared MongoDB**: `jobs` and `callback_nonces` are instance-agnostic
- **Callback replay protection works across replicas**: nonces are stored in MongoDB (shared)
- **Executor Cluster**: Kubernetes Jobs provide parallel, distributed execution

### Performance Optimizations

- **JWKS Caching**: 60-second refresh (configurable); an unknown `kid` forces a refresh at most every 10 s
- **Parallel Transfers**: semaphore-bounded concurrency (default 4)
- **Connection Pooling**: reqwest and MongoDB connection reuse

### Failure Handling

- **Retry Logic**: Barbican API calls use exponential backoff (bounded)
- **Replay Protection**: timestamp + nonce prevent callback replay
- **Health Endpoints**: `/health` and `/ready` for load balancer checks
- **Sanitized Errors**: generic HTTP codes returned to clients; full details logged server-side

---

## Security Architecture

### Authentication Layers

1. **External clients** (via Barbican): JWT with user roles (`read`, `write`, `admin`)
2. **Service callers** of the Citadel API: JWT validated against Keycloak JWKS
3. **Job routes** (callback/progress): admin JWT, or (no `Authorization` header) `X-Citadel-Signature` with the job's own key (constant-time verify; master hot-reloaded; [DD-33](../../../DESIGN_GOALS.md#dd-33-each-job-signs-with-its-own-key)) + timestamp + nonce validation
4. **Outbound to Barbican**: client-credentials service token with `barbican` in `aud`
5. **MongoDB**: native authentication/TLS (environment-dependent)

### Authorization Model

| Endpoint Pattern | Required Roles |
|------------------|----------------|
| `POST /api/v1/inbox/{id}/create` | `write` or `admin` |
| `POST /api/v1/inbox/{id}/publish` | `write` or `admin` |
| `POST /api/v1/inbox/{id}/delete` | `write` or `admin` |
| `GET /api/v1/job/{job_id}`, `GET /api/v1/jobs` | `read`, `write`, or `admin` |
| `POST /api/v1/job/{job_id}/cancel` | `admin` |
| `POST /api/v1/job/callback`, `POST /api/v1/job/progress` | `admin` JWT, or no JWT + per-job signature + timestamp + nonce |
| `/health`, `/ready` | None (public) |

### Security Measures in Code

- **Algorithm Whitelist**: `CITADEL_ALLOWED_ALGORITHMS`; `alg: none` explicitly rejected
- **No HMAC Fallback**: only asymmetric keys (RSA/EC/EdDSA) from JWKS are used
- **Path Traversal Prevention**: `validate_path` canonicalizes and checks prefix containment
- **Input Sanitization**: error responses map internal details to generic codes
- **Replay Prevention**: nonce uniqueness enforced by a unique index and one atomic upsert (`db::claim_nonce`)

---

*See also:*
- [API Reference](api-reference.md) - Endpoint documentation
- [State Machine](state-machine.md) - Job lifecycle
- [Authentication](authentication.md) - JWT and role details
- [Barbican Integration](barbican-integration.md) - Frontend coordination
- [Recursive Transfer](recursive-transfer.md) - Transfer engine and symlink safety
- [Symlink Limitations](symlink-limitations.md) - Edge cases and accepted limits
- [Security Considerations](security-considerations.md) - Threat model and hardening
