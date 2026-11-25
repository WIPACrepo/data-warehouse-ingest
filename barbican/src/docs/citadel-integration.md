# Citadel Integration

Documentation for the integration between Barbican and Citadel, including automatic triggers, progress reporting, and service-to-service communication.

## Table of Contents

- [Overview](#overview)
- [Architecture](#architecture)
- [Automatic Triggers](#automatic-triggers)
- [Progress Reporting](#progress-reporting)
- [Service-to-Service Communication](#service-to-service-communication)
- [Error Handling](#error-handling)
- [Configuration](#configuration)

---

## Overview

Barbican and Citadel work together to manage the complete inbox lifecycle:

- **Barbican**: Frontend service managing inbox metadata and API
- **Citadel**: Backend service handling physical file operations

**Key Integration Points:**
1. Barbican automatically triggers Citadel operations
2. Citadel reports progress back to Barbican
3. Citadel notifies Barbican of operation completion/failure
4. Both services share MongoDB inbox collection

---

## Architecture

### Integration Flow

```
┌─────────────┐      ┌─────────────┐      ┌─────────────┐
│   Client    │      │   Barbican  │      │   Citadel   │
└──────┬──────┘      └──────┬──────┘      └──────┬──────┘
       │                    │                    │
       │  1. Create Inbox   │                    │
       │───────────────────>│                    │
       │                    │                    │
       │  2. Accept (202)   │                    │
       │<───────────────────│                    │
       │                    │                    │
       │                    │  3. Trigger Create │
       │                    │───────────────────>│
       │                    │                    │
       │                    │  4. Create Directory
       │                    │                    │
       │                    │  5. Progress Update│
       │                    │<───────────────────│
       │                    │                    │
       │                    │  6. Complete       │
       │                    │<───────────────────│
       │                    │                    │
       │  7. Query Status   │                    │
       │───────────────────>│                    │
       │                    │                    │
       │  8. Return Status  │                    │
       │<───────────────────│                    │
       │                    │                    │
```

### Shared Data Model

Both services use the same MongoDB inbox collection:

```rust
pub struct InboxDB {
    pub _id: ObjectId,
    pub name: String,
    pub size: u64,
    pub status: InboxStatus,
    pub warehouse_path: String,
    pub inbox_path: Option<String>,
    pub lifetime: Option<u64>,
    pub archive_enabled: bool,
    pub archive_sites: Vec<String>,
    pub version: u32,  // Optimistic locking
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    
    // Progress tracking (updated by Citadel via Barbican)
    pub current_job_id: Option<String>,
    pub progress: Option<InboxProgress>,
    pub error: Option<InboxError>,
}
```

**Important:** Barbican owns all writes to the inbox collection. Citadel reads inbox metadata directly but must call Barbican's API for any state changes.

---

## Automatic Triggers

### Trigger Pattern

Barbican automatically triggers **Citadel** operations (the single outward
cross-service edge, D9) when external clients perform certain actions. The
triggers are `POST /api/v1/inbox/{id}/create|publish|delete` **on the Citadel
service** (`barbican/src/clients/citadel.rs`). Barbican's own `create/start`,
`publish/start`, etc. action endpoints are invoked **by Citadel**
(`BarbicanClient`), never by Barbican.

| Client Action | Barbican waits for Citadel? | Citadel Trigger (on Citadel) | Barbican Response |
|---------------|-----------------------------|------------------------------|-------------------|
| `POST /api/v1/inbox` | No (fire-and-forget, D2) | `POST /api/v1/inbox/{id}/create` (body `CreateInboxRequest`) | 202 Accepted, inbox `active` |
| `POST /api/v1/inbox/{id}/publish` | **Yes** (D-B1.2) | `POST /api/v1/inbox/{id}/publish` (body `{}`) | Citadel's outcome: 202 + `job_id`, or its error |
| `DELETE /api/v1/inbox/{id}` | **Yes** (D-B1.2) | `POST /api/v1/inbox/{id}/delete` (body `{}`) | Citadel's outcome: 202 + `job_id`, or its error |

All request and response bodies are the shared wire types in `common::api`
(D-B1.5), so Barbican and Citadel cannot disagree about their shape. (They
did: Barbican expected `{job_id, message}`, which Citadel never sent, so
every successful trigger was treated as a failure — REVIEW.md B2.)

### Who Changes the Inbox State (D-B1.1)

**Citadel owns the step into every in-progress state.** Barbican's user
handlers never write `creating`, `publishing` or `deleting`; Citadel does,
by calling `create/start`, `publish/start` or `delete/start` while it handles
the trigger.

Previously Barbican moved the inbox to `publishing`/`deleting` *before*
triggering Citadel. Citadel's `*/start` then found the inbox in the wrong
state and got 422, so every publish and delete started through Barbican
failed (REVIEW.md B1).

**Rejected alternative:** let `*/start` also accept `publishing`/`deleting`
when no job is recorded. This was rejected because:
- two places would write the same state change;
- a temporary Citadel 429 (queue full) would make the D2 fallback mark the
  inbox `failed`, and a `failed` inbox can never be published again;
- the D2 fallback keeps `current_job_id`, which would block a later delete.

### Publish and Delete: Synchronous Trigger (D-B1.2)

The publish and delete handlers (`handlers/publish_inbox.rs`,
`handlers/delete_inbox.rs`) run read-only fast checks, then call
`handlers/trigger.rs::trigger_job`, which waits for Citadel:

```
Client ──POST /publish──▶ Barbican ──POST /publish──▶ Citadel
                                                        │ insert job, quota check
                          Barbican ◀─publish/start────── │ (Ready → Publishing)
                                                        │ executor.submit
Client ◀──202 {job_id}─── Barbican ◀──202 {job_id}───── │
            … transfer runs; Citadel later calls publish/progress, publish/complete …
```

- **Only the start is synchronous.** The 202 means "the job is submitted and
  the inbox is `publishing`/`deleting`". The transfer itself still finishes
  asynchronously through `*/progress` and `*/complete`/`*/failure`.
- **The fast checks** (not found, already publishing, wrong state, empty
  `warehouse_path`) only save a round trip. Citadel's `*/start` call is the
  authoritative check.
- **On any error the inbox is unchanged** by Barbican. Citadel's refusals are
  passed through (see [Trigger Errors](#trigger-errors)); nothing marks the
  inbox `failed`.
- **No Citadel client** → `503 service_unavailable` (nothing would ever move
  the inbox). This happens only when the client failed to build at startup,
  which is logged at `error` level ("Citadel client could not be created").
  Barbican still starts, so reads and create keep working; the 503 message
  says that publish/delete are unavailable and points to that log line.
  *Decision (2026-11-25): starting anyway with a clear 503 is preferred over
  refusing to start.*

#### Client Disconnects (D-B1.3)

When a client disconnects, hyper drops the handler's future, which cancels
it at whatever `.await` it is on. If the Citadel call were awaited directly,
a disconnect could cut it off while Citadel is part-way through its start
sequence. `trigger_job` therefore runs the call in `tokio::spawn` and awaits
the `JoinHandle`; dropping a `JoinHandle` does not cancel the task, so the
trigger always finishes (its result is then only logged). Citadel protects
its own start sequence the same way.

### Create: Fire-and-Forget (D2)

Create is unchanged: the handler returns 202 (`active`) and triggers Citadel
in a spawned task. If the trigger fails, `apply_trigger_failure` moves an
inbox still `active`/`creating` to `failed` (`citadel_trigger_failed`). This
fallback now applies to create only.

```rust
// handlers/create_inbox.rs (abridged)
tokio::spawn(async move {
    match citadel.trigger_create(&id_str, &warehouse_path).await {
        Ok(resp) => tracing::info!("Citadel created inbox at {}", resp.inbox_path),
        Err(e) => apply_trigger_failure(&store, &id, "citadel_trigger_failed", &e.to_string()).await,
    }
});
```

### Trigger Errors

`CitadelError::into_app_error` maps a failed publish/delete trigger to
Barbican's own response:

| Citadel result | Barbican response | Meaning for the inbox |
|---|---|---|
| 202 | 202 `{inbox_id, job_id, status, message}` | Citadel moved it to `publishing`/`deleting` |
| 404 | 404 `inbox_not_found` | unchanged |
| 409 | 409 `conflict` | unchanged (another job owns it) |
| 422 | 422 `invalid_state_transition` | unchanged |
| 429 | 429 `too_many_requests` (Citadel's message) | unchanged; retry later |
| 503 | 503 `service_unavailable` | unchanged |
| 401 / 403 | 502 `bad_gateway` (service-account misconfiguration) | unchanged |
| other status | 502 `bad_gateway` | unchanged |
| not delivered (connection refused) | 502 `bad_gateway` | unchanged |
| no answer (timeout) | 502 `bad_gateway`, "outcome unknown" | **may** have started; check the inbox before retrying |

Citadel's error message (from its `ErrorBody`) is kept in the response.

### Trigger Configuration

```bash
# Citadel API endpoint
BARBICAN_CITADEL_API_URL=http://citadel:8081

# Timeout for trigger calls
BARBICAN_CITADEL_API_TIMEOUT_SECS=30

# Max attempts for undelivered requests (connection failures)
BARBICAN_CITADEL_API_RETRY_MAX=3

# Service token for Citadel's role-gated routes (see Authentication below)
BARBICAN_CITADEL_CLIENT_ID=barbican
BARBICAN_CITADEL_CLIENT_SECRET=...
```

(`BARBICAN_CITADEL_TRIGGER_RETRY_MS` does **not** exist — see Retry Logic.)

**Timeout budget.** A publish/delete request waits for Citadel's whole
start sequence, which waits for Barbican's `*/start`. Every wait must fit
inside the one that carries it:

| Step | Bound | Default |
|------|-------|---------|
| Citadel → Barbican `*/start`, worst case | `(CITADEL_BARBICAN_API_RETRY_MAX + 1) × CITADEL_BARBICAN_API_TIMEOUT_SECS + backoff` | 3 × 5 s + 1 s + 2 s = 18 s |
| Citadel request timeout (its trigger routes wait for that call) | `CITADEL_REQUEST_TIMEOUT_SECS`, **must exceed** the line above (startup check) | 25 s |
| Barbican → Citadel trigger, total incl. retries (5 s connect timeout per attempt) | `BARBICAN_CITADEL_API_TIMEOUT_SECS`; keep it **above** `CITADEL_REQUEST_TIMEOUT_SECS` so Barbican hears Citadel's answer (not checkable across services) | 30 s |
| Barbican request timeout (publish/delete wait for the trigger) | `BARBICAN_REQUEST_TIMEOUT_SECS`, **must exceed** the line above (startup check) | 45 s |

Each request timeout used to be a fixed 10 s for every route, which cut off
slow but successful starts: the user got a `500` while the operation ran.

Running out of `BARBICAN_CITADEL_API_TIMEOUT_SECS` is `502` "outcome
unknown" (Citadel may have started the operation).

### Retry Logic

Triggers use `CitadelClient::call_with_retry`. A trigger is **not**
idempotent (each delivered POST creates a job), so Barbican only re-sends a
request that certainly did not arrive:

- **Connection failure** (refused, DNS): retried until
  `BARBICAN_CITADEL_API_RETRY_MAX` attempts have been made, with exponential
  backoff of 1 s, 2 s, 4 s, … (`1000 * 2^(attempt-1)` ms; not configurable).
- **Timeout or other failure after sending**: **not** retried; returned as
  `CitadelError::OutcomeUnknown`. Citadel may already have started the job,
  and a retry would start a second one.
- **401**: answered once by invalidating the cached service token and
  re-sending with a fresh one; not counted as an attempt. A second 401 is an
  error.
- **Any other non-2xx**: returned at once as `CitadelError::ApiError(status,
  message)`.
- **No service token** (Keycloak unreachable, unreadable token file): fails at
  once without retry.

```rust
// barbican/src/clients/citadel.rs — simplified shape
async fn call_with_retry<T: DeserializeOwned>(&self, url, body, operation) -> Result<T, CitadelError> {
    loop {
        attempts += 1;
        let response = self.build_request(url, body).await?.send().await;
        // 401 → invalidate token, re-send once (not counted)
        match response {
            Ok(resp) if resp.status().is_success() => return resp.json::<T>().await.map_err(ParseResponse),
            Ok(resp) => return Err(ApiError(status, error_body.message)),
            Err(e) if e.is_connect() && attempts < retry_max => sleep(backoff).await,
            Err(e) if e.is_connect() => return Err(RequestFailed(e)),
            Err(e) => return Err(OutcomeUnknown(e)),
        }
    }
}
```

---

## Progress Reporting

### Progress Update Pattern

Citadel periodically reports progress to Barbican during long-running operations:

**Endpoint Pattern:**
```
POST /api/v1/inbox/{id}/{operation}/progress
```

**Request Body** (`create/progress`, `publish/progress`):
```json
{
  "job_id": "uuid-string",
  "phase": "copying",
  "total_files": 100,
  "processed_files": 45,
  "total_bytes": 1073741824,
  "transferred_bytes": 483183820
}
```

**Request Body** (`delete/progress`):
```json
{
  "job_id": "uuid-string",
  "phase": "deleting",
  "total_bytes": 1048576,
  "deleted_bytes": 524288
}
```

**Response:** `200 OK` with the updated inbox document (`InboxDB`), whose
`progress` field is the stored `InboxProgress`:
```json
{
  "status": "publishing",
  "current_job_id": "uuid-string",
  "progress": {
    "phase": "copying",
    "total_files": 100,
    "processed_files": 45,
    "total_bytes": 1073741824,
    "transferred_bytes": 483183820,
    "deleted_bytes": 0,
    "updated_at": "2024-01-01T00:00:00Z"
  }
}
```
(abridged — other inbox fields omitted)

### Stored Progress (`InboxProgress`)

`common/src/models.rs` defines exactly these fields; Barbican stores the
raw counters and computes **no** derived values (there is no
percent-complete field — clients derive it from the counters if needed):

| Field | Set by |
|-------|--------|
| `phase` | All progress endpoints |
| `total_files`, `processed_files` | All progress endpoints (optional, default 0) |
| `total_bytes` | All progress endpoints |
| `transferred_bytes` | create/publish progress (0 for delete) |
| `deleted_bytes` | delete progress (0 for create/publish) |
| `updated_at` | Server time of the update |

`progress` is cleared (`null`) on `*/complete` and `*/failure`.

### Delete Progress

`delete/progress` (documented in
[API Reference](api-reference.md#delete-progress)) takes `total_bytes` and
`deleted_bytes` (plus optional `total_files`/`processed_files`). Citadel's job-progress forwarder
(`citadel/src/handlers/job_progress.rs`) maps the worker's generic
bytes-processed counter (`transferred_bytes`) to `deleted_bytes`. The
`citadel-job` worker's delete path does **not** currently report progress,
so this endpoint is exercised only by tests today.

### Recommended Update Frequency

- **Progress Updates**: Every 30 seconds during active operations
- **Final Update**: Always send complete/failure notification
- **Idle Periods**: No updates needed when operation is paused

### Progress Phases

| Phase | Description | Operation |
|-------|-------------|-----------|
| `preparing` | Setting up directories, validating paths | create |
| `copying` | Transferring files to destination | publish |
| `verifying` | Checking file integrity after transfer | publish |
| `cleaning` | Removing source files after successful transfer | delete |
| `finalizing` | Updating metadata, completing operation | all |

---

## Service-to-Service Communication

### Authentication

Each direction uses a Keycloak service account; tokens come from the shared
`common::ServiceTokenProvider` (client-credentials grant, cached and refreshed
30 s before expiry, re-fetched once after a 401).

**Configuration:**
```bash
# Citadel → Barbican (Citadel side)
CITADEL_BARBICAN_API_URL=http://barbican:8080
CITADEL_BARBICAN_CLIENT_ID=citadel
CITADEL_BARBICAN_CLIENT_SECRET=...   # from a Kubernetes Secret

# Barbican → Citadel (Barbican side)
BARBICAN_CITADEL_CLIENT_ID=barbican
BARBICAN_CITADEL_CLIENT_SECRET=...   # from a Kubernetes Secret
```

**Citadel → Barbican** (`*/{start,progress,complete,failure}`):
- Citadel sends a Bearer token on every call. (Previously it sent none, so
  every call was rejected by Barbican's auth layer.)
- Barbican requires a valid JWT whose `aud` contains
  `BARBICAN_KEYCLOAK_CLIENT_ID` and that holds the Barbican client role
  **`citadel`** (or `admin`); anything else gets `403`.
- **Keycloak setup:** create the `citadel` client role on the `barbican`
  client and grant it to Citadel's service account only (see
  [Authentication → Citadel → Barbican](authentication.md#citadel--barbican)).

**Barbican → Citadel** (`POST /api/v1/inbox/{id}/{create,publish,delete}`):
- Citadel's inbox routes are role-gated: the token needs `citadel` in `aud`
  (audience mapper on the `barbican` client) and the `barbican` service
  account needs the `write` role.
- `BARBICAN_CITADEL_SERVICE_TOKEN_FILE` is a development-only alternative,
  re-read on every refresh; it is rejected in production mode (unless
  `CI_TESTING` is set). See
  [Configuration → Citadel service token](configuration.md#citadel-service-token).

> **Changed (REVIEW.md rev. 2, B3):** these 12 action endpoints used to
> accept any valid Bearer token (D9), so any Barbican user could fabricate
> inbox state. They now require the `citadel` role
> ([architecture decision 12](architecture.md#12-dedicated-citadel-role-for-the-internal-routes)).
> The role name is fixed in code (`barbican::INTERNAL_ROLE`); there is no
> `BARBICAN_INTERNAL_ROLES` variable.

### HTTP Client

Barbican's Citadel client implementation:

```rust
pub struct CitadelClient {
    client: reqwest::Client,
    config: Config,
    /// `None` sends no Authorization header.
    token_provider: Option<Arc<ServiceTokenProvider>>,
}

impl CitadelClient {
    pub fn new(config: &Config, token_provider: Option<Arc<ServiceTokenProvider>>) -> Result<Self, CitadelError> { /* ... */ }

    pub async fn trigger_create(&self, inbox_id: &str, warehouse_path: &str)
        -> Result<common::api::CreateStartedResponse, CitadelError>;
    pub async fn trigger_publish(&self, inbox_id: &str)
        -> Result<common::api::JobStartedResponse, CitadelError>;
    pub async fn trigger_delete(&self, inbox_id: &str)
        -> Result<common::api::JobStartedResponse, CitadelError>;
}
```

The `job_id` is **generated by Citadel** and returned in
`JobStartedResponse { job_id, inbox_id, status, job_type, message }`;
Barbican's triggers never mint their own job ids (D9). Create runs
synchronously inside Citadel and returns
`CreateStartedResponse { inbox_id, inbox_path, status }` (no `job_id`).

### Network Considerations

- **Service Discovery**: Use Kubernetes service names or DNS
- **TLS**: Enable mutual TLS in production environments
- **Timeouts**: Configure appropriate timeouts (default: 30 seconds)
- **Retries**: Only undelivered requests (connection failures) are retried (see [Retry Logic](#retry-logic))
- **Circuit Breaker**: Citadel's Barbican client has one (it counts only retryable failures); Barbican's Citadel client does not

---

## Error Handling

### Citadel Error Responses

When an operation fails **after** its Barbican `*/start` transition
succeeded, Citadel calls the matching `*/failure` endpoint
(`create_failure`/`publish_failure`/`delete_failure`) so the inbox does not
stay `creating`/`publishing`/`deleting`. Previously these early failures left
the inbox stuck. On the Citadel side this is best-effort compensation
(`citadel/src/handlers/compensate.rs`), which also marks a publish/delete job
document `failed`.

**Request:**
```http
POST /api/v1/inbox/{id}/create/failure
Authorization: Bearer <citadel_jwt>
Content-Type: application/json
```

**Body:**
```json
{
  "job_id": "uuid-string",
  "error_code": "storage_error",
  "error_message": "<Citadel error text>",
  "total_bytes": 0,
  "transferred_bytes": 0
}
```

`total_bytes`/`transferred_bytes` are optional (default 0). The response is
the updated inbox document (`status: "failed"`, `error.code` = the sent
`error_code`).

### Error Codes Sent by Citadel

`error_code` is a free-form string stored in `inbox.error.code`. Citadel
currently sends:

| Code | Endpoint(s) | When |
|------|-------------|------|
| `storage_error` | `create/failure` | The inbox directory could not be created |
| `barbican_error` | `create/failure`, `publish/failure`, `delete/failure` | Barbican did not answer `create/complete`, or `*/start` failed ambiguously (it may have committed; REVIEW.md B7) |
| `executor_error` | `publish/failure`, `delete/failure` | The job could not be submitted to the executor |
| `publish_failed` | `publish/failure` | The publish job reported failure, or the poller found it terminated without a callback |
| `delete_failed` | `delete/failure` | Same, for delete jobs |
| `publish_timed_out`, `delete_timed_out` | `publish/failure`, `delete/failure` | The job exceeded `CITADEL_JOB_MAX_DURATION_SECS` |
| `cancelled` | `publish/failure`, `delete/failure` | An admin cancelled the job (Citadel `POST /api/v1/job/{job_id}/cancel`, B11) |
| `too_many_interruptions` | `publish/failure`, `delete/failure` | The cluster stopped the job's pod more than 3 times (drains, evictions, preemption); each earlier stop was rerun automatically (B16) |

Barbican itself writes `citadel_trigger_failed` (D2 fallback, no endpoint
call) when its **create** trigger to Citadel fails. A failed publish or delete
trigger leaves the inbox unchanged and is reported to the caller instead
(see [Trigger Errors](#trigger-errors)).

### Error Handling Strategy

1. **Log Error**: Citadel logs full error details
2. **Notify Barbican**: Call appropriate `/failure` endpoint
3. **Update State**: Barbican transitions inbox to `Failed`
4. **Alert Operators**: Monitoring system triggers alerts
5. **Manual Intervention**: Operators investigate and resolve

### Timeout Handling

**Citadel Responsibility:**
- Detect operation timeouts
- Report timeout as failure
- Clean up partial work

**Barbican Responsibility:**
- Record `progress.updated_at` on every progress update

Barbican does **not** implement stale-progress detection or SLA alerting;
staleness can be derived externally from `progress.updated_at` (e.g. no
update in 5 minutes while the inbox is `creating`/`publishing`/`deleting`).

---

## Configuration

### Barbican Configuration

```bash
# Citadel API endpoint
BARBICAN_CITADEL_API_URL=http://citadel:8081

# HTTP client timeout
BARBICAN_CITADEL_API_TIMEOUT_SECS=30

# Max attempts for undelivered requests (connection failures)
BARBICAN_CITADEL_API_RETRY_MAX=3

# Service account (client-credentials) for Barbican → Citadel triggers
BARBICAN_CITADEL_CLIENT_ID=barbican
BARBICAN_CITADEL_CLIENT_SECRET=...   # env.valueFrom.secretKeyRef
```

### Citadel Configuration

```bash
# Barbican API endpoint
CITADEL_BARBICAN_API_URL=http://barbican:8080

# Service account (client-credentials) for Citadel → Barbican calls
CITADEL_BARBICAN_CLIENT_ID=citadel
CITADEL_BARBICAN_CLIENT_SECRET=...

# Progress update interval
CITADEL_PROGRESS_UPDATE_INTERVAL_SECS=30

# Maximum job runtime (K8s activeDeadlineSeconds + poller timeout)
CITADEL_JOB_MAX_DURATION_SECS=86400
```

### Environment-Specific Settings

#### Development

```bash
BARBICAN_CITADEL_API_URL=http://localhost:8081
BARBICAN_CITADEL_API_TIMEOUT_SECS=60
BARBICAN_CITADEL_API_RETRY_MAX=5
```

#### Production

```bash
BARBICAN_CITADEL_API_URL=http://citadel.data-warehouse.svc.cluster.local:8081
BARBICAN_CITADEL_API_TIMEOUT_SECS=30
BARBICAN_CITADEL_API_RETRY_MAX=3
BARBICAN_CITADEL_CLIENT_ID=barbican
BARBICAN_CITADEL_CLIENT_SECRET=...   # env.valueFrom.secretKeyRef
```

---

## Monitoring and Observability

### Metrics to Track

**Barbican Side:**
- Citadel trigger success/failure rate
- Progress update frequency
- Operation completion time (P50, P95, P99)
- Error code distribution

**Citadel Side:**
- API response time from Barbican
- Token refresh frequency
- Retry attempt count
- Operation throughput

### Health Checks

**Barbican `/ready`** pings MongoDB only (`InboxStore::ping()`); it does
**not** check Citadel reachability or JWKS availability:

- `200 OK` — `{"status":"ready","mongodb":"connected"}`
- `503 Service Unavailable` — `{"status":"not_ready","mongodb":"disconnected"}`

See [API Reference](api-reference.md#ready).

### Logging

**Structured JSON logging recommended:**

```json
{
  "timestamp": "2024-01-01T00:00:00Z",
  "level": "INFO",
  "service": "barbican",
  "event": "citadel_trigger_success",
  "inbox_id": "507f1f77bcf86cd799439011",
  "operation": "create",
  "citadel_url": "http://citadel:8081",
  "duration_ms": 45
}
```

---

## Testing

### Test Layout

| Test | What it covers |
|------|----------------|
| `barbican/src/tests/citadel_client_tests.rs` | `CitadelClient` against a stub Citadel (axum on an ephemeral port) with a mock Keycloak from `common::test_utils::start_test_keycloak`: Bearer token sent, one refresh-and-retry on 401, persistent 401 is an error, a timeout is not retried, a connection failure is |
| `barbican/src/tests/handlers/trigger_tests.rs` | Synchronous publish/delete: every Citadel status mapped, Barbican never writes the inbox, 503 without a client |
| `barbican/src/tests/handlers/transition_tests.rs` | The `*/{start,progress,complete,failure}` endpoints Citadel calls, including `*/start` idempotency |
| `barbican/src/test_utils/citadel_stub.rs` | Shared stub Citadel used by the handler tests |
| `citadel/src/tests/barbican_client_tests.rs` | The other direction: Citadel's `BarbicanClient` token handling and retry/breaker classification |
| `citadel/tests/compensation.rs` | Citadel's start-failure handling (MongoDB; `--features integration-tests`) |
| `e2e/tests/publish_delete.rs` | Barbican → Citadel → Barbican for real, both services in one process (MongoDB; `--features integration-tests`); see `e2e/README.md` |

### Example: stub Citadel

```rust
// Abridged from barbican/src/tests/citadel_client_tests.rs
let (url, stub) = start_stub(0).await;              // axum stub of Citadel
let kc = start_test_keycloak("test").await;         // JWKS + token endpoint
let provider = ServiceTokenProvider::new(ServiceTokenSource::ClientCredentials {
    token_url: kc.auth_config("x").token_url(),
    client_id: "barbican".into(),
    client_secret: SecretString::new(TEST_CLIENT_SECRET),
});
let config = Config { citadel_api_url: url, ..Config::default() };
let client = CitadelClient::new(&config, Some(Arc::new(provider))).unwrap();

client.trigger_publish("abc").await.unwrap();
assert!(stub.seen.lock().unwrap()[0].as_deref().unwrap().starts_with("Bearer "));
```

---

*See also:*
- [Architecture](architecture.md) - System design overview
- [State Machine](state-machine.md) - Inbox lifecycle
- [API Reference](api-reference.md) - Endpoint documentation
- [Configuration](configuration.md) - Environment variables