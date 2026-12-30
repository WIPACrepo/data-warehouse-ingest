# Barbican Integration

Citadel's side of the integration: the Barbican API client, its retries and
circuit breaker, and what Citadel does when a call fails. What both services
agree on (ownership, the call sequence of each operation, the timeout budget,
failure codes) is in [common: Service Integration](../../../common/src/docs/service-integration.md).

## Table of Contents

- [Overview](#overview)
- [Barbican API Client](#barbican-api-client)
- [Authentication to Barbican](#authentication-to-barbican)
- [Retry Strategy](#retry-strategy)
- [Inbox State Ownership](#inbox-state-ownership)
- [Configuration](#configuration)
- [Error Handling](#error-handling)
- [Monitoring](#monitoring)

---

## Overview

1. Citadel reads inbox metadata directly from the shared MongoDB `inboxes` collection (read-only, `inboxes_collection()`)
2. Citadel requests every inbox state change through Barbican's API
3. Citadel alone owns the inbox directories, the `jobs` collection and the callback nonces

See [common: Ownership](../../../common/src/docs/service-integration.md#ownership).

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

**Note:** Citadel reads inbox metadata directly from MongoDB using `inboxes_collection()` rather than calling the Barbican API.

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

All methods go through a private `post_action` → `do_post` → `send_once` helper. Request bodies are the shared wire types in `common::api`, so Citadel sends exactly what Barbican's handlers decode.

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

The reasons for this classification are in [DD-11](../../../DESIGN_GOALS.md#dd-11-bounded-retries-and-a-circuit-breaker-towards-barbican).

---

## Authentication to Barbican

Every call carries Citadel's service token
([common: Service-to-service tokens](../../../common/src/docs/auth.md#service-to-service-tokens),
[variables](configuration.md#barbican-service-token)). When it is refused:

- **`401`**: `do_post` invalidates the token and resends once. This inner retry is not a `post_action` retry and does not count toward the circuit breaker. If Barbican still answers `401`, the call fails with `BadGateway` ("check `CITADEL_BARBICAN_CLIENT_ID/SECRET` and the Keycloak audience mapper"). It is a configuration problem, so it is not retried and does not count toward the breaker.
- **`403`**: the service account lacks the Barbican client role `citadel`; a misconfiguration, not retried.
- **Token unavailable** (Keycloak down, bad credentials): `ServiceUnavailable` (`503`) for that attempt.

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
- **Budget**: worst case per call ≈ `3 × 5 s + 1 s + 2 s = 18 s`, which must fit into the [timeout budget](../../../common/src/docs/service-integration.md#timeout-budget)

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
- **Trip threshold**: the breaker opens after `CITADEL_BARBICAN_BREAKER_THRESHOLD` (default 5) consecutive failed calls. Each counted call has already been retried (`CITADEL_BARBICAN_API_RETRY_MAX`, default 2), so with the defaults Barbican failed 15 attempts in a row. Rejections (4xx) never count.
- **Open**: calls fail fast with `AppError::ServiceUnavailable("Barbican circuit breaker open")`; the `citadel_circuit_breaker_state` gauge is `1`.
- **Cooldown / half-open**: after **30 s** (`HALF_OPEN_AFTER_SECS`, not configurable) **one** caller is let through as a test call; all others keep failing fast until it ends, so a Barbican that may still be down is not hit by every caller at once. A success or a 4xx closes the breaker (gauge `0`); a retryable failure re-opens it with a fresh 30 s cooldown. The test-call slot is released by a guard when the call ends however it ends (also if the caller's future is dropped), so a lost test call cannot keep the breaker open for good.

The breaker state is per-process (not shared across Citadel replicas).

---

## Inbox State Ownership

### Single Writer

Citadel never writes inbox status to MongoDB; it requests transitions, and Barbican applies its rules and optimistic locking ([common: Ownership](../../../common/src/docs/service-integration.md#ownership)).

### Transitions Citadel Requests

| Operation | Caller | Calls | Resulting state |
|-----------|--------|-------|-----------------|
| Create directory | `create_inbox` handler | `create_start` → (mkdir) → `create_complete` | `Creating` → `Ready` |
| Publish (start) | `publish_inbox` handler (via `job_start.rs`) | `publish_start` | `Ready` → `Publishing` |
| Delete (start) | `delete_inbox` handler (via `job_start.rs`) | `delete_start` | `Ready`/`Failed` → `Deleting` |
| Progress | `job_progress` handler | `publish_progress` / `delete_progress` | unchanged |
| Terminal | `job_callback` handler | `publish_complete`/`publish_failure`/`delete_complete`/`delete_failure` | `Published`/`Deleted`/`Failed` |
| Self-heal | `polling/job_status.rs` | e.g. re-issues `publish_complete` for an inbox stuck in `Publishing` | `Published` |

Citadel's `*/start` calls are the **only** way an inbox enters `Creating`, `Publishing` or `Deleting`. This holds whether the trigger came from Barbican (on behalf of a user) or from a client calling Citadel directly. Barbican's `*/start` is idempotent for the same `job_id`, so a resend after a timeout is safe.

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

### Disconnect Safety

The create, publish and delete handlers validate the request and then run everything from the job insert onwards in `job_start::run_detached`, so the sequence always finishes; a panic inside it becomes `500 internal_error`. Without this, a disconnect between `*_start` and `executor.submit` would leave the inbox `Publishing`/`Deleting` with a job that never runs. See [common: Client Disconnects](../../../common/src/docs/service-integration.md#client-disconnects).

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
- `publish_inbox`: rejects if `inbox_path.is_none()`
- `delete_inbox`: only checks that the inbox exists (one whose create failed has no `inbox_path`)

---

## Configuration

The variables and examples are in
[Configuration: Barbican API Coordination](configuration.md#barbican-api-coordination).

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
- [Barbican's Citadel Integration](../../../barbican/src/docs/citadel-integration.md) - The other side
