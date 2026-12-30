# Citadel Integration

Barbican's side of the integration: how it triggers Citadel, how it retries and
maps errors, and how it stores progress. What both services agree on
(ownership, the call sequence of each operation, the timeout budget, failure
codes) is in [common: Service Integration](../../../common/src/docs/service-integration.md).

## Table of Contents

- [Overview](#overview)
- [Automatic Triggers](#automatic-triggers)
- [Progress Reporting](#progress-reporting)
- [Service-to-Service Communication](#service-to-service-communication)
- [Error Handling](#error-handling)
- [Configuration](#configuration)

---

## Overview

1. Barbican triggers Citadel's operations for its clients
2. Citadel calls back Barbican's internal routes to change the inbox state and report progress
3. Both services read the same inbox collection; only Barbican writes it ([Ownership](../../../common/src/docs/service-integration.md#ownership))

---

## Automatic Triggers

### Trigger Pattern

Barbican automatically triggers **Citadel** operations (the single outward
cross-service edge) when external clients perform certain actions. The
triggers are `POST /api/v1/inbox/{id}/create|publish|delete` **on the Citadel
service** (`barbican/src/clients/citadel.rs`). Barbican's own `create/start`,
`publish/start`, etc. action endpoints are invoked **by Citadel**
(`BarbicanClient`), never by Barbican.

| Client Action | Barbican waits for Citadel? | Citadel Trigger (on Citadel) | Barbican Response |
|---------------|-----------------------------|------------------------------|-------------------|
| `POST /api/v1/inbox` | No (fire-and-forget) | `POST /api/v1/inbox/{id}/create` (body `CreateInboxRequest`) | 202 Accepted, inbox `active` |
| `POST /api/v1/inbox/{id}/publish` | **Yes** | `POST /api/v1/inbox/{id}/publish` (body `{}`) | Citadel's outcome: 202 + `job_id`, or its error |
| `DELETE /api/v1/inbox/{id}` | **Yes** | `POST /api/v1/inbox/{id}/delete` (body `{}`) | Citadel's outcome: 202 + `job_id`, or its error |

All request and response bodies are the shared wire types in
[`common::api`](../../../common/src/docs/api.md).

### Who Changes the Inbox State

Barbican's user handlers never write `creating`, `publishing` or `deleting`:
Citadel requests those steps with `*/start` while it handles the trigger
([Ownership](../../../common/src/docs/service-integration.md#ownership)).

### Publish and Delete: Synchronous Trigger

The publish and delete handlers (`handlers/publish_inbox.rs`,
`handlers/delete_inbox.rs`) run read-only fast checks, then call
`handlers/trigger.rs::trigger_job`, which waits for Citadel
([call sequence](../../../common/src/docs/service-integration.md#publish-and-delete)):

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
  Barbican still starts, so reads and create keep working
  ([DD-5](../../../DESIGN_GOALS.md#dd-5-publish-and-delete-wait-for-the-job-to-start)).

#### Client Disconnects

`trigger_job` runs detached from the request, so the trigger always finishes;
after a disconnect its result is only logged. See
[common: Client Disconnects](../../../common/src/docs/service-integration.md#client-disconnects).

### Create: Fire-and-Forget

The handler returns 202 (`active`) and triggers Citadel
in a spawned task. If the trigger fails, `apply_trigger_failure` moves an
inbox still `active`/`creating` to `failed` (`citadel_trigger_failed`). This
fallback applies to create only.

```rust
// handlers/create_inbox.rs (abridged)
tokio::spawn(async move {
    match citadel.trigger_create(&id_str, &destination, &warehouse_path).await {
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

For a `4xx`, Citadel's message (from its `ErrorBody`) is kept in the response.
For a `5xx` the client gets a generic message with a log reference, and the
detail (including "outcome unknown") is only in Barbican's log
([common: Error Handling](../../../common/src/docs/infrastructure.md#error-handling)).

### Trigger Configuration

The variables are in
[Configuration: Citadel Integration](configuration.md#citadel-integration). How
the timeouts of both services must fit together is in
[common: Timeout Budget](../../../common/src/docs/service-integration.md#timeout-budget).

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

Citadel reports progress with `create/progress`, `publish/progress` and
`delete/progress`; the request bodies are in the
[API Reference](api-reference.md#internal-api-endpoints). Barbican stores the
raw counters in the inbox's `progress`
([`InboxProgress`](../../../common/src/docs/models.md#inboxprogress)), sets `updated_at` to the
server's time, and answers with the updated inbox document. It sets
`deleted_bytes` to 0 for create and publish, and `transferred_bytes` to 0 for
delete.

Report frequency and phases are in
[common: Progress Reports](../../../common/src/docs/service-integration.md#progress-reports).

---

## Service-to-Service Communication

### Authentication

- **Citadel → Barbican**: the internal routes need the Barbican client role
  `citadel` (or `admin`); anything else gets `403`. The role name is fixed in
  code (`barbican::INTERNAL_ROLE`).
- **Barbican → Citadel**: each trigger carries Barbican's service token.

See [Authentication: Service Accounts](authentication.md#service-accounts).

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

    pub async fn trigger_create(&self, inbox_id: &str, destination: &str, warehouse_path: &str)
        -> Result<common::api::CreateStartedResponse, CitadelError>;
    pub async fn trigger_publish(&self, inbox_id: &str)
        -> Result<common::api::JobStartedResponse, CitadelError>;
    pub async fn trigger_delete(&self, inbox_id: &str)
        -> Result<common::api::JobStartedResponse, CitadelError>;
}
```

The `job_id` is **generated by Citadel** and returned in
`JobStartedResponse { job_id, inbox_id, status, job_type, message }`;
Barbican's triggers never mint their own job ids. Create runs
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

### Failure Reports from Citadel

When an operation fails after its `*/start` succeeded, Citadel calls the
matching `*/failure` route. Barbican moves the inbox to `failed` and stores the
sent `error_code` in `error.code`. The request bodies are in the
[API Reference](api-reference.md#internal-api-endpoints).

### Error Codes

The codes Citadel sends, and Barbican's own `citadel_trigger_failed`, are in
[common: Failure Codes](../../../common/src/docs/service-integration.md#failure-codes). A failed
publish or delete **trigger** leaves the inbox unchanged and is reported to the
caller instead (see [Trigger Errors](#trigger-errors)).

### Error Handling Strategy

1. **Log Error**: Citadel logs full error details
2. **Notify Barbican**: Call appropriate `/failure` endpoint
3. **Update State**: Barbican transitions inbox to `Failed`
4. **Alert Operators**: Monitoring system triggers alerts
5. **Manual Intervention**: Operators investigate and resolve

### Timeout Handling

Citadel detects jobs that run too long and reports them as a failure. Barbican
records `progress.updated_at` on every progress update; it does **not** detect
stale progress or raise alerts.

---

## Configuration

Barbican's variables and examples are in
[Configuration: Citadel Integration](configuration.md#citadel-integration);
Citadel's are in
[Citadel configuration](../../../citadel/src/docs/configuration.md#barbican-api-coordination).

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

`/ready` pings MongoDB only; it does **not** check Citadel or the JWKS. See
[API Reference](api-reference.md#ready).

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
