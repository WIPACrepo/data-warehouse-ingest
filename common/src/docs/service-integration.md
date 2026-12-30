# Barbican ↔ Citadel Integration

The contract between the two services: who owns what, the order of calls for
each operation, the time limits that must fit together, and the failure codes.
Each service's own client and handlers are described in its own docs:
[Barbican's side](../../../barbican/src/docs/citadel-integration.md),
[Citadel's side](../../../citadel/src/docs/barbican-integration.md).

## Table of Contents

- [Ownership](#ownership)
- [Operation Flows](#operation-flows)
- [Client Disconnects](#client-disconnects)
- [Timeout Budget](#timeout-budget)
- [Progress Reports](#progress-reports)
- [Failure Codes](#failure-codes)
- [Authentication](#authentication)
- [See also](#see-also)

---

## Ownership

| Concern | Owner | The other service |
|---------|-------|-------------------|
| Inbox documents (`inboxes` collection) | Barbican, the only writer | Citadel reads them directly from MongoDB |
| Inbox state and its rules | Barbican | Citadel requests transitions through Barbican's API |
| Steps into `creating`, `publishing`, `deleting` | Requested only by Citadel (`*/start`) | Barbican's user handlers never write these states |
| Inbox directories and published data | Citadel | — |
| Jobs and callback nonces (`jobs`, `callback_nonces` collections) | Citadel | — |

Both services must use the same collection: `BARBICAN_MONGODB_INBOX_COLLECTION`
and `CITADEL_MONGODB_INBOX_COLLECTION` must be equal. The document is
[`InboxDB`](models.md#inboxdb); the request and response bodies are in
[api.md](api.md).

The reasons are in [DD-1](../../../DESIGN_GOALS.md#dd-1-barbican-owns-inbox-metadata-citadel-owns-the-files)
and [DD-4](../../../DESIGN_GOALS.md#dd-4-only-citadel-starts-an-operation).

---

## Operation Flows

### Create

Barbican does not wait for Citadel.

```
Client ──POST /inbox──▶ Barbican (inbox: active)
Client ◀──202────────── Barbican ──POST /inbox/{id}/create──▶ Citadel
                        Barbican ◀──create/start───────────── │ (active → creating)
                                                              │ make the directory
                        Barbican ◀──create/complete────────── │ (creating → ready)
```

If the trigger itself fails, Barbican moves an inbox that is still `active` or
`creating` to `failed` (`citadel_trigger_failed`).

### Publish and Delete

Barbican waits until Citadel has **started** the job; the work itself is
asynchronous ([DD-5](../../../DESIGN_GOALS.md#dd-5-publish-and-delete-wait-for-the-job-to-start)).

```
Client ──POST /publish──▶ Barbican ──POST /publish──▶ Citadel
                                                        │ insert job, quota check (429)
                          Barbican ◀──publish/start──── │ (ready → publishing)
                                                        │ submit the job
Client ◀──202 {job_id}─── Barbican ◀──202 {job_id}───── │
                                                        ⋮ job runs, reports to Citadel
                          Barbican ◀──publish/progress─ │
                          Barbican ◀──publish/complete─ │ (publishing → published)
                                   or publish/failure     (publishing → failed)
```

Delete is the same with `delete/*`: `ready` or `failed` → `deleting` →
`deleted` or `failed`. `citadel-job` does not report progress for a delete.

If Citadel refuses the start, Barbican returns the error and the inbox is
unchanged. If something fails **after** `*/start` succeeded, Citadel calls the
matching `*/failure` ([Compensation](../../../citadel/src/docs/barbican-integration.md#compensation)).

---

## Client Disconnects

When a client disconnects, hyper drops the handler's future, which cancels it
at whatever `.await` it is on. Both services therefore run the part that must
not stop half-way in `tokio::spawn` and await the `JoinHandle`; dropping the
handle does not cancel the task
([DD-6](../../../DESIGN_GOALS.md#dd-6-start-sequences-survive-a-client-disconnect)).

| Service | Detached part | Code |
|---------|---------------|------|
| Barbican | the publish/delete trigger to Citadel | `handlers/trigger.rs::trigger_job` |
| Citadel | everything from the job insert (create: from `create/start`) onwards | `handlers/job_start.rs::run_detached` |

---

## Timeout Budget

A publish or delete request waits for Citadel's whole start sequence, which
waits for Barbican's `*/start`. Every wait must fit inside the one that
carries it:

| Step | Bound | Default |
|------|-------|---------|
| Citadel → Barbican `*/start`, worst case | `(CITADEL_BARBICAN_API_RETRY_MAX + 1) × CITADEL_BARBICAN_API_TIMEOUT_SECS + backoff` | 3 × 5 s + 1 s + 2 s = 18 s |
| Citadel request timeout (its trigger routes wait for that call) | `CITADEL_REQUEST_TIMEOUT_SECS`, **must exceed** the line above (startup check) | 25 s |
| Barbican → Citadel trigger, total incl. retries (5 s connect timeout per attempt) | `BARBICAN_CITADEL_API_TIMEOUT_SECS`; keep it **above** `CITADEL_REQUEST_TIMEOUT_SECS` so Barbican hears Citadel's answer (not checkable across services) | 30 s |
| Barbican request timeout (publish/delete wait for the trigger) | `BARBICAN_REQUEST_TIMEOUT_SECS`, **must exceed** the line above (startup check) | 45 s |

A bound that is too short cuts off a slow but successful start: the user gets
an error while the operation runs. Running out of
`BARBICAN_CITADEL_API_TIMEOUT_SECS` is a `502`; Citadel may have started the
operation, so check the inbox before retrying.

---

## Progress Reports

```
citadel-job ──POST /api/v1/job/progress──▶ Citadel ──{publish,delete}/progress──▶ Barbican
```

- `citadel-job` reports every `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS`
  (default 30 s) during a publish.
- The worker sends one byte counter, *bytes processed*. Citadel forwards it as
  `transferred_bytes` for a publish and as `deleted_bytes` for a delete.
- Barbican stores the raw counters as
  [`InboxProgress`](models.md#inboxprogress) and clears them on `*/complete`
  and `*/failure`. There is no percent-complete field.
- Neither service detects stale progress. Derive it from `progress.updated_at`.

| `phase` | Meaning |
|---------|---------|
| `initializing` | The job has started, no file is being copied yet |
| `transferring` | Files are being copied and verified |
| `committed` | The data is in place at the destination |
| `failed` | The transfer failed |
| `in_progress` | The worker sent no phase |

Citadel refuses any other phase from a worker
(`handlers/job_progress.rs::PHASES`). Barbican stores the phase as sent.

---

## Failure Codes

`error_code` in a `*/failure` request is a free-form string, stored in
`inbox.error.code`. Citadel sends:

| Code | Endpoint(s) | When |
|------|-------------|------|
| `storage_error` | `create/failure` | The inbox directory could not be created |
| `barbican_error` | `create/failure`, `publish/failure`, `delete/failure` | Barbican did not accept `create/complete`, or `*/start` failed ambiguously (it may have committed) |
| `executor_error` | `publish/failure`, `delete/failure` | The job could not be submitted to the executor |
| `publish_failed`, `delete_failed` | `publish/failure`, `delete/failure` | The job reported failure, or the poller found it ended without a callback |
| `publish_timed_out`, `delete_timed_out` | `publish/failure`, `delete/failure` | The job exceeded `CITADEL_JOB_MAX_DURATION_SECS` |
| `cancelled` | `publish/failure`, `delete/failure` | An admin cancelled the job |
| `too_many_interruptions` | `publish/failure`, `delete/failure` | The cluster stopped the job's pod more than 3 times |
| `max_total_bytes_exceeded`, `declared_size_exceeded` | `publish/failure` | The [byte budget](../../../citadel/src/docs/recursive-transfer.md#byte-budget) was exceeded |
| `foreign_owner`, `hard_link`, `special_file`, `invalid_file_name`, `inbox_not_a_directory`, `ownership_failed`, `ownership_not_taken` | `publish/failure`, `delete/failure` | The [inbox take-over](../../../citadel/src/docs/security-considerations.md#inbox-take-over) refused the inbox or failed |

Barbican itself writes `citadel_trigger_failed` when its **create** trigger
fails.

---

## Authentication

Each direction uses a Keycloak service account and
`common::ServiceTokenProvider`. Variables, caching, startup rules and the
Keycloak setup of both accounts are in
[auth.md: Service-to-service tokens](auth.md#service-to-service-tokens).

---

## See also

- [api.md](api.md) - Request and response bodies
- [models.md](models.md) - The inbox document
- [auth.md](auth.md) - Tokens and roles
- [Barbican state machine](../../../barbican/src/docs/state-machine.md) - Authoritative transition rules
- [Citadel state machine](../../../citadel/src/docs/state-machine.md) - Job lifecycle
- [e2e tests](../../../e2e/README.md) - Both services running together
