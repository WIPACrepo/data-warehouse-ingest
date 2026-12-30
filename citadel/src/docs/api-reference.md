# Citadel API Reference

Complete documentation for all Citadel HTTP API endpoints.

## Table of Contents

- [Overview](#overview)
- [Authentication](#authentication)
- [Inbox Endpoints](#inbox-endpoints)
  - [Create Inbox Directory](#create-inbox-directory)
  - [Publish Inbox](#publish-inbox)
  - [Delete Inbox](#delete-inbox)
- [Job Endpoints](#job-endpoints)
  - [Get Job](#get-job)
  - [List Jobs](#list-jobs)
  - [Cancel Job](#cancel-job)
- [Job Callback Endpoint](#job-callback-endpoint)
- [Transfer Error & Audit Event Types](#transfer-error--audit-event-types)
- [Health Endpoints](#health-endpoints)
- [Error Responses](#error-responses)

---

## Overview

Citadel exposes a small, command-style HTTP API (rather than CRUD) for orchestrating inbox and job operations. User routes under `/api/v1/` require a JWT with the route's role (`read`/`write`/`admin`, see [Role-Based Authorization](#role-based-authorization)); the job routes (`/api/v1/job/callback`, `/api/v1/job/progress`) accept an admin JWT **or** a `citadel-job` request signed with its own job key (D11); `/health` and `/ready` are public. The router is built by `citadel::create_app` ([`lib.rs`](../lib.rs)).

The endpoints map to the following handlers (see [`src/handlers/`](../handlers/)):

| Method | Path | Handler | Role |
|--------|------|---------|------|
| `POST` | `/api/v1/inbox/{id}/create` | `create_inbox` | write |
| `POST` | `/api/v1/inbox/{id}/publish` | `publish_inbox` | write |
| `POST` | `/api/v1/inbox/{id}/delete` | `delete_inbox` | write |
| `GET` | `/api/v1/job/{job_id}` | `get_job` | read |
| `GET` | `/api/v1/jobs` | `list_jobs` | read |
| `POST` | `/api/v1/job/{job_id}/cancel` | `cancel_job` | admin |
| `POST` | `/api/v1/job/callback` | `job_callback` | admin JWT, or per-job signature+timestamp+nonce |
| `POST` | `/api/v1/job/progress` | `job_progress` | admin JWT, or per-job signature+timestamp+nonce |
| `GET` | `/health` | `health` | none |
| `GET` | `/ready` | `ready` | none |

### Base URL

```
http://<citadel-host>:8081
```

### API Version

All operational endpoints are versioned under `/api/v1/`.

> **Note**: This endpoint set reflects the current source code (handlers in [`src/handlers/`](../handlers/)).

---

## Authentication

### JWT Token Requirements

All `/api/v1/` endpoints except the job routes require a JWT in the `Authorization` header (for the job routes see [Job Callback Endpoint](#job-callback-endpoint)):

```http
Authorization: Bearer <jwt_token>
```

### Token Validation

Citadel validates JWT tokens with the following checks (see [`auth/jwt_validator.rs`](../../../common/src/auth/jwt_validator.rs)):

1. **Header algorithm**: must be in `CITADEL_ALLOWED_ALGORITHMS` (default `RS256`); `alg: none` is explicitly rejected
2. **Key ID**: the `kid` must match an entry in the Keycloak JWKS
3. **Signature**: verified using the JWKS public key
4. **Expiration**: must not be expired (leeway used)
5. **Issuer**: must match the configured Keycloak realm issuer
6. **Audience**: must match `CITADEL_KEYCLOAK_CLIENT_ID`
7. **Role gate** (middleware): the token must carry a role the route group accepts (table below; set in `create_app`, not configurable)

### Role-Based Authorization

| Endpoint | Required Role(s) |
|----------|------------------|
| Create / Publish / Delete inbox | `write` or `admin` |
| Get / List jobs | `read` or `write` or `admin` |
| Cancel job | `admin` only |
| Job callback / progress | `admin` (JWT), or no JWT + `X-Citadel-Signature` (per-job key) + timestamp + nonce (see below) |
| `/health`, `/ready` | none |

Roles are read from the `resource_access.citadel.roles` claim and checked only by the router's per-group middleware (`common::auth::roles`: `READERS`, `WRITERS`, `ADMINS`); handlers do not check roles. A `403 forbidden` with message "Missing required role" comes from that gate.

---

## Inbox Endpoints

### Create Inbox Directory

Creates the physical inbox directory for an existing inbox.

**Request:**
```http
POST /api/v1/inbox/{id}/create
Authorization: Bearer <jwt_token>
Content-Type: application/json
```

**Required Role:** `write` or `admin`

**Path Parameter:**
- `id` — the MongoDB `ObjectId` of the inbox

**Request Body** — `common::api::CreateInboxRequest`:
```json
{
  "destination": "warehouse",
  "warehouse_path": "/data/warehouse/example"
}
```

`destination` (required) is the inbox's destination, already resolved by
Barbican; it must be one of Citadel's destinations (`CITADEL_DESTINATIONS`
or the job volumes file, [architecture decision 28](architecture.md#28-destinations-and-a-volume-catalog)).

**Behavior:**
1. Refuses an unknown `destination` with `400 validation_error` (before any read or Barbican call)
2. Reads inbox metadata from the shared MongoDB (`inboxes` collection, read-only) and validates the inbox doesn't already have an `inbox_path`
3. Barbican `create/start` (inbox → `creating`). Steps 3–5 run in a detached task, so a client disconnect cannot stop them part-way (D-B1.3)
4. Creates `CITADEL_INBOX_BASE_PATH/{inbox_id}/`
5. Barbican `create/complete`
6. **Compensation**: if step 4 or 5 fails, or step 3 fails ambiguously (timeout/5xx — it may have committed), Citadel calls Barbican `create/failure` (`storage_error` / `barbican_error`, inbox → `failed`) best-effort and returns the original error. The directory is kept (creation is idempotent, so a retry reuses it). If Barbican definitely rejects step 3 (404/409/422), that error is returned unchanged

**Response (201 Created)** — `common::api::CreateStartedResponse`:
```json
{
  "inbox_id": "507f1f77bcf86cd799439011",
  "inbox_path": "/data/inboxes/507f1f77bcf86cd799439011",
  "status": "ready"
}
```

**Errors:**
- `400 validation_error` — unknown `destination` (Barbican's and Citadel's destination names do not match)
- `404` — inbox not found (invalid ObjectId, or Barbican's `404` passed through)
- `409` — another job owns the inbox (Barbican's `409` passed through)
- `422` — inbox already has a path assigned, or Barbican's `create/start` refused the state
- `403` — insufficient role

---

### Publish Inbox

Starts an asynchronous publish job that moves inbox files into the protected warehouse.

**Request:**
```http
POST /api/v1/inbox/{id}/publish
Authorization: Bearer <jwt_token>
```

**Required Role:** `write` or `admin`

**Path Parameter:**
- `id` — the MongoDB `ObjectId` of the inbox

**Behavior:**
1. Reads inbox metadata from the shared MongoDB (`inboxes` collection, read-only)
2. Validates the inbox has an `inbox_path` (i.e., it was created), that its `warehouse_path` contains only plain segments (`common::warehouse`) and that its `destination` is one Citadel knows, else `400 invalid_publish_parameters`
Steps 3–6 run in a detached task (`handlers/job_start.rs`), so a client disconnect cannot stop them part-way (D-B1.3).

3. Creates a `PublishInbox` job record in MongoDB (status `queued`), storing the inbox's `destination` and `warehouse_path`; the job writes to `{destination path}/{warehouse_path}`
4. Quota check (in-flight MongoDB count) — `429` if at/above `CITADEL_QUEUE_PUBLISH_RATE_LIMIT`; the job row is removed
5. Transitions the inbox `ready → publishing` via Barbican `publish/start` — the only place this happens (D-B1.1)
   - Barbican `404`/`409`/`422`: the job row is removed and the same status is returned
   - Ambiguous failure (timeout, 5xx after retries): the start may have committed, so Citadel calls `publish/failure` (`barbican_error`), marks the job `failed`, and returns `502`
6. Submits the job to the executor; updates the job to `running` with the executor id
7. **Compensation**: if the executor submission fails, Citadel calls Barbican `publish/failure` with `executor_error` (inbox → `failed`) and marks the job `failed` with an error entry, so it leaves the in-flight quota; best-effort, the original error is returned. If submission succeeded but recording the executor info fails, the error is only logged and the request still returns `202` (the job is running and must not be compensated)

**Response (202 Accepted)** — `common::api::JobStartedResponse`:
```json
{
  "job_id": "58a3e4c0-...",
  "inbox_id": "507f1f77bcf86cd799439011",
  "status": "running",
  "job_type": "publish",
  "message": "publish job submitted"
}
```

**Errors:**
- `400 invalid_publish_parameters` — the inbox's `warehouse_path` is empty, root-only, or contains `.`/`..`, or its `destination` is unknown to Citadel (no job is created)
- `404` — inbox not found (Citadel's lookup, or Barbican's `404` passed through)
- `409` — another job owns the inbox (Barbican's `409` passed through)
- `422` — inbox not created yet (no `inbox_path`), or Barbican's `publish/start` refused the state (e.g. not `ready`)
- `429` — publish queue full
- `500` — job insertion failed
- `502` — Barbican did not answer `publish/start` (compensated, see step 5)
- `503` — Barbican circuit breaker open, or no service token
- `403` — insufficient role

> **Note**: The actual file transfer is executed by `citadel-job` (K8s/process) and reported back via the [Job Callback](#job-callback-endpoint).

---

### Delete Inbox

Starts an asynchronous job that deletes the inbox directory.

**Request:**
```http
POST /api/v1/inbox/{id}/delete
Authorization: Bearer <jwt_token>
```

**Required Role:** `write` or `admin`

**Path Parameter:**
- `id` — the MongoDB `ObjectId` of the inbox

**Behavior:**
1. Checks the inbox exists in the shared MongoDB (`404` otherwise). It does **not** require an `inbox_path`: an inbox whose create failed has none and must still be deletable. Whether the inbox may be deleted is decided by Barbican's `delete/start` (`ready|failed` only)
2. The job removes `{CITADEL_INBOX_BASE_PATH}/{inbox_id}`; a directory that does not exist counts as deleted (so a create that failed before or after making the directory are both handled)
3. Creates a `DeleteInbox` job record in MongoDB (status `queued`)
4. Quota check (in-flight MongoDB count) — `429` if at/above `CITADEL_QUEUE_DELETE_RATE_LIMIT`
5. Transitions the inbox `ready|failed → deleting` via Barbican `delete/start` (same failure handling as publish)
6. Submits the job to the executor; updates the job to `running` with the executor id
7. **Compensation**: as for publish — a failed submission triggers `delete/failure` (`executor_error`) and marks the job `failed`

Steps 3–6 run in the same detached task as publish.

**Response (202 Accepted):**
```json
{
  "job_id": "58a3e4c0-...",
  "inbox_id": "507f1f77bcf86cd799439011",
  "status": "running",
  "job_type": "delete",
  "message": "delete job submitted"
}
```

**Errors:** same shape as [Publish Inbox](#publish-inbox), except that there is no `inbox_path` check and no `400` for the warehouse path; `422` means Barbican's `delete/start` refused the state (e.g. `published`).

---

## Job Endpoints

### Get Job

Retrieves detailed status for a single job.

**Request:**
```http
GET /api/v1/job/{job_id}
Authorization: Bearer <jwt_token>
```

**Required Role:** `read`, `write`, or `admin`

**Path Parameter:**
- `job_id` — the unique job identifier (UUID string)

**Response (200 OK):**
```json
{
  "job_id": "58a3e4c0-...",
  "inbox_id": "507f1f77bcf86cd799439011",
  "job_type": "publish",
  "status": "running",
  "progress": {
    "total_files": 10,
    "processed_files": 5,
    "total_bytes": 1048576,
    "processed_bytes": 524288,
    "phase": "copying",
    "last_updated": "2024-01-01T00:05:00Z"
  },
  "errors": [],
  "result": null
}
```

`status` is the snake_case [`JobStatus`](state-machine.md#job-statuses), as stored: `queued`, `running`, `completed`, `failed`, `cancelling`, `cancelled`, `timed_out` (it used to come out as `timedout`).

`progress` is the latest report from `citadel-job` (`POST /api/v1/job/progress`), stored while the job is `queued`/`running`/`cancelling`; it is `null` until the first report. (Earlier versions never stored it.)

**Errors:**
- `404` — job not found
- `403` — insufficient role

---

### List Jobs

Lists jobs with optional filtering.

**Request:**
```http
GET /api/v1/jobs?status=running&inbox_id=507f...&limit=100
Authorization: Bearer <jwt_token>
```

**Required Role:** `read`, `write`, or `admin`

**Query Parameters:**
- `status` — filter by job status (optional): one of the values above; anything else is `400 validation_error`
- `inbox_id` — filter by inbox ObjectId (optional); not an ObjectId → `400 validation_error`
- `limit` — maximum results (default `100`); `0` → `400 validation_error` (MongoDB reads 0 as "no limit"); values above `1000` are clamped

**Response (200 OK):**
```json
{
  "jobs": [
    {
      "job_id": "58a3e4c0-...",
      "inbox_id": "507f1f77bcf86cd799439011",
      "job_type": "publish",
      "status": "completed",
      "created_at": "2024-01-01T00:00:00Z"
    }
  ]
}
```

Jobs are sorted by `created_at` descending.

---

### Cancel Job

Cancels a running (or queued) job.

**Request:**
```http
POST /api/v1/job/{job_id}/cancel
Authorization: Bearer <jwt_token>
```

**Required Role:** `admin` only

**Path Parameter:**
- `job_id` — the unique job identifier

A cancel is a **request** ([architecture decision 17](architecture.md#17-cancel-is-a-request-the-job-reports-the-outcome)).

**Behavior:**
1. Loads the job; `running` jobs can be cancelled, and `queued` jobs once they are older than 300 s (`STALE_QUEUED_AFTER_SECS`: the start sequence never finished)
2. Sets the job to `cancelling` and records `cancel_requested_at` (version-checked)
3. Asks the executor to stop it: Kubernetes deletes the Job **and its pods** (`propagationPolicy: Background`); the mock executor sends SIGTERM to the process
4. Returns `202`. `citadel-job` stops on SIGTERM and reports `interrupted` (job → `cancelled`, inbox → `failed` via Barbican `*_failure` code `cancelled`), or `completed` if it had already committed (that result wins)
5. If the job does not report within `CITADEL_JOB_CANCEL_GRACE_SECS` (default 60), the job-status poller stops it again, marks it `cancelled`, and tells Barbican

**Response (202 Accepted):**
```json
{
  "job_id": "58a3e4c0-...",
  "status": "cancelling"
}
```

**Errors:**
- `403` — requires `admin`
- `404` — job not found
- `409` — `queued` and under 300 s old (still starting; retry), already `cancelling`, or terminal
- `502` — the cancel was recorded but stopping the job failed; the job stays `cancelling` and the poller retries

---

## Job Callback Endpoint

Receives completion/failure notifications from job workers (`citadel-job`), or from an operator holding Citadel `admin` (e.g. to finish a stuck job).

**Request:**
```http
POST /api/v1/job/callback
Content-Type: application/json
X-Citadel-Signature: v1=<hex>
```

`X-Citadel-Signature` is `v1=` + hex HMAC-SHA256, keyed with the job's own key, over `"v1\n" + METHOD + "\n" + PATH + "\n" + hex(SHA-256(body))`. The job key is `hex(HMAC-SHA256(master, "citadel job key v1\0" || job_id))`, where the master is Citadel's `CITADEL_JOB_CALLBACK_SECRET_FILE`; job pods only ever receive their own key ([architecture decision 25](architecture.md#25-each-job-signs-its-requests-with-its-own-key)).

**Authentication** (D11, see [Job Route Security](authentication.md#job-route-security)) — the route is **not** behind the user JWT layer; one of:

- **Admin JWT**: `Authorization: Bearer <jwt>` with Citadel `admin`. `timestamp`, `nonce` and `X-Citadel-Signature` are not required. Invalid/expired/malformed token → `401 auth_error`; valid token without `admin` → `403 forbidden`. A present `Authorization` header is authoritative: there is no fall-through to the signature path.
- **Worker (no `Authorization` header)**: `X-Citadel-Signature` + `timestamp` + `nonce` (steps 1–3 below). Missing `timestamp`/`nonce` → `401 auth_error`.

**Request Body:**
```json
{
  "job_id": "58a3e4c0-...",
  "status": "completed",
  "timestamp": "2024-01-01T00:00:00Z",
  "nonce": "unique-random-string",
  "result": {
    "success": true,
    "files_transferred": 10,
    "total_bytes": 1048576,
    "cleanup_complete": true
  }
}
```

`timestamp` and `nonce` are optional in the schema (required only on the worker path). `result.cleanup_complete` (default `true` when absent) is `false` when the data was published but the inbox could not be fully removed afterwards. An unsuccessful run may carry `result.error: {"code": "...", "message": "..."}`, e.g. `{"code": "hard_link", "message": "... has 2 hard links"}` from the take-over step (architecture decision 23).

**Behavior:**
1. **Signature validation** (worker path only; steps 1–3 are skipped for admin callers): `middleware::job_auth` reads the raw body (at most 64 KiB), takes `job_id` from it, derives that job's key from the master and verifies `X-Citadel-Signature` (constant time) over the method, the path the client used and the exact body bytes; missing/invalid → `401 invalid_callback_signature`. No master loaded → `503 service_unavailable` (Citadel does not start without one). The handler then requires the body's `job_id` to be the signing job (else `403 forbidden`).
2. **Timestamp validation**: `age < 300 s` (`NONCE_TTL_SECS`) and no more than 60 s in the future (`TIMESTAMP_SKEW_SECS`). `citadel-job` stamps a fresh timestamp + UUID nonce on **every** send attempt (including retries), so long-running jobs are not rejected
3. **Nonce validation**: recorded atomically until `timestamp + 300 s` (`db::claim_nonce`, unique index on `nonce`). A *live* nonce is rejected as replayed (`callback_nonce_reused`), including when two requests race; an *expired-but-present* nonce is accepted with a fresh window. The TTL index on the BSON-date `expires_at` removes old rows
4. Loads the job; ignores callbacks for already-terminal jobs. A `cancelling` job is **not** terminal: its callback is processed normally, so a job that committed before seeing the cancel still ends `Completed`
5. On `completed` + `success`: sets `Completed`, records `JobResult` (with `cleanup_complete: false`, also an error entry `inbox_cleanup_incomplete` naming the inbox directory; the job stays `completed`); the **terminal JobDB write is optimistic-locked** (`{job_id, version}` + `$inc version`); then notifies catalog → LTA (only if catalog succeeded), recording failures on the JobDB `errors` array + `citadel_notify_errors_total{target}`
6. On `completed` + `!success` and on `failed`: sets `Failed` and records a `JobError` with `result.error`'s code and message when present (otherwise `job_execution_failed`). Codes Barbican should show the user (`too_many_interruptions` and the take-over codes `foreign_owner`, `hard_link`, `special_file`, `inbox_not_a_directory`, `ownership_failed`, `ownership_not_taken`) are also sent as the inbox's `*_failure` code instead of `publish_failed`/`delete_failed`
7. On `timed_out`: sets `TimedOut`
8. On `interrupted` (the worker stopped on SIGTERM): `Cancelled` with error code `cancelled` if the job is `cancelling`. Otherwise the cluster stopped the pod (drain, eviction, preemption) and Kubernetes starts a replacement: the job stays `running` and an `interrupted` entry is recorded; the fourth one removes the Job and ends it `failed` with `too_many_interruptions`
9. Finally **forwards the terminal state to Barbican** (`publish_complete`/`publish_failure`/`delete_complete`/`delete_failure`) so the inbox leaves `publishing`/`deleting`; forward failures are logged + metered (`citadel_barbican_api_errors_total`) but never fail the callback (P1.2/D1)

**Response (200 OK):**
```json
{
  "acknowledged": true
}
```

**Errors:**
- `401` — `auth_error` (bad/expired/malformed JWT; or worker request missing `timestamp`/`nonce`), `invalid_callback_signature`, `callback_timestamp_expired`, `callback_nonce_reused`
- `403` — `forbidden` (valid JWT without Citadel `admin`; or signed request whose body names another job)
- `503` — `service_unavailable` (JWKS unavailable while validating a JWT; no master secret loaded)

---

### Job Progress Endpoint

Receives periodic progress updates from job workers (`citadel-job`) and forwards them to Barbican's `publish/progress` / `delete/progress` so the inbox `progress` field stays live during long transfers (P4.1/D9).

```http
POST /api/v1/job/progress
Content-Type: application/json
X-Citadel-Signature: v1=<hex>
```

Authenticated exactly like the job callback (admin JWT, or `X-Citadel-Signature` signed with the job's key + `timestamp` + `nonce`; the signature covers this path). Body:

```json
{
  "job_id": "58a3e4c0-...",
  "timestamp": "2024-01-01T00:00:00Z",
  "nonce": "unique-random-string",
  "total_files": 100,
  "processed_files": 42,
  "total_bytes": 1048576,
  "transferred_bytes": 524288,
  "phase": "transferring"
}
```

Field semantics: `transferred_bytes` is **bytes processed** by the job's operation — bytes copied for a publish job, bytes removed for a delete job (the wire name is kept for worker compatibility). Each send attempt (up to 3, backoff 1 s / 2 s) carries a fresh `timestamp` + `nonce`.

**Behavior:** validates the callback credentials, loads the job, stores the counts as the job's `progress` (only while it is still in progress; this write is not version-checked and does not bump `version`, since no other write touches `progress`), and forwards the counts to Barbican for the matching job type: publish → `publish/progress` (`transferred_bytes`); delete → `delete/progress` with `transferred_bytes` sent as **`deleted_bytes`** (plus `total_bytes`, `phase`). Note: `citadel-job`'s `execute_delete` does not currently report progress, so delete jobs only reach Barbican's `delete/start` and terminal transitions in practice. Forwarding is **best-effort** — failures are logged (and metered by the Barbican client) but the handler still returns `200` so a Barbican outage never disturbs the transfer.

**Response** (`JobProgressResponse`, also deserialized by `citadel-job`):

```json
{ "acknowledged": true, "stop": false }
```

```json
{ "acknowledged": true, "stop": true, "stop_reason": "inbox status changed to Failed during publish" }
```

For a publish job, Citadel re-reads the inbox and sets `stop: true` only when it is confirmed to be no longer `publishing` ([architecture decision 13](architecture.md#13-the-metadata-poll-cancels-only-on-a-confirmed-status-change)); `citadel-job` then cancels its transfer. A missing inbox or a read error does not stop the job. Delete jobs always get `stop: false`. A report for a job that has already finished is neither stored nor forwarded and is answered `stop: true`. `phase` must be one of `initializing`, `transferring`, `committed`, `failed`, `in_progress` (empty means `in_progress`); anything else is `400 validation_error`. This replaces the job pod's own MongoDB poll, so job pods hold no database credential. `stop` defaults to `false` when absent.

---

## Transfer Error & Audit Event Types

The recursive transfer engine (`storage/transfer.rs`) reports a structured
set of error types and emits typed security audit events. These are the
`error_type` metric labels (`citadel_transfer_errors_total`) and the
`SecurityEventType` values logged/forwarded to the audit sink. See
[Security Considerations](security-considerations.md) and
[Recursive Transfer](recursive-transfer.md).

### `TransferError` variants

| Variant | Meaning |
|---------|---------|
| `StorageError` | Generic storage/IO wrapper (path + message) |
| `FileTransferFailed` | A file copy/verify failed, or an unspecified transfer failure |
| `IoError` | Underlying `std::io::Error` |
| `SymlinkLoop` | Symlink loop/cycle detected (`PathBuf`) |
| `ExternalSymlinkNotAllowed` | Symlink resolves outside the inbox (`{ path }`) |
| `MaxRecursionDepthExceeded` | Directory nesting deeper than limit (`u32`) |
| `MaxSymlinkDepthExceeded` | Symlink chain longer than limit (`u32`) |
| `BrokenSymlink` | Symlink target missing (`PathBuf`) |
| `PathTooLong` | Combined warehouse path exceeds limit (`PathBuf`) |
| `MultipleErrors` | One or more collected errors (`Vec`); any of them fails the transfer |
| `Cancelled` | Cancellation mechanism (filtered from reported errors) |
| `InvalidSymlinkTarget` | Target has null/control chars or `..` (`PathBuf`) |
| `SymlinkResolutionFailed` | Chain resolution failed (`PathBuf`) |
| `SecurityViolation` | Generic security violation (message) |
| `InboxIntegrityFailed` | Pre-transfer integrity scan failed (message) |
| `InsufficientDiskSpace` | Warehouse filesystem too small (`required`, `available`) |
| `InvalidWarehousePath` | Warehouse path escapes the job's destination path (`PathBuf`) |
| `MaxSymlinkReferencesExceeded` | Symlink-farm inode reference limit (`ino`) |
| `MaxTotalFilesExceeded` | Total file count limit (`u64`) |
| `MaxTotalSymlinksExceeded` | Total symlink count limit (`u32`) |
| `TransferFailed` | **Wrapper**: all transfer failures return this with `{ errors, audit_events }` so the audit trail reaches callers |

### `SecurityEventType` (audit events)

`SymlinkLoopDetected`, `ExternalSymlinkRejected`, `MaxRecursionDepthExceeded`,
`MaxSymlinkDepthExceeded`, `InvalidSymlinkTarget`, `InboxIntegrityCheckFailed`,
`AtomicRollbackTriggered`, `InsufficientDiskSpace`,
`WarehousePathValidationFailed`,
`MaxSymlinkReferencesExceeded`, `MaxTotalFilesExceeded`,
`MaxTotalSymlinksExceeded` — each with a severity (`Info`/`Warning`/`Error`/`Critical`),
structured `details`, and optional `inbox_id`/`job_id` context.

---

## Health Endpoints

### Health

Liveness probe. Public, no auth.

```http
GET /health
```

**Response (200 OK):**
```json
{
  "status": "healthy",
  "timestamp": "2024-01-01T00:00:00Z"
}
```

### Readiness

Readiness probe; verifies MongoDB connectivity. Public, no auth.

```http
GET /ready
```

**Response (200 OK):**
```json
{
  "status": "ready",
  "mongodb": "connected"
}
```

**Response (503 Service Unavailable):**
```json
{
  "status": "not_ready",
  "mongodb": "disconnected"
}
```

---

## Error Responses

Citadel's `AppError` is a re-export of `common::AppError` ([`citadel/src/error.rs`](../error.rs), [`common/src/error.rs`](../../../common/src/error.rs)). Every error body has exactly two fields:

```json
{
  "error": "error_code",
  "message": "Human-readable message"
}
```

### Error Codes

| Code | `error` | Source variant |
|------|---------|----------------|
| 400 | `invalid_json` (status from the axum rejection; usually 400/415/422) | `JsonRejection` |
| 400 | `invalid_publish_parameters`, `validation_error` | `InvalidPublishParameters`, `ValidationError` |
| 401 | `auth_error` | `AuthError` (missing/invalid JWT; job-route worker request without `timestamp`/`nonce`) |
| 401 | `invalid_callback_signature`, `callback_timestamp_expired`, `callback_nonce_reused` | Callback/progress authentication |
| 403 | `forbidden` | `Forbidden` (insufficient role incl. non-admin JWT on a job route, signed job request naming another job, path traversal) |
| 404 | `inbox_not_found`, `job_not_found`, `file_not_found` | Lookup failures |
| 409 | `inbox_not_deletable`, `inbox_already_publishing`, `conflict` | State conflicts (incl. Barbican 409, passed through) |
| 422 | `invalid_state_transition` | `InvalidStateTransition` (incl. Barbican 422, passed through) |
| 429 | `too_many_requests` | In-flight job quota exceeded |
| 500 | `storage_error`, `file_transfer_failed`, `checksum_mismatch`, `database_error`, `internal_error` | Server-side failures |
| 502 | `bad_gateway` | Barbican unreachable or 5xx after retries, unparsable 2xx, or another 4xx (e.g. a persistent `401`: service token rejected) |
| 503 | `kubernetes_error`, `k8s_api_error`, `service_unavailable` | K8s API down; Barbican circuit breaker open; Barbican service token unavailable; JWKS unavailable |
| 504 | `job_timeout` | Job exceeded max duration |

> **Security note**: the full error (`?self`) is logged server-side (`error` for 5xx, `warn` for 4xx). The response `message` is the variant's detail string (fixed strings for the three callback errors), so call sites must not put internal paths or driver errors into user-facing variants. Note that `From<mongodb::error::Error>` maps the raw driver message into `database_error`'s `message`.

---

*See also:*
- [Architecture](architecture.md) - System design
- [State Machine](state-machine.md) - Job lifecycle
- [Authentication](authentication.md) - JWT, job-route, and service-token security
- [Configuration](configuration.md) - Environment variables
