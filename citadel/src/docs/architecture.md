# Citadel Architecture

This document describes the system architecture, component relationships, and module structure of the Citadel service.

## Table of Contents

- [System Overview](#system-overview)
- [High-Level Architecture](#high-level-architecture)
- [Component Flow](#component-flow)
- [Binaries](#binaries)
- [Module Structure](#module-structure)
- [Data Flow](#data-flow)
- [Key Design Decisions](#key-design-decisions)
- [Implementation Status](#implementation-status)

---

## System Overview

**Citadel** is the backend service in the data warehouse ingestion system. It controls the protected data areas of the data warehouse and is not meant to be called by end users — user-facing traffic flows through [Barbican](../../barbican/src/docs/README.md) (the frontend).

### Primary Responsibilities

1. **Inbox Directory Management**: Create temporary inbox directories for inbox metadata
2. **File Transfers**: Move data from inboxes into protected areas (copy-verify-then-delete-all)
3. **Cleanup**: Delete / clean up inbox directories after successful transfer
4. **Job Orchestration**: Run transfers asynchronously as jobs via a pluggable executor
5. **Downstream Notifications**: Notify the file catalog and the Long Term Archive (LTA)
6. **Barbican Coordination**: Transition inbox state strictly through the Barbican API

### Ownership Boundary

Barbican and Citadel share the same MongoDB inbox collection, but ownership is split:

| Concern | Owner | Notes |
|---------|-------|-------|
| Inbox metadata CRUD | Barbican | Single source of truth for inbox state |
| Inbox MongoDB writes | Barbican | Citadel never writes to the inbox collection directly |
| Inbox reads | Both | Citadel reads metadata from the shared MongoDB (`inboxes`, read-only); state transitions via the Barbican API |
| Inbox state transitions | Barbican (via API) | Citadel calls Barbican to transition state |
| Physical directories | Citadel | Inbox base path, destination paths (decision 28) |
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
| POSIX filesystem | Inbox and warehouse storage (named destinations, decision 28) | `CITADEL_INBOX_BASE_PATH`, `CITADEL_DESTINATIONS` or `CITADEL_KUBE_JOB_VOLUMES_FILE` |
| Keycloak | JWT issuance and JWKS endpoint | Token validation, role extraction |
| Kubernetes (prod) | Job execution | `citadel-job` pods, job status polling |
| Barbican API | Inbox state coordination | State transitions, inbox metadata reads |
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
6. Handler calls Barbican `create_start` (inbox → `creating`); from here on the work runs in a detached task (D-B1.3). A definite rejection is returned unchanged; an ambiguous failure is compensated with `create_failure`
7. `StorageManager::create_inbox` creates the physical directory (`0700`) and, with ownership enforced, runs the setuid helper `citadel-mkinbox` to give it to the inbox owner (decision 24)
8. Handler calls Barbican `create_complete`; if step 7 or 8 fails it compensates with `create_failure` (see [Barbican Integration](barbican-integration.md#compensation))
9. Handler returns `201 Created` with the `inbox_id` and `inbox_path`

### Publish Flow

1. Files are uploaded to the inbox directory out of band
2. Barbican (for a user, waiting for the answer — D-B1.2) or a client calls `POST /api/v1/inbox/{id}/publish` with a `write` JWT
3. Handler reads inbox metadata from MongoDB and validates `inbox_path` is set
4. `job_start::start_job` takes over in a detached task (D-B1.3): it creates a `PublishInbox` job record (`queued`) and checks the queue limit (429)
5. It transitions the inbox `ready → publishing` via Barbican `publish_start` — the only place this happens (D-B1.1). Barbican's 404/409/422 are passed through and the job row is removed; an ambiguous failure is compensated (`publish_failure` + job `failed`)
6. It submits the job to the executor (`KubernetesExecutor` or `MockExecutor`); if submission fails it compensates (`publish_failure` + job `failed`), then returns `202` with `common::api::JobStartedResponse`
7. Executor (K8s) launches a `citadel-job` process that performs the transfer
8. `citadel-job` executes recursive copy-verify-delete on the storage tree with the atomic transfer pattern
9. `citadel-job` calls back to `POST /api/v1/job/callback` with the result (`X-Citadel-Signature` made with the job's own key + timestamp + nonce; no JWT; decision 25)
10. Handler updates the job record (`completed` / `failed`) and records the result

> **Note:** Downstream notifications to the catalog / LTA are triggered from the callback handler but the notifier implementations are `NoOp` stubs (see [Implementation Status](#implementation-status)).

### Delete Flow

1. Barbican (for a user, waiting for the answer) or a client calls `POST /api/v1/inbox/{id}/delete` with a `write` JWT
2. Handler reads inbox metadata from MongoDB and validates `inbox_path` is set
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
3. `citadel-job` stops on SIGTERM and reports `interrupted` (or `completed` if it had committed), which Citadel records as `cancelled` for a `cancelling` job; the poller finishes the cancel if it does not report (decision 17)

---

## Binaries

All three binaries are built from the same `citadel` crate (see [`Cargo.toml`](../Cargo.toml)).

### `citadel` — HTTP Service

- Long-lived main service
- Serves the API on `CITADEL_BIND_ADDRESS` (default `127.0.0.1:8081`)
- Serves Prometheus metrics on `CITADEL_PROMETHEUS_PORT` (default `9090`)
- Owns: job queueing, executor selection, Barbican coordination, callback handling

### `citadel-job` — Transfer Worker

- One-shot command-line worker (`src/job_main.rs`)
- Reads job parameters from environment variables (`JOB_ID`, `JOB_TYPE`, `INBOX_ID`, `INBOX_PATH`, `WAREHOUSE_PATH`, etc.)
- Executes the file transfer via the shared `storage::transfer` module
- During a publish, polls the shared inbox collection and stops the transfer if the inbox leaves `publishing` (decision 13)
- Sends progress reports and a completion callback to the Citadel API (`CITADEL_CALLBACK_URL`), minting a fresh timestamp + nonce for every send attempt
- Exits `0` on success, `1` on failure
- In production runs as a Kubernetes Job; in development it can be run directly or by the mock executor
- `citadel-job take-ownership`: the job pod's init container; takes the inbox over for the service account and writes a report for the main run (decision 23)

### `citadel-mkinbox` — Setuid Helper

- `citadel-mkinbox <inbox-id-hex> <uid> <gid>` (`src/mkinbox_main.rs`, logic in `storage::mkinbox`)
- Installed setuid root; the Citadel service runs it to give a new inbox directory to its user (decision 24)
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
│   ├── job_auth.rs      # Job-route auth: admin JWT or per-job signature (D11, decision 25)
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
│   ├── job_start.rs     # Shared publish/delete start sequence, run detached (D-B1.1–D-B1.3)
│   ├── job_callback.rs  # POST /api/v1/job/callback (authenticate_job_caller; same job + timestamp + nonce)
│   ├── job_progress.rs  # POST /api/v1/job/progress (P4.1: progress forwarding → Barbican)
│   ├── health.rs        # GET /health
│   └── ready.rs         # GET /ready
├── jobs/                # Job model and execution
│   ├── mod.rs           # Module exports
│   ├── types.rs         # JobType, JobStatus, JobProgress, JobExecutorInfo, ExecutorJobState, Job
│   ├── finish.rs        # finish_job: the one path that ends a job (callback, poller); storage evidence
│   ├── job_key.rs       # per-job key derivation + request signing (decision 25)
│   ├── metadata_poll.rs # publish bail-out: observe inbox status, decide continue/warn/cancel (run by the progress handler)
│   └── executor/
│       ├── mod.rs       # JobExecutor trait (submit/cancel/status); job_path_env (INBOX_PATH/WAREHOUSE_PATH/CITADEL_PROTECTED_BASE_PATH per job, decisions 14, 28)
│       ├── job_volumes.rs # CITADEL_KUBE_JOB_VOLUMES_FILE: volume catalog + inbox/destination/link-source places; mounts_for (decision 28)
│       ├── kubernetes.rs# KubernetesExecutor: K8s Job spec (catalog volumes at their mount paths: inbox + own destination read-write, link-only read-only; per-job key Secret) + submit/cancel/status
│       └── mock.rs      # MockExecutor: spawns local citadel-job processes for testing
├── storage/             # Filesystem operations
│   ├── mod.rs           # Module exports (transfer types re-exported)
│   ├── manager.rs       # StorageManager: create/delete inbox, transfer_files, validate_path
│   ├── transfer.rs      # Recursive transfer engine: lock → scan → collect (symlink-safe) →
│   │                    #   parallel copy+verify → atomic commit → cleanup; audit events
│   ├── checksum.rs      # SHA-512 checksum utilities
│   └── progress.rs      # ProgressTracker: wired into citadel-job + submitted through Citadel (P4.1)
├── integrations/        # External integrations
│   ├── mod.rs           # Module exports
│   ├── barbican.rs      # BarbicanClient: state transitions (retry/backoff + circuit breaker); InboxTransitioner trait
│   ├── catalog.rs       # CatalogNotifier trait + NoOp/HTTP implementations
│   └── lta.rs           # LtaNotifier trait + NoOp/HTTP implementations
├── polling/             # Background reconciliation
│   └── job_status.rs    # JobStatusPoller: settle missed callbacks, timeouts, stale queued/cancelling jobs, Barbican self-heal (decision 19)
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
- Publishes land at `{destination path}/{warehouse_path}` for the inbox's destination (decision 28); the publish job stores the inbox's `destination` and `warehouse_path` when it is created, and both executors build `INBOX_PATH`/`WAREHOUSE_PATH` with one function (`job_path_env`, decision 14)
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
 ownership of the inbox and made it 0700/0600 — decision 23.)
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
  decision 27); chain resolution is depth-bounded and validated per hop (TOCTOU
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
── detached task from here (job_start.rs, D-B1.3) ──
  │
Create JobDB record (jobs collection)  ──► status=Queued
  │
  ▼
Quota check (MongoDB in-flight count)  ──► 429 if at/above limit (D8); job row removed
  │
  ▼
Transition inbox state (Barbican API)   ──► publishing/deleting (D-B1.1)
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

## Key Design Decisions

### 1. Separate Metadata Owner (Barbican) from Physical Owner (Citadel)

**Decision**: Barbican owns inbox metadata CRUD; Citadel owns physical operations. Citadel coordinates *all* inbox state changes through the Barbican API rather than writing to the shared collection directly.

**Rationale**: A single source of truth for inbox state avoids split-brain updates, and the API boundary makes coordination auditable (`barbican_client` with retries).

### 2. Async, Executor-Agnostic Jobs

**Decision**: Publish/delete operations are queued as jobs and executed by a pluggable `JobExecutor` (Kubernetes for production, mock for tests).

**Rationale**: Long-running file operations shouldn't block HTTP requests; abstracting execution allows the same service to run in a real cluster and on a laptop.

### 3. Copy-Verify-Delete-All

**Decision**: Source files are only removed after every file has been copied **and** SHA-512 verified.

**Rationale**: Prevents data loss from premature deletion even if individual files fail mid-transfer.

### 4. Parallelism Bounded by Env-Covered Knobs

**Decision**: Parallelism and chunk size are configurable (`CITADEL_TRANSFER_PARALLELISM`, `CITADEL_TRANSFER_CHUNK_SIZE_MB`), giving a predictable memory bound.

**Rationale**: Tune throughput without risking OOM on large inboxes.

### 5. Fail-Fast Barbican Coordination

**Decision**: Barbican API calls retry only *retryable* failures (transport errors, timeouts, 429, 5xx) with exponential backoff up to `CITADEL_BARBICAN_API_RETRY_MAX` (default 2, with a 5 s per-request timeout so one call's worst case, ≈18 s, fits inside Barbican's 30 s wait for a publish/delete start). Rejections (404, 409, 422, other 4xx) fail immediately as typed errors and never count toward the circuit breaker; after `CITADEL_BARBICAN_BREAKER_THRESHOLD` (default 5) consecutive failed calls the breaker fails calls fast for 30 s, then lets a single test call through. See [Barbican Integration](barbican-integration.md#response-handling).

**Rationale**: Infinite retry on a conflicted state transition risks hanging jobs and inconsistent inbox state. Retrying a 4xx used to cost ~30 s and trip the breaker on harmless rejections, which then dropped terminal transitions and compensation calls.

### 6. Replay-Protected Callback Authentication

**Decision**: Job callbacks and progress reports carry a timestamp (validated: under 300 s old, at most 60 s in the future) and a UUID nonce claimed atomically in MongoDB until `timestamp + 300 s` (unique index on `nonce`, TTL index on the BSON-date `expires_at`; decision 16) to prevent replay. `citadel-job` mints a fresh pair for **every** send attempt, including retries, so jobs of any duration can report. The `X-Citadel-Signature` header, an HMAC over method, path and exact body made with the job's own key (decision 25, derived from the required master secret of decision 15), is verified in constant time; it covers `timestamp` and `nonce`, which are in the body. The master is hot-reloaded from file via the `notify` watcher. These checks apply to the worker path; an `admin` JWT caller relies on the JWT signature + `exp` instead (D11).

**Rationale**: The callback endpoint is the trust boundary for job results; replay protection prevents forged/duplicated completions, and the per-job signature authenticates the job caller and binds it to its own job (constant-time compare avoids timing side channels).

### 7. Recursive Transfer with Symlink Safety

**Decision**: Directory tree traversal with active-chain `(dev, ino)` loop detection, multi-layer external symlink validation (canonical prefix + `st_dev`), TOCTOU mitigation via non-following `read_link`/`lstat` chain resolution, streaming collection over a bounded channel with backpressure, and the atomic transfer pattern (temp dir + rename, rollback on failure).

**Rationale**: Inboxes are an untrusted-content boundary; symlinks are the primary attack vector (loops, exfiltration, farms, races). Security-hardened defaults deny external links and bound all resources. See [Recursive Transfer](recursive-transfer.md), [Symlink Limitations](symlink-limitations.md), and [Security Considerations](security-considerations.md).

### 8. Shared Auth Parsing, Service-Owned Prefixes (D10)

**Decision**: JWT/Keycloak configuration is parsed once in `common` (`AuthConfig::from_env_prefixed(prefix)` + `build_auth_state`), while each service owns its variable namespace (`CITADEL_KEYCLOAK_URL`, `CITADEL_ALLOWED_ALGORITHMS`, ...); roles are not configuration but fixed per route group in `create_app` (`common::auth::roles`). `CITADEL_KEYCLOAK_URL` includes any path prefix (e.g. `/auth` for Keycloak < 17) instead of `/auth/` being hard-coded. See [Configuration](configuration.md#keycloak-authentication).

**Rationale**: Both services validate tokens identically, misconfigurations fail at startup with the variable named, and two services in one environment cannot accidentally share (or shadow) each other's settings — previously Citadel read unprefixed `KEYCLOAK_*` names, so its documented `CITADEL_KEYCLOAK_*` variables were ignored.

### 9. Dual Job-Route Auth + Service-to-Service Tokens (D11)

**Decision**:
- `/api/v1/job/callback` and `/api/v1/job/progress` sit outside the user JWT layer and accept either a Bearer JWT with Citadel `admin` or, with no `Authorization` header, the `citadel-job` credentials (`X-Citadel-Signature` + `timestamp` + `nonce`, decision 25). A present header is authoritative (no fall-through). See [Job Route Security](authentication.md#job-route-security).
- Citadel authenticates to Barbican with a Keycloak client-credentials token (`CITADEL_BARBICAN_CLIENT_ID` / `CITADEL_BARBICAN_CLIENT_SECRET`), cached, refreshed before expiry, and re-fetched once on a `401`. See [Barbican Integration](barbican-integration.md#authentication-to-barbican).
- Router construction lives in `citadel::create_app(AppState) -> Router` so the auth wiring is tested at the router level.

**Rationale**: Both paths were broken in production: the callback routes were inside the user JWT layer, so every `citadel-job` callback (which has no Keycloak identity, D9) was rejected with `401`, and Citadel sent no `Authorization` header, so every Citadel → Barbican call was rejected with `401`. Job pods keep a non-JWT edge (now per-job signatures, decision 25); operators get an audited admin path for manual job actions; the no-fall-through rule stops a low-privilege JWT from being combined with a job's signature.

### 10. Compensation After a Started Transition

**Decision**: If an operation fails after its Barbican `*/start` transition, Citadel issues the matching `*_failure` (and, for publish/delete, marks the job `failed`) best-effort and returns the original error — but never after a successful `executor.submit`. See [Barbican Integration](barbican-integration.md#compensation).

**Rationale**: Without it the inbox stays `creating`/`publishing`/`deleting` and the job counts toward the in-flight quota forever; compensating a live job would mark a running transfer failed.

### 11. Citadel Owns the Start of Every Operation (D-B1.1–D-B1.4)

**Decision**:
- Citadel's `*/start` calls are the only way an inbox enters `creating`, `publishing` or `deleting` (D-B1.1). Barbican's user handlers no longer change state before triggering Citadel; Barbican waits for Citadel's answer to a publish/delete trigger (D-B1.2).
- The create/publish/delete handlers run their state-changing work in a detached task (`job_start::run_detached`), so a client disconnect cannot stop it between `*/start` and `executor.submit` (D-B1.3).
- Barbican's `*/start` is idempotent for the same `job_id` (D-B1.4). After a `*/start` failure, Citadel removes the job row only when the failure proves nothing happened (404/409/422, or nothing was sent); otherwise it keeps the job and compensates.
- Barbican's 404/409/422 from `*/start` are passed through to Citadel's caller (previously they became 502).

**Rationale**: Barbican and Citadel both tried to make the `ready → publishing/deleting` step, so every publish/delete started through Barbican got a 422 at `*/start`. Deleting the job after an ambiguous failure could leave the inbox `publishing` with a job that no longer exists, with nothing to reconcile it. See [Barbican Integration](barbican-integration.md#compensation).

### 12. Shared Wire Types (D-B1.5)

**Decision**: All Barbican↔Citadel JSON bodies, including Citadel's trigger responses (`JobStartedResponse`, `CreateStartedResponse`) and the `ErrorBody` both services return, are defined once in `common::api`.

**Rationale**: Separate copies drifted: Barbican could not parse any successful Citadel response. See [common: API wire types](../../../common/src/docs/api.md).

### 13. The Metadata Poll Cancels Only on a Confirmed Status Change

**Decision**: During a publish, the inbox is re-read on every progress report (`CITADEL_PROGRESS_UPDATE_INTERVAL_SECS`, first one interval after the start) and the transfer is cancelled **only** when the inbox exists and is no longer `publishing`. Not found and read errors log a warning and the transfer continues. The inbox id is an `ObjectId`, and the collection is `CITADEL_MONGODB_INBOX_COLLECTION`. Logic: `jobs/metadata_poll.rs` (`observe` + pure `decide`).

**Revision (job pods without database access)**: the poll used to run **in the job pod**, which therefore got Citadel's MongoDB URI, credentials included, as a plain pod environment variable (readable by anyone who can read the Job or Pod objects). With it, a compromised job pod could write `jobs` and `callback_nonces` and settle any job without the callback secret. Now **Citadel** runs the check in `POST /api/v1/job/progress` and answers `{"acknowledged": true, "stop": true, "stop_reason": "..."}`; the job cancels its transfer on `stop`. Job pods hold no database credential, and Citadel's HTTP API is their only coordination channel (D9). The separate `CITADEL_JOB_METADATA_POLL_INTERVAL_SECS` is removed: the check runs at the progress cadence (default 30 s instead of 15 s), and a job that cannot reach Citadel keeps transferring, as it did when MongoDB was unreachable. Alternative considered: a dedicated read-only MongoDB user via `secretKeyRef`. Rejected: it still puts a database credential into every pod that processes untrusted content, plus a second user to manage.

**Rationale**: The poll used to query `_id` with the id as a string. Stored ids are `ObjectId`s, so it never matched, and "not found" cancelled every publish within milliseconds. The collection name was also hard-coded to `inboxes`, although Barbican's is configurable. A missing inbox is much more likely a configuration mistake than a real deletion (Barbican does not allow deleting a `publishing` inbox), so treating it as "cancel" turns a misconfiguration into failed publishes.

**Trade-off**: if the inbox really is gone, the transfer runs to the end and the completion callback then fails at Barbican; the job-status poller and compensation handle that path.

### 14. Job Pods See Citadel's Storage at Citadel's Paths

**Decision**: A publish job writes to `{CITADEL_PROTECTED_BASE_PATH}/{warehouse_path}`, using the `warehouse_path` stored on the job when it was created (`JobType::PublishInbox.warehouse_path`). Its inbox is `{CITADEL_INBOX_BASE_PATH}/{inbox_id}`. Both executors build these with `jobs/executor/mod.rs::job_path_env`. Kubernetes job pods mount `CITADEL_KUBE_INBOX_PVC` and `CITADEL_KUBE_PROTECTED_PVC` at exactly those base paths, so the paths need no translation. These volumes now come from the job volumes file (`CITADEL_KUBE_JOB_VOLUMES_FILE`, [decision 27](#27-external-symlinks-only-into-allowed-roots-job-volumes-from-a-file)), which replaces both PVC variables. Delete jobs get no `WAREHOUSE_PATH`.

> **Changed by [decision 28](#28-destinations-and-a-volume-catalog)**: there is no single protected base any more. A publish writes to `{destination path}/{warehouse_path}` for the destination stored on the job (`JobType::PublishInbox.destination`); `job_path_env` sets `WAREHOUSE_PATH` and, per job, `CITADEL_PROTECTED_BASE_PATH` to that destination path. Job pods mount the catalog volumes at their own mount paths, still Citadel's paths.

**Rationale**:
- Job pods used to mount an `emptyDir` at `/data` and get `/data/inboxes/<id>` and `/data/protected/<id>`. The inbox never existed there, and the pod's protected base (forwarded from Citadel) did not match `/data/protected`, so every Kubernetes publish and delete failed.
- Both executors also ignored the inbox's `warehouse_path` and wrote to `<protected>/<inbox_id>`, while Barbican, catalog and LTA were told `warehouse_path`, where nothing was. Writing to the documented location makes what they are told true; their payloads are unchanged.
- Storing the path on the job means the destination cannot change between job creation and submission, and the executors do not need a database read.
- Paths are checked lexically (`common::warehouse`) at Barbican create and Citadel publish, and for containment by `validate_warehouse_path` in the job, so a bad path fails early with a 400 instead of leaving the inbox `failed`.

**Rejected alternatives**: a fixed `/data` layout inside the pod (needs path translation for `CITADEL_PROTECTED_BASE_PATH` and every stored path); defaults for the claim names (a wrong guess surfaces only as a job pod stuck `Pending`).

### 15. The Callback Secret Is Required

**Decision**: Citadel refuses to start unless `CITADEL_JOB_CALLBACK_SECRET_FILE` holds a non-blank secret, for every executor. If a state without a secret is built in code, the worker path of the job routes answers `503`; it never falls back to timestamp + nonce alone. The `admin` JWT path is unaffected. The secret is now the **master** from which per-job keys are derived (decision 25); it never leaves Citadel and is not mounted into job pods (the former shared Secret `CITADEL_KUBE_CALLBACK_SECRET` is gone).

**Rationale**: The job routes sit outside the JWT layer (decision 11/D11). With no secret, a request without an `Authorization` header and with any fresh timestamp and nonce could complete or fail any job, which drives catalog/LTA notifications and Barbican transitions. Before, a missing file was ignored quietly at startup. One rule for all executors is simpler than a mode-dependent one; local development already uses `./dev/callback-secret`.

**Hot reload** is unchanged: the watcher only ever replaces the secret with a new non-blank value, so a running Citadel never loses it.

### 16. Atomic, Indexed, Expiring Callback Nonces

**Decision**: `callback_nonces` stores `created_at`/`expires_at` as BSON dates, has a unique index on `nonce` and a TTL index on `expires_at`, both created at startup (failure stops Citadel). A nonce is claimed with one upsert filtered on `{nonce, expires_at <= now}` (`db::claim_nonce`): a duplicate-key error means a live nonce, i.e. a replay. It expires at `timestamp + NONCE_TTL_SECS` (`nonce_expiry`).

**Rationale**:
- Dates were RFC 3339 strings, which TTL indexes ignore, so no nonce was ever deleted.
- With no index on `nonce`, every callback and progress report scanned the whole, growing collection.
- `find_one` then `insert_one` let two concurrent requests with one nonce both pass.
- Expiry counted from receipt left a replay window of up to `TIMESTAMP_SKEW_SECS` for a request stamped in the future; counting from the timestamp matches the acceptance window exactly.

**Alternative considered**: plain `insert_one` relying on the TTL monitor to free expired nonces. Rejected: the monitor runs about once a minute, so an expired row could block a legitimate reuse; the filtered upsert does not depend on its timing.

### 17. Cancel Is a Request; the Job Reports the Outcome

**Decision**: `POST /api/v1/job/{job_id}/cancel` moves a `running` job to `cancelling` and asks the executor to stop it (Kubernetes: delete the Job with `propagationPolicy: Background`; mock: SIGTERM), then returns `202`. `citadel-job` turns SIGTERM into its existing cancellation token, stops the transfer, and reports `interrupted` (recorded as `cancelled` for a `cancelling` job), or `completed` if it had already committed. `Cancelling` is not final, so that callback is processed normally and the real outcome wins. Jobs that never report are finished by the poller after `CITADEL_JOB_CANCEL_GRACE_SECS`: stop again, then `completed` if storage shows a commit (decision 19), else `cancelled` with Barbican `*_failure` code `cancelled`. The self-heal step covers `cancelled` jobs too.

**Rationale**: the old handler marked the job `cancelled` straight away and stopped there:
- Barbican was never told, so the inbox stayed `publishing`/`deleting` for good.
- The K8s delete orphaned the pod, and the mock never killed its process, so the work kept running.
- A transfer that then committed had its callback dropped (`cancelled` was terminal).
- An executor error left the job in `cancelling`, counting toward the queue limit forever.

**Stuck `queued` jobs**: a `queued` job older than `STALE_QUEUED_AFTER_SECS` (300 s, `handlers/job_start.rs`) means the start sequence never finished: Citadel died part-way, or the job was submitted but recording `running` failed (logged only, since the work is running). Such a job can be cancelled by an admin, and the poller cancels it by itself (`cancel_stale_queued_jobs`, error code `stale_queued`); both executors stop jobs by job id, so this reaches a job that has no recorded executor id. Before, only the 24 h max-duration timeout released it, holding a queue slot and leaving the inbox `publishing`/`deleting` meanwhile. The executor's status is not used to repair such a job to `running`: the job may never have been submitted, and a missing Job proves nothing about the outcome. The threshold is a constant, not a setting: it only has to exceed the start sequence (about 18 s worst case for Barbican `*/start` with the default client settings, plus the submit).

**Rules**: `running` jobs, and `queued` jobs once stale (a fresh `queued` job is still inside the start sequence → `409`, retry); an `interrupted` callback without a cancel request means the cluster stopped the pod and is not final (decision 20); if stopping the job keeps failing, the poller does not finish the cancel, because the work may still be running.

A pod killed hard after committing but before reporting ends `completed`: the poller reads the outcome from storage (decision 19).

### 18. No Job Write May Undo Another

**Decision**: every job write is version-checked (`{job_id, version}` + `$inc version`) or guarded by the states it may leave, and none replaces the whole document. The one exception, `push_job_error`, only appends to `errors`. The full list is in [State Machine → Job writes and their guards](state-machine.md#job-writes-and-their-guards-b14).

**Rationale**: after submit, the start sequence replaced the whole job document keyed by `job_id` alone. A fast job's callback could finish first (`completed`, version 1, with its result); the replace then put it back to `running` at version 0 and dropped the result. `record_running` now promotes only a job still as inserted, and otherwise just fills in a missing executor id. Compensation's `→ failed` had no guard and no version bump, so it could overwrite a final state, or be overwritten by a writer holding the old version.

### 19. Missed Callbacks Are Settled from Evidence, Through the Callback's Path

**Decision**: the executor reports `ExecutorJobState` (`Running`, `Succeeded`, `Failed`, `NotFound`). For a `running` job that has finished without a callback, the poller records `Completed` for `Succeeded`, `Failed` for `Failed`, and for `NotFound` reads the shared storage (`storage_shows_success`: the publish destination exists, or the deleted inbox is gone). Every terminal outcome, from the callback or the poller, goes through `jobs::finish::finish_job`. Finished jobs get `barbican_synced_at` once Barbican needs nothing more; the self-heal step reads only jobs without it.

**Rationale**:
- The poller marked every finished job without a callback `failed`, and the self-heal step then sent `publish_failure` for data that was committed.
- Kubernetes reported a missing Job (removed 1 h after it finished, or deleted by a cancel) as `Completed`, and the mock executor reported unknown jobs as `Running`, so the executor state could not be trusted.
- The self-heal step re-read every finished job on every tick, which grows without bound.
- One finishing path means a recovered success also notifies catalog/LTA and reaches Barbican exactly like a reported one.

**Evidence rules**: `citadel-job` exits 0 only after a successful transfer/delete, so `Succeeded` is reliable. With `atomic_transfer` the publish destination appears only at the commit rename and the path is unique per inbox, so its existence proves the commit; without it, the inbox must also be empty. Citadel sees the same storage at the same paths (decision 14).

**Remaining gap**: if the transfer commits but then fails to remove the inbox files, it reports `failed` although the data is published. That is a transfer bug, tracked separately.

### 20. Failed Runs Are Final; Cluster-Stopped Pods Are Rerun

**Decision**: Kubernetes jobs use `backoffLimit: 0` and a `podFailurePolicy`: `Ignore` pods with the `DisruptionTarget` condition (eviction including node drains, preemption, taint eviction, pod GC after node loss), so a replacement pod continues the job; `FailJob` on any non-zero exit of `citadel-job`. On SIGTERM without success the job reports `interrupted`, which is not final: Citadel records an `interrupted` entry and leaves the job `running` (or ends it `cancelled` if it was `cancelling`). The fourth interruption (`MAX_INTERRUPTIONS = 3`) removes the Job and fails it with `too_many_interruptions`. Every run is safe to repeat: the atomic transfer removes stale temp dirs and uses a commit marker (`{leaf}.citadel-commit`) to finish an interrupted cleanup instead of copying again; delete treats a missing inbox as done; taking ownership of the inbox accepts entries already owned by the service account, so it is repeatable too (decision 23). Requires Kubernetes >= 1.26 and `CITADEL_INBOX_ATOMIC_TRANSFER=true`.

**Rationale**: with `backoffLimit: 1`, a pod that exited 1 after reporting `failed` was run again, repeating a publish or delete that Barbican already considered failed. Simply disabling retries would turn every node drain into a failed publish that needs a user to act. The `DisruptionTarget` condition separates "the cluster stopped the pod" from "the job failed", so only the former is retried, by Kubernetes, without a user.

**Alternatives considered**: Citadel resubmitting a new Job per attempt (more moving parts: attempt numbers on callbacks, one Job name per attempt; the rerun-safety work is the same); retrying every failure (repeats real failures); a commit point stored in MongoDB through the progress endpoint (needs the pod to report and read it; a file next to the destination is atomic with the rename and needs nothing else).

**Limits**: the mock executor does not rerun (an interrupted mock job is settled by the poller); a pod stopped without the `DisruptionTarget` condition (e.g. a plain `kubectl delete pod`) fails the Job (rule 2) and the poller settles it.

### 21. Production Mode by Default; Strict Configuration

**Decision**: services run in production mode unless `CI_TESTING` is set to a non-empty value (`common::config::is_testing_mode`). Testing mode only allows a missing Keycloak URL (localhost default) and missing/static service tokens; every other check applies in both modes. Startup also rejects: an unparseable Keycloak or peer-service URL, empty realm/client ID, unsupported algorithm names, `0` for transfer and interval settings, an unknown executor name, and (Kubernetes) a missing `CITADEL_KUBE_CALLBACK_BASE_URL`.

**Rationale**: production checks were opt-in through `PRODUCTION=true` (exact string), so forgetting or mistyping it disabled them silently. The localhost check matched only the exact default URL; requiring the URL in production replaces it without guessing intent from host names (a localhost URL set deliberately, e.g. through a sidecar, is accepted). Citadel accepted values its job pods reject, so every job failed; the job callback host was hard-coded to `citadel.citadel.svc`.

### 22. Copy Only the File the Scan Approved

**Decision**: the transfer's scan records the `(device, inode)` of every file it approves (for an approved symlink, the resolved target's) and sends it with the path (`CopySource`). The copy worker opens regular entries with `O_NOFOLLOW` and checks the opened descriptor with `fstat`: a regular file with the same `(device, inode)`. Otherwise `SourceChangedDuringTransfer` fails the whole transfer at once (`TransferContext::abort`), with an audit event and a metric.

**Rationale**: submitters write directly on the filesystem (possibly NFS) and own their files, so they can change an inbox during a transfer; the chmod lock covers only the top-level directory and owners can undo it. Swapping `sub/a.txt` for a symlink to a file outside the inbox after the scan copied that file into the warehouse. Checking the opened descriptor closes the window whatever changed along the path; `O_NOFOLLOW` alone would only cover the last component.

**Alternatives considered**: stopping writes at the upload layer, freezing the whole tree (owners can undo it), moving the inbox out of reach (open NFS handles survive a rename), filesystem snapshots (Ceph possible, NFS not, and much more work), mounting only this inbox in the job pod (approved external symlinks may point elsewhere on the mount). All depend on infrastructure or are partial; the descriptor check works regardless of how uploads happen.

**Not covered**: hard links made before the scan (the submitter can already read those files) and in-place content changes of an approved file during the copy (same inode).

The full decision ledger lives in [Implementation Status](#implementation-status) and the per-topic documents above.

---

### 23. Inbox Ownership on the Storage: Take Ownership Before Work

**Decision** (DESIGN_GOALS F11): an inbox directory is owned by its user
(`InboxDB.owner.uid:gid`, from Barbican) while it is open. Before a publish
or delete does anything, the job **takes ownership** of the whole inbox
tree for the service account (`CITADEL_SERVICE_UID`/`_GID`):

- An **init container** (`citadel-job take-ownership`) does it, as uid 0
  with only `CAP_CHOWN`, `CAP_FOWNER` (set modes on what it just gave the
  service account) and `CAP_DAC_READ_SEARCH` (list the user's `0700`
  directories; read only). It has no job key, no MongoDB settings,
  and only the inbox volume and a shared `emptyDir`. It always exits 0 and
  writes its verdict to `/run/citadel/ownership.json`.
- The **main container** keeps its old privileges (service uid, no
  capabilities). It reads the report; a failed or missing report fails the
  job with the report's code, sent in the callback (`result.error`) and
  forwarded to Barbican as the inbox's failure code. Otherwise it checks
  that the inbox is service-owned and starts the transfer or delete; it
  changes no owners or modes itself.
- The walk is top-down, works on **file descriptors**, and **freezes each
  directory before listing it**: `fchownat` to the service account and
  `fchmodat` to `0700`, relative to the (already frozen) parent's
  descriptor, then `openat(O_DIRECTORY | O_NOFOLLOW)`, a `(dev, ino)` check
  against the listing, and listing through that descriptor. A publish also
  makes every regular file `0600`. Symlinks are changed themselves, never
  followed.
- **Publish is strict**: an entry owned by anyone but the inbox owner or the
  service account (`foreign_owner`), a non-directory with several hard links
  (`hard_link`), a FIFO/socket/device (`special_file`), or a name that is not
  UTF-8 or contains a control character (`invalid_file_name`: it would be
  mangled in results and the catalog, or forge log lines) fails the publish.
  **Delete is lenient**: it takes over every directory (needed to remove
  their entries) and leaves such entries alone, since unlinking them only
  needs the directory.
- Entries already owned by the service account pass, so a rerun (decision
  20) continues where the stopped pod was.
- The job records the owner's uid at creation (`JobType.owner_uid`), passed
  as `INBOX_OWNER_UID`.
- `CITADEL_INBOX_OWNERSHIP=off` skips all of it (and leaves directories
  service-owned); allowed only in testing mode.

**Rationale**:

- *Closes the in-place change gap*: the user could previously rewrite an
  approved file during the copy, because they owned it; the `chmod 555`
  lock on the top directory did not stop them. After the take-over they
  own nothing in the inbox. Only a file descriptor opened for writing
  before the take-over survives (accepted residual risk).
- *One mechanism*: the `InboxLock` (`chmod 555`) is removed.
- *Smallest privilege*: Kubernetes cannot give a non-root process a
  capability (no ambient capabilities), so the privileged step is a
  separate, short-lived container rather than the whole job running as root
  or a privilege drop inside one process. Published files stay owned by the
  service account.
- *Foreign owners and hard links* are the two ways an uploader could make
  the walk take over a file that is not theirs. Chowning such a file would
  hand another user's data to the service account (and publish it).
- *Verdict in a file, exit 0*: the main container reports the code through
  the normal callback; a failing init container would only show up as a
  failed pod.

**Revision (mode bits and descriptor walk)**: the first version only chowned
(path-based `lchown`, `read_dir`) and left modes to the main container.
A chown keeps the mode bits, so a directory the user had made `0777` stayed
writable for them: they could still add files to a "frozen" tree, and
could swap a sub-directory for a symlink between the check and the
listing, steering the root init container (which mounts every inbox) into
another user's inbox; in delete mode it would chown that inbox's
directories. Fixing modes in the same step as the chown, and walking by
descriptor, closes both. Cost: `CAP_FOWNER` in the init container.
Alternatives considered:

- *Fail a publish whose directories are group/other-writable after the
  chown* (no new capability): rejected as user-hostile (`chmod -R 777` is
  common) and it still leaves a delete exposed.
- *Mount only this inbox in the init container (`subPath`)*: rejected. The
  kubelet creates a missing `subPath` directory (as root), so a rerun after
  the inbox was removed would find a root-owned empty inbox and a publish
  rerun would fail with `foreign_owner`; the main container cannot use it
  at all, because it removes the inbox directory from the base. The
  descriptor walk already makes a redirect impossible.

**Requirements** (details and a verification checklist: [security considerations, Filesystem Requirements](security-considerations.md#filesystem-requirements)): storage whose clients may chown (CephFS; NFS only without
`root_squash`, which is not supported). Job pods no longer set `fsGroup`:
the kubelet would recursively change the group of the users' files on every
pod start.

**Not covered**: data a user wrote through a file descriptor opened before
the take-over and still open (the copy can be torn while its checksum
verifies; accepted risk with a candidate mitigation in
[security considerations](security-considerations.md#accepted-risks), 1a); a
root-level actor.

### 24. A Setuid Helper Gives New Inboxes to Their Users

**Decision** (DESIGN_GOALS F11): the Citadel service runs as its
unprivileged service account. To make a new inbox directory the user's, it
creates `{inbox_base}/{id}` itself (mode `0700`) and runs
`citadel-mkinbox <id> <uid> <gid>`, a small binary installed **setuid
root** (`storage::mkinbox`), which chowns that one directory. The helper:

- reads the inbox base only from the root-owned, not group/other-writable
  `/etc/citadel/mkinbox.conf` (fixed in code; no environment, no argument);
- accepts only a 24-hex-character id and ids in `min_id..=max_id` that are
  not reserved (`nobody`, 65535, `(uid_t)-1`, which `fchownat` treats as
  "unchanged" and would make the chown a silent no-op);
- runs only for the owner of the inbox base (the service account);
- opens the entry `O_PATH | O_NOFOLLOW`, requires a directory owned by the
  caller (new) or already by the target (retry), and chowns that
  descriptor (`AT_EMPTY_PATH`);
- needs only `CAP_CHOWN` (the Citadel pod's bounding set keeps nothing
  else).

Citadel checks at startup (production, ownership enforced) that the helper
is root-owned with the setuid bit and that its config names
`CITADEL_INBOX_BASE_PATH`.

**Options considered** (the user favoured 3 or 4; 3 was the least work):

| Option | How | Pros | Cons |
|--------|-----|------|------|
| 1. POSIX ACL | Citadel owns the directory (`0700`) and grants the user `rwx` with an access + default ACL | No privilege at all; fast; the user cannot change the top directory | Needs ACL support on the storage; mask semantics are subtle; the user does not own the top directory |
| 2. Create as a job | A `create` job whose init container does mkdir + chown | Citadel stays fully unprivileged; reuses job tracking, callback and poller | Pod scheduling latency (seconds); create becomes asynchronous with new callback/poller cases; most code |
| **3. Setuid helper** (chosen) | This decision | Small, fast, no new protocol or process to run | Citadel needs `allowPrivilegeEscalation: true`; a setuid binary in the image is attack surface (hence the checks above) |
| 4. Privileged sidecar | A root container with `CHOWN` answering requests on a Unix socket in a shared `emptyDir` | Main process keeps `no_new_privs`; fast | Another process to deploy and monitor; an IPC protocol to design and secure |

**Consequences**: the Citadel pod runs with `runAsUser` = the service uid,
`allowPrivilegeEscalation: true`, capabilities `drop: [ALL]`,
`add: [CHOWN]` (for a non-root process `CHOWN` is not effective; it only
keeps the capability in the bounding set for the setuid helper). The inbox
base must be owned by the service uid with mode `0711` or `0755`, so users
can reach their inbox and the helper can search the base. Job pods use the
same image but run with `allowPrivilegeEscalation: false`, so the setuid
bit has no effect there. Option 4 remains the way to drop
`allowPrivilegeEscalation` from Citadel later.

### 25. Each Job Signs Its Requests With Its Own Key

**Decision**: a job proves *which* job it is. Citadel's callback secret
(`CITADEL_JOB_CALLBACK_SECRET_FILE`, decision 15) becomes a **master** that
never leaves Citadel. Each job gets only its own key:

```text
job_key   = hex(HMAC-SHA256(master, "citadel job key v1\0" || job_id))
signature = "v1=" || hex(HMAC-SHA256(job_key, "v1\n" || METHOD || "\n" || PATH || "\n" || hex(SHA-256(body))))
```

- `job_start` derives the key and passes it to `JobExecutor::submit(job,
  job_key)`. The Kubernetes executor puts it in a per-job Secret
  `citadel-job-{job_id}-key` (created just before the Job, then owned by
  the Job so Kubernetes deletes it with the Job; also deleted on cancel and
  when the Job cannot be created), mounted at `/etc/citadel/job-key`. The
  mock executor writes a `0600` file that is removed when the process
  exits. `citadel-job` reads it from `CITADEL_JOB_KEY_FILE`.
- `citadel-job` sends `X-Citadel-Signature` on every callback and progress
  report. `middleware::job_auth` reads the raw body (at most 64 KiB), takes
  `job_id` from it, derives that job's key and verifies the signature
  (constant time) over the method, the path the client used
  (`OriginalUri`) and the exact body bytes. The handler then checks that the
  body names the same job, and the timestamp window and single-use nonce
  (decision 16), which are inside the signed body.
- Without a loaded master, both the job routes (503) and job starts fail:
  no job could authenticate.
- Logic: `jobs/job_key.rs` (shared by Citadel and `citadel-job`).

**Rationale**: before, one shared secret was mounted into every job pod and
sent verbatim in `X-Callback-Secret`, and `job_id` came from the body. Any
job pod (which processes untrusted content) could therefore settle **any**
job: report `completed` for a publish that never ran (Barbican
`publish_complete`, catalog and LTA notifications) or `interrupted` for
someone else's job. `timestamp` and `nonce` were not covered by any MAC.
Now a pod holds no other job's key and cannot learn the master; changing
any byte of a request breaks its signature.

**Alternatives considered**:

| Option | Why not |
|--------|---------|
| Projected service-account token (audience `citadel`), verified with the TokenReview API and mapped to the job via pod labels | One Kubernetes API call per callback, more RBAC, and the mock executor would need a different path |
| Keep the shared secret, add a request MAC | Any job could still act for any other job |
| Accept terminal callbacks only from `running`/`cancelling` | Breaks fast jobs: a job is recorded `running` only after `submit` returns, and its callback may arrive first (`job_start::record_running`). With per-job keys only the job itself can report, so the state rule adds nothing |

**Requirements**: Citadel's service account needs `create`, `patch` and
`delete` on `secrets` in the job namespace (besides `jobs`). The shared
`CITADEL_KUBE_CALLBACK_SECRET` Secret in the job namespace is no longer
used.

**Not covered / trade-offs**:

- **Rotating the master** invalidates the keys of jobs already running:
  their remaining progress reports and final callback are refused. The
  poller still settles those jobs from the executor state and the storage
  evidence (decision 19), so results are not lost, only reported later.
  Rotate between batches, or extend `callback_secret` to accept the previous
  master for a while if this becomes a problem.
- A **compromised Citadel** can derive every key (it has the master); that
  is no worse than before.
- An admin JWT (operator path) still acts on any job, by design.

### 26. A Byte Budget per Publish

**Decision**: one publish may write at most its **byte budget**: the
smaller of

- the global cap `CITADEL_INBOX_MAX_TOTAL_BYTES` (required in production;
  Citadel refuses to start without it, and `citadel-job` refuses to publish
  without it outside testing mode), and
- the inbox's **declared size** (`InboxDB.size`, snapshotted on the job as
  `PublishInbox.declared_size` and passed as `INBOX_DECLARED_BYTES`) plus
  `CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT` (default 10 %). A declared
  size of `0` means "not declared": only the cap applies.

It is checked twice (`storage::transfer::ByteBudget`):

1. after the integrity scan, against the scan's total (fail before copying);
2. in the copy loop, per chunk, against the bytes **actually written** by
   all workers together (`TransferCounters::reserve_bytes`). Exceeding it
   aborts the whole transfer; nothing is committed.

The failure code is `max_total_bytes_exceeded` (cap) or
`declared_size_exceeded` (declared size); both are forwarded to Barbican as
the inbox's failure, so the user learns which limit they hit.

**Rationale**: there was a file-count limit but no byte limit, so one inbox
could fill the warehouse filesystem and fail every other publish. The scan's
total cannot be trusted as the limit: it counts a directory reached through
several symlinks once while the copy writes it each time (up to
`max_symlink_references`), it uses apparent sizes (a sparse file costs the
user almost nothing but is written densely), files can grow during the copy
(a descriptor opened before the take-over), and the scan can be disabled.
Counting written bytes covers all of these. The global cap is the real
protection; the declared size is user-controlled and stops accidents (a
publish much larger than announced).

**Alternatives considered**: declared size only (a user can declare any
size); global cap only (the declared size would stay meaningless);
rejecting sparse files (legitimate data formats use them; counting their
apparent size is enough); an exact scan that mirrors the collector's symlink
rules (duplicates the collector's logic and still misses growth during the
copy).

**Not covered**: the disk-space check still uses the scan's total, so with
symlinked duplicates it can pass and the copy can then hit `ENOSPC`; the
budget bounds that. Choose a cap well below the warehouse's free space. The
budget is per publish, not per user.

### 27. External Symlinks Only Into Allowed Roots; Job Volumes From a File

> **Superseded in part by [decision 28](#28-destinations-and-a-volume-catalog)**:
> the job volumes file format below (inline `inbox`/`protected` sources,
> `link_sources` with `mount_path`/`source`) and the rule that the warehouse
> is always forbidden for symlinks are replaced there (volume catalog plus
> places; destinations readable when listed as link sources; `.citadel-`
> components refused). The rest still applies.

**Decision**: a symlink in an inbox whose target (after resolving every link)
lies outside the inbox is published only if the canonical target is under
an **allowed root** and under none of the **forbidden areas**: the inbox base
(other users' inboxes), the warehouse (`CITADEL_PROTECTED_BASE_PATH`), and
Citadel's own job paths `/etc/citadel` and `/run/citadel`
(`storage::transfer::ExternalPolicy`, used by both the scan and the copy).
The boolean `CITADEL_INBOX_ALLOW_EXTERNAL_SYMLINKS` is removed; setting it
is a startup error.

- **Roots, Kubernetes**: the `link_sources` of the job volumes file
  (`CITADEL_KUBE_JOB_VOLUMES_FILE`). Each is mounted **read-only** at its
  `mount_path` in the job's main container (not in the take-over init
  container), and that path is a root. Setting
  `CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS` as well is a startup error (one
  source of truth).
- **Roots, mock executor**: `CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS`
  (comma-separated absolute paths).
- Roots reach jobs as `CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS`. At startup
  (service and job) each root must be absolute with plain segments, not `/`,
  without `,`, and must not equal, contain or lie inside the inbox base, the
  warehouse or `/etc/citadel` / `/run/citadel`. At transfer time roots and
  areas are canonicalized, so a root that is a symlink into a forbidden area
  grants nothing there, and a root that is not mounted grants nothing.
- **No owner check** (decided with the user): the job reads as the service
  account, so anything under a root that the service account can read can
  be published by any user who links to it. Operators must only list roots
  whose content every inbox owner may publish.

**Job volumes file** (`jobs/executor/job_volumes.rs`), which replaces
`CITADEL_KUBE_INBOX_PVC` / `CITADEL_KUBE_PROTECTED_PVC` (setting either is a
startup error):

```json
{
  "inbox":     { "hostPath": { "path": "/data/inboxes", "type": "Directory" } },
  "protected": { "nfs": { "server": "nfs.example.org", "path": "/warehouse" } },
  "link_sources": [
    { "mount_path": "/data/user", "source": { "hostPath": { "path": "/data/user" } } }
  ]
}
```

Each value is a Kubernetes volume source without `name`, limited to
`hostPath`, `nfs`, `persistentVolumeClaim`, `cephfs` and `csi`; unknown keys
are refused. `inbox` is mounted at `CITADEL_INBOX_BASE_PATH` (main and init
container), `protected` at `CITADEL_PROTECTED_BASE_PATH`. Required with the
Kubernetes executor.

**Rationale**: with the boolean set, a publish copied anything the job pod
could read into the user's warehouse path: the warehouse itself, every inbox
on the shared volume (including service-owned ones being published), the
job's key, the image's files. Users do need to link to unmanaged areas of
the shared filesystem, so the option is narrowed to explicit roots rather
than removed. The deployment mounts the shared filesystem with `hostPath`
(Ceph mounted on every host) and NFS; PVC names could not express that, so
job volumes come from the operator in Kubernetes' own schema. The allowed
volume types are storage only: a Secret or ConfigMap as a link source would
let users publish its content through a symlink. A whole pod template was
not adopted: it could override the security context and the take-over init
container.

**Alternatives considered**: removing external symlinks entirely (users need
the unmanaged areas); a conservative POSIX check that the inbox owner could
read the target (not adopted, see above); a plain list of `hostPath` roots
(cannot express NFS or CSI).

**Not covered**: several warehouse destinations (publishing into different
areas of Ceph or the NFS storage). Added by decision 28.

### 28. Destinations and a Volume Catalog

**Decision**: the warehouse is split into named **destinations**; an inbox
names one (`InboxDB.destination`) and publishes to `{destination path}/
{warehouse_path}`. Job storage is described in Citadel's own terms
(`jobs/executor/job_volumes.rs`), not as Kubernetes volume names.

- **Barbican**: `BARBICAN_DESTINATIONS` (names) and
  `BARBICAN_DEFAULT_DESTINATION`, used when a create names none. The
  resolved name is stored, so changing the default never moves inboxes.
  Path uniqueness and nesting (Barbican decision 14) apply within one
  destination (index `{destination, warehouse_path}`).
- **Citadel**: `CitadelConfig.destinations` (name → path). With
  Kubernetes they come from `CITADEL_KUBE_JOB_VOLUMES_FILE`:

  ```json
  {
    "volumes": {
      "ceph-sim": { "mount_path": "/data/sim",
                    "source": { "hostPath": { "path": "/data/sim", "type": "Directory" } } },
      "ceph-in":  { "mount_path": "/data/inboxes",
                    "source": { "hostPath": { "path": "/data/inboxes", "type": "Directory" } } },
      "raw-nfs":  { "mount_path": "/mnt/raw",
                    "source": { "nfs": { "server": "nfs.example.org", "path": "/raw" } } }
    },
    "inbox": { "path": "/data/inboxes", "volumes": ["ceph-in"] },
    "destinations": {
      "sim": { "path": "/data/sim/warehouse", "volumes": ["ceph-sim"] },
      "raw": { "path": "/mnt/raw/warehouse",  "volumes": ["raw-nfs"] }
    },
    "link_sources": [ { "path": "/data/sim", "volumes": ["ceph-sim"] } ]
  }
  ```

  A **volume catalog** (name → Kubernetes volume source + mount path) and
  **places** (inbox, destinations, link sources: a path plus the catalog
  volumes that reach it). With the mock executor:
  `CITADEL_DESTINATIONS=name=/path,...` (default `warehouse=./data/protected`).
- **Mount rule** (`JobVolumes::mounts_for`): a job's main container gets
  the inbox's and its own destination's volumes **read-write**, link-only
  volumes **read-only**, a volume needed both ways once **read-write**, and
  no other destination. The take-over init container gets the inbox's
  volumes only.
- **Job paths**: `WAREHOUSE_PATH` and `CITADEL_PROTECTED_BASE_PATH` (the
  job's warehouse root for the transfer's containment check) come from the
  job's destination (`JobType::PublishInbox.destination`, snapshotted from
  the inbox). The poller's storage evidence uses the same path.
- **Symlink policy** (`storage::transfer::ExternalPolicy`, replacing parts
  of decision 27): allowed under a link-source path; refused under the
  inbox base, under Citadel's own paths, and for any path component
  containing `.citadel-` (another publish's temporary directory or commit
  marker, or this job's own output). A destination, the job's own
  included, is readable only if listed as a link source.
- **Validation** (startup): destination and volume names; catalog sources
  are storage types only, `hostPath` must set `type: Directory`; mount
  paths distinct and not nested; each place under one of its own volumes;
  every referenced volume known; the file's `inbox.path` equals
  `CITADEL_INBOX_BASE_PATH`; destinations do not overlap each other or the
  inbox base. Create and publish refuse unknown destinations (400).

**Rationale**: several warehouse areas (Ceph directories, a new NFS
export) must be publishable. A destination is "where publishes land", not
"a Kubernetes volume": several destinations or link sources can live on one
volume (one Ceph mount per `/data/XXX`), and a volume can serve as a
destination for one job and a link source for another. An explicit field
was chosen over "the first path segment picks the destination" so paths
stay meaningful inside each area. Mounting only what a job needs keeps a
job from writing into another destination.

**Alternatives considered**: the first path segment selecting the
destination (no API change, but paths would encode storage layout); one
Kubernetes volume per destination with no catalog (cannot express several
places on one mount); a whole pod template (could override the security
context and the take-over init container).

**Not covered / documented risks**:

- **Volume-source overlap is not checked** (decided with the user). Mount
  paths are compared, sources are not: a link source whose host directory
  contains the inbox base or a destination (e.g. a `hostPath` of `/data`)
  exposes other users' inboxes, or published and in-progress data, to
  symlinks. Operators must keep link sources disjoint from inbox and
  destination storage at the source level.
- **Read-only mounts are not recursive**: filesystems mounted below a
  link-source volume's host path stay writable. `recursiveReadOnly` needs
  Kubernetes ≥ 1.30; our `k8s-openapi` targets 1.28.
- `hostPath` volumes need the job namespace's Pod Security exemption
  (already needed for the take-over init container's capabilities).
- The Citadel pod must mount every catalog volume at its mount path
  (create, the poller's evidence and the job-route checks use the paths).
- Barbican's and Citadel's destination names must match; a name only
  Barbican knows fails the inbox at create (Citadel answers 400).
- Per-destination access control is not implemented (any user, any
  destination). Destination entries are objects, so allowed groups can be
  added later without a format change.
- Catalog and LTA notifiers (not wired yet) will need the destination in
  their payloads.

## Implementation Status

The source tree implements the full core framework plus the recursive,
symlink-safe transfer engine. Everything below is as it stands in the code
today.

### Implemented

- HTTP server with routing, `/health`, `/ready` (axum 0.8)
- JWT validation with JWKS caching, algorithm whitelist, `alg: none` rejection
- Role-based authorization (`admin` / `write` / `read`; there is no `internal` role — D9)
- Auth config parsed by `common::AuthConfig::from_env_prefixed("CITADEL")` (D10)
- Job routes accept an admin JWT or a `citadel-job` request signed with its own job key (decision 25); router built by `create_app` (D11)
- Citadel → Barbican service token (client credentials, cached, refresh-on-401) (D11)
- Compensation (`*_failure` + job `failed`) after post-start failures in create/publish/delete
- MongoDB connectivity and `jobs` / `callback_nonces` collection helpers
- Job model (`JobDB`); per-type in-flight quota (`count_in_flight_jobs`, 429 when saturated — D8)
- Barbican client (`InboxTransitioner`) with exponential-backoff retry, 409 conflict handling, and a circuit breaker (30 s cooldown, then a single half-open test call)
- Storage manager with path traversal validation
- **Inbox take-over** before every publish/delete (init container, decision 23)
- **Recursive file transfer engine**: recursive tree walk with
  symlink loop detection (active-chain `(dev, ino)`), multi-layer external
  symlink validation, TOCTOU-safe chain resolution, producer/consumer
  pipeline over a bounded channel, parallel chunked copy, SHA-512 verify,
  per-file atomic rename, temp-dir + rename **atomic commit**, manifest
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
- Callback handler with **per-job signature** (constant-time, decision 25) +
  timestamp + nonce validation, job status updates, catalog/LTA notify hooks
- **Kubernetes executor**: real K8s Job spec creation, `submit`/`cancel`/`status`
- **Mock executor**: spawns local `citadel-job` processes for end-to-end tests
- **Catalog / LTA notifiers**: `NoOp` + `Http` implementations (wired as
  `NoOp` in `main.rs` by default)
- **Background job poller** (`polling/job_status.rs`): settles jobs whose
  callback was missed from executor state and storage evidence, timeouts,
  stale `queued`/`cancelling` jobs, and Barbican self-heal (decision 19)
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

- **JWKS Caching**: 60-second refresh (configurable), 1/minute rate limit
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
3. **Job routes** (callback/progress): admin JWT, or (no `Authorization` header) `X-Citadel-Signature` with the job's own key (constant-time verify; master hot-reloaded; decision 25) + timestamp + nonce validation (D11)
4. **Outbound to Barbican**: client-credentials service token with `barbican` in `aud` (D11)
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
