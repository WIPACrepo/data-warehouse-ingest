# State Machine

Documentation of the job lifecycle and the inbox state coordination Citadel participates in.

## Table of Contents

- [Overview](#overview)
- [Job Statuses](#job-statuses)
- [Job Lifecycle Diagram](#job-lifecycle-diagram)
- [Transitions in the Code](#transitions-in-the-code)
- [Job Type Checklist](#job-type-checklist)
- [Inbox State Coordination](#inbox-state-coordination)
- [Failure Handling](#failure-handling)
- [Terminal States](#terminal-states)

---

## Overview

Citadel manages two stateful concerns:

1. **Job lifecycle** (Citadel-owned): publish/delete operations tracked in the `jobs` collection through `queue → running → terminal`.
2. **Inbox state coordination**: Citadel does **not** own inbox state — it reads inbox metadata and requests transitions via the Barbican API. The authoritative state machine lives in [Barbican's docs](../../barbican/src/docs/state-machine.md).

This document focuses on the job lifecycle (fully owned by Citadel) and describes the inbox coordination from Citadel's perspective.

---

## Job Statuses

Defined in [`jobs/types.rs`](../jobs/types.rs):

```rust
pub enum JobStatus {
    Queued,     // Job created in MongoDB, not yet submitted
    Running,    // Submitted to executor (K8s job/pod created, or mock)
    Completed,  // Callback received with success=true
    Failed,     // Callback received with failure, or submission failed
    Cancelling, // Cancel requested; in progress
    Cancelled,  // Cancellation finished
    TimedOut,   // Job exceeded max duration
}
```

### Status Descriptions

| Status | Description | Terminal? |
|--------|-------------|-----------|
| `Queued` | Record inserted into `jobs`; not yet handed to an executor | No |
| `Running` | Executor accepted the job (`executor_id` set) | No |
| `Completed` | Callback with `status=completed` and `result.success=true` | Yes |
| `Failed` | Callback failure, failed submission (compensation), or rejected completion | Yes |
| `Cancelling` | `POST /job/{id}/cancel` was accepted; waiting for the job to report (or for the poller after `CITADEL_JOB_CANCEL_GRACE_SECS`). A callback in this state is processed normally | No |
| `Cancelled` | The job reported `cancelled` after a cancel request, or the poller finished an unreported cancel | Yes |
| `TimedOut` | Callback with `status=timed_out`, or the job-status poller (`detect_timed_out_jobs`) finding a `queued`/`running` job older than `CITADEL_JOB_MAX_DURATION_SECS` | Yes |

---

## Job Lifecycle Diagram

```
                  POST /inbox/{id}/publish | POST /inbox/{id}/delete
                                |
                                v
                          ┌───────────┐
                          │  Queued   │◄──── insert JobDB (jobs collection)
                          └─────┬─────┘
                                │ executor.submit(&job)
                                v
                          ┌───────────┐
                 ┌────────│  Running  │────────┐
                 │        └─────┬─────┘        │
                 │              │ callback     │
                 │              v              │
                 │        ┌───────────┐        │
                 │        │ Completed │        │
                 │        └───────────┘        │
                 │                             │
                 │        ┌───────────┐        │
                 │        │  Failed   │◄───────┤
                 │        └───────────┘        │
                 │                             │
                 │        ┌───────────┐        │
                 │        │ TimedOut  │◄───────┤
                 │        └───────────┘        │
                 │                             │
                 │        ┌────────────┐       │
                 └───────▶│ Cancelled  │◄──────┘
                          └────────────┘
                               ▲
                               │ cancel POST /job/{id}/cancel
                               │ (admin) — via Cancelling
```

For a visual of the *inbox* state machine (owned by Barbican), see [Barbican State Machine](../../barbican/src/docs/state-machine.md).

---

## Transitions in the Code

### Queued → Running

Where: [`handlers/job_start.rs`](../handlers/job_start.rs), called by [`handlers/publish_inbox.rs`](../handlers/publish_inbox.rs) and [`handlers/delete_inbox.rs`](../handlers/delete_inbox.rs). Steps 1–7 run in a detached task, so a client disconnect cannot stop them part-way (D-B1.3).

1. `JobDB::new` creates the record with `status = Queued`
2. `jobs_collection.insert_one(&job)`
3. Quota check: `count_documents` over `[queued, running, cancelling]` jobs of the same type; at/above `CITADEL_QUEUE_PUBLISH_RATE_LIMIT` (10) / `CITADEL_QUEUE_DELETE_RATE_LIMIT` (20) → roll back the JobDB and return `429 Too Many Requests` (D8)
4. Barbican inbox transition to `publishing` / `deleting` (`*/start`; the only place this happens, D-B1.1). A definite rejection (404/409/422) removes the job row and returns Barbican's status; an ambiguous failure moves the job **Queued → Failed** via compensation
5. `app_state.executor.submit(&job, &job_key)` (key derived from the master, [architecture decision 25](architecture.md#25-each-job-signs-its-requests-with-its-own-key)) returns an `executor_id` — on failure the job goes **Queued → Failed** via compensation (see [Job Submission Failures](#job-submission-failures))
6. `record_running`: `Queued → Running` + `executor.executor_id`, only if the job is still as inserted (`{job_id, version, status: queued}`), with `$inc version`. If a fast job's callback (or a cancel) already moved it on, its status is kept and only a missing executor id is filled in (this used to be a whole-document `replace_one` that could put a `completed` job back to `running`)
7. A failure in step 6 is only logged; the request still returns `202` because the job is already running (a job left `queued` is cancelled by the poller after 5 minutes)

> **Note**: Queue admission is enforced by a **MongoDB-backed in-flight count** (no semaphore): the `JobQueue`/`JobProcessor` modules were removed (they had no callers). The counter is the source of truth for both submit paths.

### Job writes and their guards

Every write to a job document, and what stops it from undoing a concurrent write:

| Write | Where | Guard |
|-------|-------|-------|
| Insert | `job_start::start_job` | new document |
| Roll back a rejected start | `publish_inbox::rollback_job` | deletes by the request's fresh UUID `job_id`, before the job was ever submitted (no other writer acts on it yet) |
| `queued → running` | `job_start::record_running` | `{job_id, version, status: queued}` + `$inc version`; otherwise only sets a missing executor id |
| Terminal result (callback, poller) | `jobs::finish::persist_terminal_job_update` (via `finish_job`) | `{job_id, version}` + `$inc version` |
| Progress | `job_progress::record_progress` | `status ∈ {queued, running, cancelling}`; sets only `progress` (no other write touches it), no version bump |
| Notification error | `jobs::finish::push_job_error` | none: `$push` to `errors` only, which cannot undo another write and is never erased (no whole-document writes remain) |
| Compensation `→ failed` | `compensate::mark_job_failed` | `status ∈ {queued, running}` + `$inc version` |
| `→ cancelling` | `cancel_job`, poller `cancel_stale_queued_jobs`, `record_interruption` (4th interruption, if stopping fails) | `{job_id, version}` + `$inc version` |
| `→ cancelled` / `timed_out` / settled `completed`/`failed` | poller (`finish_job`) | `{job_id, version}` + `$inc version` |
| `barbican_synced_at` | `finish_job`, self-heal | none: sets only this marker, which no other write touches |

### Running → Completed

Where: [`handlers/job_callback.rs`](../handlers/job_callback.rs).

- Callback received with `status = "completed"` and `result.success == true`
- `job.status = Completed`
- `job.result = Some(JobResult { success, files_transferred, total_bytes, completed_at })`
- Terminal JobDB write is **optimistic-locked** (`{job_id, version}` filter + `$inc version`) so a delayed/stale callback can't overwrite a newer version (P2.3)
- Then: notify catalog → (if catalog succeeded) notify LTA (`notify_errors_total{target}` + `errors` push on failure)
- Finally: forward the terminal state to Barbican (`publish_complete` / `delete_complete`) — non-fatal, metered (P1.2, D1)

### Running → Failed

- Callback with `status = "failed"`, or `completed` with `result.success == false`
- `job.status = Failed`; a `JobError` is appended for failure callbacks
- Common causes on publish jobs (see [Recursive Transfer](recursive-transfer.md#error-collection--cancellation)):
  - **Threshold failure**: `max_errors_before_fail` errors collected (e.g. a broken symlink with the default threshold of 1) — the cancellation token fires, workers stop, and the run fails
  - **Structural failure**: symlink loop, max recursion/symlink depth, max file/symlink/path-length limits — always fail immediately
  - **Security failure**: external symlink rejected, integrity scan failure, insufficient disk space, warehouse path outside the job's destination — fail before or during copy
  - In all failure cases the warehouse is left clean (atomic rollback) and the **inbox is untouched**; any collected error fails the job, also below `max_errors_before_fail` (a higher threshold only reports more of them at once)

### Running → Completed | Failed without a callback

Where: [`polling/job_status.rs`](../polling/job_status.rs) `settle_finished_jobs`; the outcome is recorded through [`jobs/finish.rs`](../jobs/finish.rs) `finish_job`, the same path as the callback (version-checked write, metrics, catalog/LTA for a completed publish, Barbican transition).

Each tick, for every `running` job the poller asks the executor (`ExecutorJobState`):

| Executor says | Outcome | Error code |
|---------------|---------|------------|
| `Running` | none (wait) | |
| `Succeeded` (the pod exited 0, which `citadel-job` does only after success) | `Completed`; counts from the last progress report | |
| `Failed` | `Failed` | `job_failed_no_callback` |
| `NotFound` (K8s removed the Job after its 1 h TTL, or Citadel restarted with the mock executor) | from storage: committed → `Completed`, otherwise `Failed` | `job_lost` |

**Storage evidence** (`storage_shows_success`; Citadel mounts the same storage as the job pods):
- publish: `{destination path}/{warehouse_path}` exists (the job's destination, decision 28). With `atomic_transfer` (default) it appears only at commit; without it the inbox must also be empty or gone.
- delete: the inbox directory is gone.

Previously, every finished job without a callback was marked `Failed`, and Kubernetes reported a missing Job as `Completed`, so a committed publish whose callback was lost ended with `publish_failure`.

### Barbican self-heal (`barbican_synced_at`)

A finished job is marked `barbican_synced_at` once Barbican needs nothing more for it: it accepted the final transition, definitely rejected it (404/409/422), or the inbox is no longer in progress under this job. The self-heal step reads only finished jobs **without** that marker (index `status_barbican_synced_at`) and re-sends the matching transition; transport errors, 5xx and an open breaker are retried next tick. It used to re-read every finished job on every tick.

### Running → Running: interrupted by the cluster

Kubernetes replaces a pod the cluster stopped (`podFailurePolicy`: `Ignore` on the `DisruptionTarget` condition; drains, evictions, preemption, node loss), and never a pod that failed (`backoffLimit: 0`, `FailJob` on a non-zero exit). The stopped pod gets SIGTERM and reports `interrupted`:

1. Citadel appends an `interrupted` entry; the job stays `running` and the replacement pod continues it. The transfer is rerun-safe (stale temp dirs removed; a commit marker lets a rerun finish an interrupted cleanup instead of copying again; see [Recursive Transfer](recursive-transfer.md#atomic-transfer-pattern)); a rerun delete treats a missing inbox as done.
2. The fourth interruption (`MAX_INTERRUPTIONS = 3`): the executor removes the Job (no more replacements) and the job ends `Failed`, Barbican `*_failure` with code `too_many_interruptions`. If removing it fails, the job goes `cancelling` and the poller finishes it with the same code.

### Running → TimedOut

- Callback with `status = "timed_out"` → `job.status = TimedOut`
- The `JobStatusPoller` also detects jobs exceeding `CITADEL_JOB_MAX_DURATION_SECS`, asks the executor to stop them, and marks them `timed_out` (version-checked); the self-heal step then sends Barbican `*_failure` with code `{op}_timed_out`.

### Running → Cancelling → Cancelled | Completed | Failed

Where: [`handlers/cancel_job.rs`](../handlers/cancel_job.rs), the callback
([`handlers/job_callback.rs`](../handlers/job_callback.rs)) and the poller
([`polling/job_status.rs`](../polling/job_status.rs) `finalize_cancelling_jobs`).
See [architecture decision 17](architecture.md#17-cancel-is-a-request-the-job-reports-the-outcome).

1. A `running` job can be cancelled, and so can a `queued` job older than `STALE_QUEUED_AFTER_SECS` (300 s: its start sequence never finished). A fresh `queued` job → `409`, retry. The poller also cancels stale `queued` jobs by itself (`cancel_stale_queued_jobs`, error code `stale_queued`), instead of waiting for the 24 h timeout
2. `Cancelling` + `cancel_requested_at`, version-checked; the executor is asked to stop the job (K8s Job and pods deleted; mock SIGTERM). Response `202`
3. `citadel-job` gets SIGTERM, stops its transfer, and reports:
   - `cancelled` → job `Cancelled`, Barbican `*_failure` code `cancelled` (inbox `failed`, can then be deleted)
   - `completed` (it had committed first) → job `Completed`, `*_complete` as usual
4. No callback after `CITADEL_JOB_CANCEL_GRACE_SECS` → the poller stops the job again (if that fails, it retries next tick) and reads the outcome from storage: committed → `Completed` + `*_complete`; otherwise `Cancelled` + `*_failure(cancelled)`
5. An `interrupted` callback for a job that was **not** `cancelling` means the cluster stopped the pod; it is not final (see [Interrupted by the cluster](#running--running-interrupted-by-the-cluster-b16))

`Cancelling` jobs keep counting toward the queue limit until they end, because the work may still be running.

A pod killed hard after committing but before reporting now ends `Completed`: the poller sees the committed destination.

---

## Job Type Checklist

Jobs are tagged with a type in `JobType` (from [`jobs/types.rs`](../jobs/types.rs)):

| Job Type | Flags | Purpose |
|----------|-------|---------|
| `PublishInbox { inbox_id, notify_catalog, notify_lta, warehouse_path, destination, .. }` | publish | Transfer inbox files to `{destination path}/{warehouse_path}`; then notify catalog + LTA |
| `DeleteInbox { inbox_id }` | delete | Remove the inbox directory and clean up |

Queue admission is enforced by a **MongoDB-backed in-flight count** (no semaphore) per job type:

| Queue | Limiter | Env Override |
|-------|---------|--------------|
| Publish | in-flight count of `[queued, running, cancelling]` publish jobs | `CITADEL_QUEUE_PUBLISH_RATE_LIMIT` (default 10) |
| Delete | in-flight count of `[queued, running, cancelling]` delete jobs | `CITADEL_QUEUE_DELETE_RATE_LIMIT` (default 20) |

When the count is at/above the limit the handler returns `429 Too Many Requests` and rolls back the just-inserted JobDB (D8).

---

## Inbox State Coordination

Citadel does **not** own inbox state. It coordinates through the Barbican API.

### Where Citadel Transitions Inbox State

Citadel calls `InboxTransitioner` methods ([`integrations/barbican.rs`](../integrations/barbican.rs)), each mapping to `POST /api/v1/inbox/{id}/{create|publish|delete}/{start|progress|complete|failure}` on Barbican. See [Barbican Integration](barbican-integration.md#barbican-api-client) for the full table.

| Caller | `InboxTransitioner` call(s) | Inbox state (Barbican) |
|--------|-----------------------------|------------------------|
| `create_inbox` | `create_start`, then `create_complete` after mkdir; `create_failure` on mkdir/`create_complete` failure | `Active` → `Creating` → `Ready` (or `Failed`) |
| `publish_inbox` (via `job_start.rs`) | `publish_start`; `publish_failure` if submission fails or the start failed ambiguously | `Ready` → `Publishing` (or `Failed`) |
| `delete_inbox` (via `job_start.rs`) | `delete_start`; `delete_failure` if submission fails or the start failed ambiguously | `Ready`/`Failed` → `Deleting` (or `Failed`) |
| `job_progress` | `publish_progress` / `delete_progress` | unchanged |
| `job_callback` | `publish_complete`/`publish_failure`, `delete_complete`/`delete_failure` | `Published` / `Deleted` / `Failed` |

### Where Citadel Reads Inbox State

- `create_inbox` / `publish_inbox` / `delete_inbox` read inbox metadata directly from the shared MongoDB `inboxes` collection and validate preconditions (e.g., `inbox_path` presence) before acting.

### Shared Inbox Statuses (from `common`)

The `common` crate defines the inbox status set used by both services:

```rust
pub enum InboxStatus {
    Active, Creating, Ready, Publishing, Published, Failed, Deleting, Deleted,
}
```

The authoritative transition rules are documented in [Barbican's State Machine](../../barbican/src/docs/state-machine.md). Citadel's responsibility is to request transitions through the API and honor the responses: `404`/`409`/`422` fail the operation immediately and are returned to Citadel's caller unchanged.

---

## Failure Handling

### Transfer Failures (within a Running publish job)

The transfer engine distinguishes *failure modes* that map to job outcomes:

| Mode | Trigger | Job outcome | Warehouse state | Inbox state |
|------|---------|-------------|-----------------|-------------|
| Sub-threshold errors | fewer than `max_errors_before_fail` errors (e.g. one broken symlink, threshold 5) | `Failed` (all errors reported) | nothing committed | untouched |
| Threshold failure | Nth error collected (cancellation token fires) | `Failed` | rolled back (no partial data) | untouched |
| Structural failure | loop / depth / count / path-length limit | `Failed` | rolled back | untouched |
| Pre-transfer failure | integrity scan, disk space, warehouse validation, lock | `Failed` (nothing copied) | empty | untouched |

**Cancellation mechanism**: a single `CancellationToken` shared by the
producer and all copy workers; any threshold-reaching error cancels it and
all in-flight work exits gracefully. `Cancelled` is never reported as a
failure cause — only the underlying errors are.

### Job Submission Failures (compensation)

[`handlers/compensate.rs`](../handlers/compensate.rs) undoes a `*/start` transition when the operation cannot proceed:

- **Publish / delete**: if `executor.submit()` fails, Citadel calls Barbican `publish_failure` / `delete_failure` with `executor_error` (inbox → `Failed`) **and** sets the job document to `failed` with an error entry, so it no longer counts toward the in-flight quota. The same happens with `barbican_error` when `*_start` fails ambiguously (it may have committed).
- **Create**: if the directory cannot be created (`storage_error`), `create_complete` fails, or `create_start` fails ambiguously (`barbican_error`), Citadel calls `create_failure` (inbox → `Failed`). The directory is kept; creation is idempotent, so a retry reuses it.
- Compensation is **best-effort**: its own failures are logged, never raised, and the handler returns the original error.
- It never runs once the job may be running: after a successful `submit`, a failure to record the executor info is only logged (the callback and the job-status poller reconcile the job).

### Barbican Coordination Failures

- Every `InboxTransitioner` call retries **retryable** failures (transport, timeout, 429, 5xx) with exponential backoff up to `CITADEL_BARBICAN_API_RETRY_MAX` retries (default 2), backoff doubling from `CITADEL_BARBICAN_API_RETRY_BACKOFF_MS`, capped at 30 s
- A **rejection** (404, 409, 422, other 4xx) fails immediately (no retry, not counted toward the breaker)
- After `RETRY_MAX` consecutive failed calls the client's circuit breaker opens and calls fail fast with `503 service_unavailable` for 30 s (see [Barbican Integration](barbican-integration.md#circuit-breaker))
- The `jobs` record is inserted before the Barbican `publish_start`/`delete_start` call. If that call is **definitely rejected** (404/409/422, or never sent), the job row is deleted (`rollback_job`, the same path as a quota rejection) and the error returned: the inbox never left its state, so no `*_failure` is sent. If it fails **ambiguously**, the job is kept, marked `failed`, and `*_failure` is sent. Both paths are tested in `citadel/tests/compensation.rs`

### Callback Handling

- Timestamp must be less than 300 s old and no more than 60 s in the future; `citadel-job` mints a fresh timestamp + nonce for every send attempt, so job duration does not matter
- Nonces must be unique; duplicates are rejected as `CallbackNonceReused`
- These checks apply to the `citadel-job` worker (no `Authorization` header). A caller with a Citadel `admin` JWT skips them (D11; see [Job Route Security](authentication.md#job-route-security))
- Callbacks for already-terminal jobs are acknowledged but ignored
- Unknown callback `status` values are rejected

### Retry & Timeout Policy

| Item | Policy | Env |
|------|--------|-----|
| Barbican API | Exponential backoff, max 2 retries (5 s per attempt), for transport/429/5xx only; 4xx fails immediately; circuit breaker (30 s cooldown) | `CITADEL_BARBICAN_API_RETRY_MAX`, `_RETRY_BACKOFF_MS`, `_TIMEOUT_SECS` |
| Catalog notify | Up to 3 attempts with exponential backoff; catalog-before-LTA ordering | `CITADEL_CATALOG_NOTIFY_RETRY_MAX`, `_RETRY_BACKOFF_MS` |
| LTA notify | Up to 3 attempts with exponential backoff; only after catalog succeeds | `CITADEL_LTA_NOTIFY_RETRY_MAX`, `_RETRY_BACKOFF_MS` |
| Job max duration | Enforced by the job-status poller every `CITADEL_JOB_STATUS_POLL_INTERVAL_SECS` (default 30 s): executor cancel + `TimedOut` (default 24 h) | `CITADEL_JOB_MAX_DURATION_SECS` |

---

## Terminal States

Once a job reaches `Completed`, `Failed`, `Cancelled`, or `TimedOut`, it is terminal:

- Callbacks for terminal jobs are still acknowledged (idempotent) but ignored for state changes
- `POST /job/{id}/cancel` rejects terminal jobs with `409`
- No automatic re-queue of failed jobs: failed jobs require operator intervention to re-submit

> **Planned**: `Failed` and `TimedOut` jobs will be flagged in metrics for alerting (`citadel_jobs_total{status="failed"}` etc.).

---

*See also:*
- [API Reference](api-reference.md) - Endpoint documentation
- [Architecture](architecture.md) - System design
- [Barbican State Machine](../../barbican/src/docs/state-machine.md) - Inbox lifecycle (authoritative)
- [Barbican Integration](barbican-integration.md) - Coordination details
