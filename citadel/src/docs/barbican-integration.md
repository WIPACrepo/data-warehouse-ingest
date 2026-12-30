# Barbican Integration

Documentation for the integration between Citadel and Barbican, from the Citadel side — the coordination model, the Barbican API client, retry strategy, and inbox state ownership.

## Table of Contents

- [Overview](#overview)
- [Coordination Model](#coordination-model)
- [Barbican API Client](#barbican-api-client)
- [Authentication to Barbican](#authentication-to-barbican)
- [Retry Strategy](#retry-strategy)
- [Inbox State Ownership](#inbox-state-ownership)
- [End-to-End Flows](#end-to-end-flows)
- [Configuration](#configuration)
- [Error Handling](#error-handling)
- [Monitoring](#monitoring)

---

## Overview

Citadel and Barbican work together to manage the complete inbox lifecycle:

| Service | Role |
|---------|------|
| **Barbican** | Frontend: user-facing API, inbox metadata CRUD, state machine |
| **Citadel** | Backend: physical directories, file transfers, jobs, downstream notifications |

**Key Integration Points (Citadel's side):**
1. Citadel reads inbox metadata directly from the shared MongoDB `inboxes` collection (read-only)
2. Citadel requests inbox state transitions via the Barbican API (write operations)
3. Both services share the MongoDB inbox collection (Citadel reads only; Barbican owns writes)

> The mirror document on the Barbican side is [`barbican/src/docs/citadel-integration.md`](../../barbican/src/docs/citadel-integration.md).

---

## Coordination Model

### Who Owns What

| Concern | Owner | Citadel's behavior |
|---------|-------|--------------------|
| Inbox metadata | Barbican | Reads via API; never writes directly |
| Inbox state transitions | Barbican | Requests via API (`POST /api/v1/inbox/{id}/{create\|publish\|delete}/{start\|progress\|complete\|failure}`) |
| Inbox physical directory | Citadel | Created under `CITADEL_INBOX_BASE_PATH/{inbox_id}` |
| File transfers | Citadel | Executed by `citadel-job` |
| Jobs (`jobs` collection) | Citadel | Owned entirely |
| Callback nonces | Citadel | Owned entirely |

### Shared Data

Both services use the shared `InboxDB` model from the `common` crate. Citadel's `BarbicanClient` returns and accepts this model:

```rust
pub struct InboxDB {
    pub id: Option<ObjectId>,
    pub name: String,
    pub size: u64,
    pub status: InboxStatus,
    pub warehouse_path: String,
    pub inbox_path: Option<String>,
    pub lifetime: Option<u64>,
    pub archive_enabled: bool,
    pub archive_sites: Vec<String>,
    pub version: u32,             // Optimistic locking
    pub current_job_id: Option<String>,
    pub progress: Option<InboxProgress>,
    pub error: Option<InboxError>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
```

**Important:** Citadel does **not** write to the inbox collection. All state changes flow through the Barbican API (see [Inbox State Ownership](#inbox-state-ownership)).

---

## Barbican API Client

The client lives at [`integrations/barbican.rs`](../integrations/barbican.rs).

### Methods (`InboxTransitioner` trait)

Handlers and the poller depend on the `InboxTransitioner` trait (mockable via `MockInboxTransitioner`); `BarbicanClient` is the production implementation. Each method POSTs a JSON body (always including `job_id`) and returns the updated `InboxDB`.

| Method | Barbican route | Barbican state change |
|--------|----------------|-----------------------|
| `create_start(id, job_id)` | `POST /api/v1/inbox/{id}/create/start` | `Active` → `Creating` |
| `create_progress(...)` | `.../create/progress` | progress only (`Creating`) |
| `create_complete(id, job_id, inbox_path)` | `.../create/complete` | `Creating` → `Ready` |
| `create_failure(id, job_id, code, message)` | `.../create/failure` | `Creating` → `Failed` |
| `publish_start(id, job_id)` | `POST /api/v1/inbox/{id}/publish/start` | `Ready` → `Publishing` |
| `publish_progress(id, job_id, phase, total_files, processed_files, total_bytes, transferred_bytes)` | `.../publish/progress` | progress only (`Publishing`) |
| `publish_complete(id, job_id, files_transferred, total_bytes, protected_path)` | `.../publish/complete` | `Publishing` → `Published` |
| `publish_failure(id, job_id, code, message)` | `.../publish/failure` | `Publishing` → `Failed` |
| `delete_start(id, job_id)` | `POST /api/v1/inbox/{id}/delete/start` | `Ready`/`Failed` → `Deleting` |
| `delete_progress(id, job_id, phase, total_bytes, deleted_bytes)` | `.../delete/progress` | progress only (`Deleting`) |
| `delete_complete(id, job_id)` | `.../delete/complete` | `Deleting` → `Deleted` |
| `delete_failure(id, job_id, code, message)` | `.../delete/failure` | `Deleting` → `Failed` |

Routes are registered in [`barbican/src/lib.rs`](../../../barbican/src/lib.rs) as Barbican's internal routes (Bearer JWT with the Barbican client role `citadel`). See the trait in [`integrations/barbican.rs`](../integrations/barbican.rs) for exact signatures.

**Note:** Citadel reads inbox metadata directly from MongoDB using `inboxes_collection()` rather than calling the Barbican API. This is more efficient since both services share the same MongoDB database.

### Construction

```rust
// main.rs (simplified)
let token_source = common::ServiceTokenSource::from_env("CITADEL", "BARBICAN", &auth_config)?;
let mut barbican = BarbicanClient::new(config.clone()).with_metrics(metrics.clone());
if let Some(source) = token_source {
    barbican = barbican.with_token_provider(Arc::new(common::ServiceTokenProvider::new(source)));
} // else: warning, no Authorization header
let barbican_client: Arc<dyn InboxTransitioner> = Arc::new(barbican);
```

`BarbicanClient::new` builds a `reqwest::Client` with `CITADEL_BARBICAN_API_TIMEOUT_SECS` as the per-request timeout. `with_metrics` attaches `CitadelMetrics` so the client can increment `citadel_barbican_api_errors_total` and drive the `citadel_circuit_breaker_state` gauge. The client is shared through `AppState.barbican_client`.

### Response Handling

All methods go through a private `post_action` → `do_post` → `send_once` helper. Request bodies are the shared wire types in `common::api` (D-B1.5), so Citadel sends exactly what Barbican's handlers decode.

`do_post` classifies every outcome (`PostErrorKind`, `classify_status`):

| Barbican result | `AppError` | Kind | Retried? | Counts toward breaker? |
|---|---|---|---|---|
| 2xx | — (returns the updated `InboxDB`) | — | — | success, closes the breaker |
| 404 | `InboxNotFound` | Rejected | no | no |
| 409 | `Conflict` | Rejected | no | no |
| 422 | `InvalidStateTransition` (Barbican's message) | Rejected | no | no |
| 403 (missing Barbican `citadel` role) | `BadGateway` (message names the role) | Rejected | no | no |
| 400, other 4xx | `BadGateway` | Rejected | no | no |
| 401 after one token refresh | `BadGateway` | Rejected | no | no |
| 429, 5xx | `BadGateway` | Retryable | yes | yes, once retries are exhausted |
| transport error / timeout | `BadGateway` | Retryable | yes | yes, once retries are exhausted |
| service token unavailable | `ServiceUnavailable` | Retryable | yes | yes, once retries are exhausted |
| 2xx with an unparsable body | `BadGateway` | Broken | no (it may have committed) | yes |

Error messages come from Barbican's `common::api::ErrorBody` (or the raw body if it is not JSON).

**Why:** previously every status except 401/409 became a retried `BadGateway`. A double-clicked publish or a stale progress report (422) then cost about 30 s of backoff and counted toward the breaker; five of them opened it for 30 s, during which terminal transitions and compensation calls were lost. A 4xx says nothing about Barbican's health, so it is neither retried nor counted.

---

## Authentication to Barbican

Barbican's internal routes require a Bearer JWT whose `aud` includes `barbican` and that holds the Barbican client role `citadel`; without the role Barbican answers `403`, which Citadel treats as a misconfiguration (not retried). Before D11 Citadel sent **no** `Authorization` header, so every Citadel → Barbican call was rejected with `401`.

- **Token source**: `CITADEL_BARBICAN_CLIENT_ID` + `CITADEL_BARBICAN_CLIENT_SECRET` (secret from an environment variable; in Kubernetes from a Secret via `env.valueFrom.secretKeyRef`) → Keycloak client-credentials grant at `{CITADEL_KEYCLOAK_URL}/realms/{realm}/protocol/openid-connect/token`. Dev-only alternative: `CITADEL_BARBICAN_SERVICE_TOKEN_FILE` (re-read on refresh). See [Configuration](configuration.md#barbican-service-token) for startup validation.
- **Caching**: `common::ServiceTokenProvider` caches the token and refreshes it 30 s before expiry (capped at half the lifetime).
- **401 from Barbican**: `do_post` invalidates the token and resends once. This inner retry is not a `post_action` retry and does not count toward the circuit breaker. If Barbican still answers `401`, the call fails with `BadGateway` ("check `CITADEL_BARBICAN_CLIENT_ID/SECRET` and the Keycloak audience mapper"). It is a configuration problem, so it is not retried and does not count toward the breaker.
- **Token unavailable** (Keycloak down, bad credentials): `ServiceUnavailable` (`503`) for that attempt.
- **Secret rotation** requires a pod restart (the secret is read from the environment once at startup).
- **Keycloak**: the `citadel` client needs an audience mapper adding `barbican` to its tokens' `aud`.

---

## Retry Strategy

### Exponential Backoff

Every `InboxTransitioner` call retries **retryable** failures (see [Response Handling](#response-handling)) with exponential backoff:

```
Attempt 1: immediate
Retry 1:   after CITADEL_BARBICAN_API_RETRY_BACKOFF_MS   (default 1000 ms)
Retry 2:   after 2x
...        doubling, capped at 30 000 ms
```

- **Retries**: `CITADEL_BARBICAN_API_RETRY_MAX` (default 2) retries after the first attempt, i.e. up to 3 HTTP attempts per call
- **Timeouts**: `CITADEL_BARBICAN_API_TIMEOUT_SECS` (default 5 s) per attempt
- **Budget**: worst case per call ≈ `3 × 5 s + 1 s + 2 s = 18 s`. This must stay well under Barbican's 30 s trigger timeout, because Barbican waits for Citadel's publish/delete start sequence (D-B1.2). See [Configuration](configuration.md#barbican-api-coordination).

### Rules

| Outcome | Behavior |
|---------|----------|
| Retryable (transport error, timeout, 429, 5xx, no token) | Retry with backoff |
| Retries exhausted | Error returned to caller; counts as one breaker failure |
| **Rejected** (404, 409, 422, other 4xx, persistent 401) | Fail immediately — no retry, no breaker failure |
| Broken (2xx, unparsable body) | Fail immediately; counts as one breaker failure |
| Breaker open | Fail fast with `ServiceUnavailable` (503), no HTTP request |

### Circuit Breaker

`BarbicanClient` has an in-process circuit breaker (`admit` / `trip_breaker` / `close_breaker`), with three states: closed, open, and half-open (one test call running):

- **Failure counting**: a call whose retries are exhausted, or that got an unparsable 2xx, increments a failure counter. A successful call, or a 4xx (Barbican answered, so it is up), resets the counter and closes the breaker.
- **Trip threshold**: the breaker opens after `CITADEL_BARBICAN_BREAKER_THRESHOLD` (default 5) consecutive failed calls. Each counted call has already been retried (`CITADEL_BARBICAN_API_RETRY_MAX`, default 2), so with the defaults Barbican failed 15 attempts in a row. The threshold used to be the retry count, so lowering retries for the timeout budget made the breaker trip after 2 failed calls. Rejections (4xx) never count.
- **Open**: calls fail fast with `AppError::ServiceUnavailable("Barbican circuit breaker open")`; the `citadel_circuit_breaker_state` gauge is `1`.
- **Cooldown / half-open**: after **30 s** (`HALF_OPEN_AFTER_SECS`, not configurable) **one** caller is let through as a test call; all others keep failing fast until it ends (every caller used to be let through at once, hitting a Barbican that might still be down). A success or a 4xx closes the breaker (gauge `0`); a retryable failure re-opens it with a fresh 30 s cooldown. The test-call slot is released by a guard when the call ends however it ends (also if the caller's future is dropped), so a lost test call cannot keep the breaker open for good.

The breaker state is per-process (not shared across Citadel replicas).

---

## Inbox State Ownership

### Design Principle

Barbican is the **single writer** for inbox state. Citadel never calls MongoDB directly to change inbox status — it requests transitions so that Barbican can apply business rules, optimistic locking, and audit logging.

### Transitions Citadel Requests

| Operation | Caller | Calls | Resulting state |
|-----------|--------|-------|-----------------|
| Create directory | `create_inbox` handler | `create_start` → (mkdir) → `create_complete` | `Creating` → `Ready` |
| Publish (start) | `publish_inbox` handler (via `job_start.rs`) | `publish_start` | `Ready` → `Publishing` |
| Delete (start) | `delete_inbox` handler (via `job_start.rs`) | `delete_start` | `Ready`/`Failed` → `Deleting` |

Citadel's `*/start` calls are the **only** way an inbox enters `Creating`, `Publishing` or `Deleting` (D-B1.1). This holds whether the trigger came from Barbican (on behalf of a user) or from a client calling Citadel directly. Barbican's `*/start` is idempotent for the same `job_id` (D-B1.4), so a resend after a timeout is safe.
| Progress | `job_progress` handler | `publish_progress` / `delete_progress` | unchanged |
| Terminal | `job_callback` handler | `publish_complete`/`publish_failure`/`delete_complete`/`delete_failure` | `Published`/`Deleted`/`Failed` |
| Self-heal | `polling/job_status.rs` | e.g. re-issues `publish_complete` for an inbox stuck in `Publishing` | `Published` |

### Compensation

Handled by [`handlers/compensate.rs`](../handlers/compensate.rs) when an operation fails **after** its `*/start` transition succeeded (otherwise the inbox would stay `Creating`/`Publishing`/`Deleting` and, for publish/delete, the `queued` job would count toward the in-flight quota forever):

| Failure | Compensation | Error code |
|---------|--------------|------------|
| `StorageManager::create_inbox` fails after `create_start` | `create_failure` → `Failed` | `storage_error` |
| `create_complete` fails | `create_failure` → `Failed`; the directory is kept (idempotent create, reused on retry) | `barbican_error` |
| `executor.submit` fails after `publish_start` / `delete_start` | `publish_failure` / `delete_failure` → `Failed`, **and** job document set `failed` with an error entry (leaves the in-flight quota) | `executor_error` |
| `*_start` **definitely rejected** (404, 409, 422; or never sent: breaker open, no token) | No Barbican call (the inbox never changed state); the just-inserted `queued` job row is deleted (`rollback_job`) so it cannot leak into the in-flight quota. The error is returned unchanged, so the caller sees Barbican's status | — |
| `*_start` **ambiguous** (transport error, timeout, 5xx after retries) | The start may have committed, so the job is **kept**: `*_failure` → `Failed` and the job document set `failed`. If the start never committed, Barbican rejects the `*_failure` (logged) and the inbox stays as it was. Create: `create_failure` | `barbican_error` |

`job_start::is_definite_rejection` decides between the two `*_start` rows.

Compensation is best-effort (its own failures are only logged) and the handler returns the **original** error. It never runs once a job may be running: if `executor.submit` succeeded but recording the executor info on the job fails, the error is logged and the request still returns `202`; the callback and the status poller reconcile the job.

### Disconnect Safety (D-B1.3)

When a client disconnects, hyper drops the handler future, cancelling it at its current `.await`. Stopping between `*_start` and `executor.submit` would leave the inbox `Publishing`/`Deleting` with a job that never runs. So the create, publish and delete handlers validate the request and then run everything from the job insert onwards in `job_start::run_detached` (`tokio::spawn` + await). Dropping the `JoinHandle` does not cancel the task, so the sequence always finishes; a panic inside it becomes `500 internal_error`.

### State Change Flow

```
Citadel handler
  │
  ▼
barbican_client.publish_start(&id, &job_id)
  │  POST /api/v1/inbox/{id}/publish/start
  ▼
Barbican validates + applies (optimistic lock on version)
  │
  ├─ 200 OK ──────────────────► proceed with physical operation
  ├─ 404 / 409 / 422 ─────────► fail immediately (no retry); roll back the job;
  │                              return Barbican's status to the caller
  └─ 429 / 5xx / timeout ─────► retry (exponential backoff, 2 retries default)
                                 │
                                 └─ exhausted ─► compensate (start may have
                                                 committed); return 502
```

### Reading Inbox State

Handlers read inbox metadata directly from the shared MongoDB `inboxes` collection using `inboxes_collection()` before acting to validate preconditions:

- `create_inbox`: rejects if `inbox_path.is_some()`
- `publish_inbox` / `delete_inbox`: rejects if `inbox_path.is_none()`

This direct read approach is more efficient than calling the Barbican API and aligns with the architecture decision that Citadel can read the `inboxes` collection directly while Barbican retains exclusive write ownership.

---

## End-to-End Flows

### Create → Ready

```
User ──POST /api/v1/inbox──► Barbican (status: Active)
                                 │ auto-trigger
                                 ▼
User ──POST /inbox/{id}/create──► Citadel
                                 │ read inbox from MongoDB → validate no path
                                 │ StorageManager::create_inbox
                                 │ create_start → mkdir → create_complete via Barbican
                                 ▼
                           201 Created { inbox_id, inbox_path }
```

### Publish

The trigger comes from Barbican (a user's `POST /api/v1/inbox/{id}/publish`, which waits for Citadel's answer, D-B1.2) or from a client calling Citadel directly.

```
User uploads files (out of band)
  │
Barbican or client ──POST /inbox/{id}/publish──► Citadel
  │  read inbox from MongoDB → validate inbox_path present
  │  ── detached task (job_start.rs, D-B1.3) ──
  │  create PublishInbox JobDB (jobs collection) → quota check (429)
  │  publish_start via Barbican (Ready → Publishing)
  │  executor.submit(job) → Running
  │  202 { job_id, inbox_id, status, job_type, message }
  ▼
citadel-job: storage::transfer (lock → copy+verify → delete sources)
  │
  ▼
Progress POST /api/v1/job/progress → publish_progress via Barbican (best-effort)
  │
Callback POST /api/v1/job/callback → Completed / Failed
  ├── notify catalog → notify LTA (LTA only if catalog succeeded)
  └── publish_complete / publish_failure via Barbican
```

### Delete

```
Barbican or client ──POST /inbox/{id}/delete──► Citadel
  │  validate inbox_path present
  │  ── detached task (job_start.rs, D-B1.3) ──
  │  create DeleteInbox JobDB → quota check (429)
  │  delete_start via Barbican (Ready/Failed → Deleting)
  │  executor.submit(job) → Running
  │  202 { job_id, ... }
  ▼
worker removes inbox directory → callback → delete_complete / delete_failure via Barbican
```

**Delete progress:** `JobProgressRequest.transferred_bytes` means *bytes processed*; for a delete job Citadel forwards it to Barbican's `delete/progress` as `deleted_bytes` (with `total_bytes` and `phase`). `citadel-job`'s `execute_delete` does not currently send progress reports, so in practice a delete goes straight from `Deleting` to its terminal state.

---

## Configuration

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_BARBICAN_API_URL` | `http://barbican:8080` (testing mode only) | Barbican API base URL; `https` required outside testing mode; redirects are not followed |
| `CITADEL_BARBICAN_API_RETRY_MAX` | `2` | Retries per call after the first attempt; also the circuit-breaker trip threshold |
| `CITADEL_BARBICAN_API_RETRY_BACKOFF_MS` | `1000` | Initial backoff (doubles, capped 30s) |
| `CITADEL_BARBICAN_API_TIMEOUT_SECS` | `5` | Per-request timeout |
| `CITADEL_BARBICAN_CLIENT_ID` / `CITADEL_BARBICAN_CLIENT_SECRET` | *(unset)* | Service-token client credentials ([Authentication to Barbican](#authentication-to-barbican)) |
| `CITADEL_BARBICAN_SERVICE_TOKEN_FILE` | *(unset)* | Dev-only static token file |

### Example (Development)

```bash
CITADEL_BARBICAN_API_URL=http://localhost:8080
CITADEL_BARBICAN_API_RETRY_MAX=2
CITADEL_BARBICAN_API_RETRY_BACKOFF_MS=1000
CITADEL_BARBICAN_API_TIMEOUT_SECS=5
```

### Example (Kubernetes)

```bash
CITADEL_BARBICAN_API_URL=http://barbican.data-warehouse.svc.cluster.local:8080
CITADEL_BARBICAN_API_RETRY_MAX=2
CITADEL_BARBICAN_API_RETRY_BACKOFF_MS=500
CITADEL_BARBICAN_API_TIMEOUT_SECS=5
CITADEL_BARBICAN_CLIENT_ID=citadel
# CITADEL_BARBICAN_CLIENT_SECRET from env.valueFrom.secretKeyRef
```

---

## Error Handling

### Failure Modes

| Failure | Behavior |
|---------|----------|
| Barbican API unreachable | Retry with backoff; after `RETRY_MAX` retries → operation fails (`bad_gateway`, 502); repeated failures open the breaker (`service_unavailable`, 503) |
| 409 Conflict | Fail immediately (no retry) → `conflict` (409) |
| Inbox not found | `InboxNotFound` (404) |
| Inbox in wrong state | Barbican 422 → `AppError::InvalidStateTransition` (422 `invalid_state_transition`), no retry |
| Drop/network timeout | Per-request timeout; retry |
| Barbican `401` (service token rejected) | Invalidate token, resend once; still `401` → `bad_gateway`, no retry |
| Barbican `403` (service account lacks the Barbican `citadel` role) | `bad_gateway` naming the role, no retry |
| Service token cannot be obtained | `service_unavailable` (503) for that attempt |
| Failure after a `*/start` transition | [Compensation](#compensation) → inbox `Failed` |

### Response Codes Seen by Citadel Consumers

| Code | Meaning |
|------|---------|
| 404 | Inbox not found (Citadel's check, or Barbican's, passed through) |
| 409 | Another job owns the inbox (Barbican conflict, passed through) |
| 422 | Inbox in the wrong state (Barbican's `*/start`, passed through) |
| 429 | Queue full |
| 502 | Barbican request failed (after retries), or rejected Citadel's service account |
| 503 | Barbican circuit breaker open |
| 401/403 | Invalid JWT / insufficient role |

### Best Practice

- Keep retries bounded (never indefinite) — the job must fail after `CITADEL_BARBICAN_API_RETRY_MAX` attempts
- Distinguish transient retryable errors from rejections (4xx): only the former are retried or counted toward the breaker
- Log correlation/state transition results via `tracing`

---

## Monitoring

### Features

- **Retry metrics**: `citadel_barbican_api_errors_total` counter (registered in `metrics.rs`)
- **Circuit breaker gauge**: `citadel_circuit_breaker_state` (0=closed, 1=open); set by `BarbicanClient` when constructed `with_metrics`

### Suggested Alerts

- `citadel_barbican_api_errors_total` rate spikes
- `citadel_circuit_breaker_state == 1`
- Job failures caused by Barbican coordination (`job.status = Failed`)

---

*See also:*
- [Architecture](architecture.md) - System design
- [State Machine](state-machine.md) - Coordinated lifecycles
- [Configuration](configuration.md) - Environment variables
- [Barbican's Citadel Integration](../../barbican/src/docs/citadel-integration.md) - The other side
