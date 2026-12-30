# Design Goals, Requirements and Decisions

The design document of the data-warehouse ingestion system (Barbican, Citadel,
`citadel-job`, and the shared `common` crate): its goals, its major
requirements and how they are met, and every design decision with its reasons
([section 8](#8-design-decisions)). How the code behaves in detail is described
in the crate documentation linked at the end.

Status legend: **Met**, **Partial**, **Not implemented**.

---

## 1. Purpose and Scope

Users deliver data into a protected data warehouse in three steps:

1. **Create an inbox**: a temporary directory where the user uploads files,
   tied to a path in one of the warehouse's named destinations.
2. **Upload** files into the inbox, out of band (directly on the shared
   filesystem; not through these services).
3. **Publish**: the system moves the inbox's contents into the protected
   warehouse, verifies them, records the result, and tells downstream
   systems (file catalog, Long Term Archive). Or **delete** the inbox
   instead.

The system owns steps 1 and 3, the bookkeeping, and the protected area. It
does not own the upload mechanism, the file catalog, or the archive.

## 2. Components and Responsibilities

| Component | Responsibility | Talks to |
|-----------|----------------|----------|
| **Barbican** | User-facing API; owns inbox **metadata** and the inbox state machine | Users (JWT), Citadel, MongoDB |
| **Citadel** | Backend; owns the **protected area**, inbox directories and **jobs**; starts and settles every operation | Barbican (internal routes), Kubernetes, MongoDB, catalog/LTA |
| **`citadel-job`** | One-shot worker (a Kubernetes Job per operation) that performs a publish transfer or a delete | Citadel (callback, progress; the progress response carries the bail-out decision), shared storage. No database access |
| **`common`** | Shared models, Barbican↔Citadel wire types, auth, config and infrastructure helpers | — |
| **`e2e`** | Test-only crate running both services together | — |

Boundaries:

- Barbican and Citadel do not depend on each other's code; they share only
  `common` (models and wire types) and talk over HTTP.
- Barbican stores inbox state; **Citadel decides when an operation starts**
  and reports every outcome back to Barbican.
- Users never call Citadel; job pods never call Barbican.

## 3. Design Goals

| # | Goal | What it means in practice |
|---|------|---------------------------|
| G1 | **Published data is exactly what was checked** | Only files the scan approved are copied, every copy is checksum-verified, and data appears at the destination only through an atomic commit |
| G2 | **Every operation ends in a final, recorded state** | No inbox or job stays `creating`/`publishing`/`deleting`/`queued`/`cancelling` forever; missed callbacks and crashes are settled automatically |
| G3 | **Safe under concurrency and retries** | Writes never undo each other; repeated or concurrent requests cannot start an operation twice; retries are only made where they are safe |
| G4 | **Secure by default, fail closed** | Production mode unless testing mode is explicitly selected; least-privilege roles; missing secrets or bad configuration stop startup |
| G5 | **Recover without a user** | Cluster interruptions (node drains, evictions) are rerun automatically; transient outages are retried or settled by the poller |
| G6 | **Fail early and clearly** | Invalid configuration is a startup error naming the variable; API errors are structured JSON with a clear cause |
| G7 | **Operable** | Health and readiness endpoints, Prometheus metrics, audit events for security incidents, documented timeouts and limits |
| G8 | **Maintainable** | One definition of every cross-service type, one path for each kind of state change, documentation treated as part of the code, end-to-end tests |

## 4. Requirements

### 4.1 Functional

| ID | Requirement | How it is met | Status |
|----|-------------|---------------|--------|
| F1 | Create an inbox for a warehouse path in a destination; one inbox per path and destination | `POST /api/v1/inbox` (optional `destination`, default `BARBICAN_DEFAULT_DESTINATION`); path validated and stored in a canonical form; duplicates and conflicting nested paths are rejected (`400`/`409`; DD-27) | Met |
| F2 | Inbox directories are created by Citadel (and belong to the user while open, F11) | Citadel's create runs `create/start` → directory → `create/complete`; failures compensate to `failed` | Met |
| F3 | Publish moves an inbox's files into `{destination path}/{warehouse_path}` | Barbican → Citadel trigger; Citadel starts the job and returns `202` with the job id; the transfer runs asynchronously | Met |
| F4 | Progress of a running publish is visible | Worker reports progress; Citadel stores it on the job and forwards it to the inbox | Met |
| F5 | Delete an inbox (`ready` or `failed`, including one whose create failed) | Delete job removes `{inbox base}/{id}`; a missing directory counts as deleted | Met |
| F6 | A published inbox is final | `delete/start` accepts only `ready`/`failed`; `published` cannot be deleted through the API (intentional) | Met |
| F7 | Operators can cancel a running job | `POST /api/v1/job/{id}/cancel` (admin) is a request; the job reports the outcome; the poller finishes unreported cancels | Met |
| F8 | Operators can inspect jobs | `GET /api/v1/job/{id}`, `GET /api/v1/jobs` (status, progress, errors, result) | Met |
| F9 | Downstream systems learn about published data | Catalog then LTA notification after a successful publish (interfaces and call path exist; only no-op notifiers are wired in) | Partial |
| F10 | Inbox lifetime: an inbox expires after its requested lifetime | `lifetime` is accepted and stored, but nothing acts on it | Not implemented |
| F11 | An inbox belongs to a single user | Owner (`preferred_username` + POSIX uid/gid from the token) recorded at create; only the owner and `admin` can see, publish or delete it (others get `404`). The inbox directory is owned by the user while open (setuid helper `citadel-mkinbox`) and taken over by the service account before a publish or delete | Met |

### 4.2 Data Integrity (G1)

| ID | Requirement | How it is met |
|----|-------------|---------------|
| D1 | No partial data at the destination | Atomic transfer: copy into `{leaf}.citadel-transfer-*`, verify, then a single `rename`; failures remove the temp directory. Required with the Kubernetes executor |
| D2 | Every file is verified | SHA-512 of the bytes read is compared with the on-disk copy |
| D3 | Only the file the scan approved is copied | Before the scan the job takes ownership of the whole inbox, so the user can no longer change it; the scan records each file's `(device, inode)`; the copy opens with `O_NOFOLLOW` and checks the opened descriptor; any swap fails the whole transfer |
| D4 | Data never leaves the protected area or the inbox | Warehouse paths: plain segments only (no `.`/`..`, no `.citadel-`), containment checked against the job's destination path; a job mounts only the inbox, its own destination and read-only link sources; symlinks resolved and checked; a symlink out of the inbox is followed only into an operator-listed root, never into the inbox base, `/etc/citadel`, `/run/citadel` or a path containing `.citadel-` (no roots: all refused; a destination is readable only when listed) |
| D5 | Existing warehouse data is never overwritten | A non-empty destination is refused at commit |
| D6 | A published transfer is never reported as failed | Cleanup after the commit cannot fail the transfer; leftovers are reported (`inbox_cleanup_incomplete`) |
| D7 | Recorded results match reality | The callback is the primary source; when it is missed, the poller decides from the executor state and the shared storage (destination committed / inbox gone) |

### 4.3 Reliability and Recovery (G2, G5)

| ID | Requirement | How it is met |
|----|-------------|---------------|
| R1 | Starting an operation is all-or-nothing from the user's view | Citadel alone moves an inbox into `creating`/`publishing`/`deleting` (`*/start`, idempotent per job id); definite rejections roll back the job, ambiguous failures compensate |
| R2 | A start survives a client disconnect | Start sequences run in a detached task |
| R3 | Missed callbacks are settled | Poller: executor `Succeeded`/`Failed`/`NotFound` plus storage evidence, through the same finishing path as the callback |
| R4 | Nothing waits forever | Stale `queued` jobs (5 min) are cancelled; `cancelling` jobs are finished after a grace period; jobs past the maximum duration time out |
| R5 | Barbican eventually reflects every outcome | Each finished job is re-sent to Barbican until it is accepted or no longer needed (`barbican_synced_at`) |
| R6 | Failed runs are final; cluster interruptions are rerun | Kubernetes `backoffLimit: 0` plus `podFailurePolicy` (rerun only on `DisruptionTarget`), at most 3 interruptions per job |
| R7 | Every run is safe to repeat | Stale temp directories removed; a commit marker lets a rerun finish an interrupted cleanup; delete treats a missing inbox as done |
| R8 | Waits fit inside each other | Citadel→Barbican call (≤ 18 s) < Citadel request timeout (25 s) < Barbican trigger deadline (30 s) < Barbican request timeout (45 s); checked at startup where possible |
| R9 | An unhealthy peer is not hammered | Citadel's Barbican client retries only retryable failures, opens a circuit breaker after 5 failed calls, and probes with a single call after 30 s |
| R10 | Identity-provider outages degrade gracefully | JWKS refresh with timeouts and backoff; last good keys used for up to 24 h; service tokens refreshed early without blocking callers |

### 4.4 Consistency and Concurrency (G3)

| ID | Requirement | How it is met |
|----|-------------|---------------|
| C1 | Concurrent writers never undo each other | Inbox and job writes are version-checked or guarded by the states they may leave; no whole-document replaces |
| C2 | One operation per inbox at a time | Inbox state machine plus `current_job_id`; a second publish gets `409` |
| C3 | Load is bounded | Per-type in-flight job limits (`429` when full) |
| C4 | A replayed callback has no effect | Timestamp window plus a nonce claimed atomically (unique index, TTL expiry tied to the timestamp) |
| C5 | Requests that are not safe to retry are not retried | Barbican retries a trigger only when nothing was sent; after a timeout the outcome is unknown and the user gets a `502` |

### 4.5 Security (G4)

| ID | Requirement | How it is met |
|----|-------------|---------------|
| S1 | All API calls are authenticated | Keycloak JWTs (RS256/384/512, ES256/384, EdDSA), checked for signature, `exp`, `nbf`, issuer and audience (string or list) |
| S2 | Least privilege | User roles `read`/`write`/`admin`; Barbican's internal routes require the dedicated `citadel` role (or `admin`); job routes require an `admin` JWT or the worker credentials |
| S3 | Workers have no user identity, but every report is authenticated | Each job signs its requests with its own key, derived from a master secret that never leaves Citadel (required; startup fails without it), so a job can only report for itself; plus fresh timestamp + single-use nonce inside the signed body |
| S4 | Secure by default | Production mode unless `CI_TESTING` is set; production requires the Keycloak URL and client credentials |
| S5 | Unusable or unexpected input fails closed | Unknown algorithms, empty values and malformed URLs stop startup; an empty role list admits `admin` only; unusable signing keys are `503` |
| S6 | Uploaded content cannot reach outside data | D3, D4; the take-over refuses entries owned by other users, hard-linked files, special files and unsafe names; job pods run as the service account with a read-only root filesystem and no capabilities, except a short init container (uid 0, only `CHOWN` + `FOWNER` + `DAC_READ_SEARCH`) that takes the inbox over (owners and modes, by descriptor) |
| S7 | Security incidents are visible | Audit events and metrics for rejected symlinks, swapped sources, loops and limit breaches; take-over refusals logged as security audit events and recorded as the job's error code |
| S8 | Users can only reach their own inboxes | F11; the setuid helper accepts only ids, uid/gid in a configured range and not reserved (`nobody`, `(uid_t)-1`; `common::ids`, also checked by Barbican and the take-over), the inbox base from a root-owned file, and only the service account as caller |

### 4.6 Operability (G6, G7)

| ID | Requirement | How it is met |
|----|-------------|---------------|
| O1 | Configuration errors are caught at startup | Every setting is parsed strictly; cross-setting rules (timeouts, storage, executor) are checked; the message names the variable |
| O2 | Errors are clear and uniform | JSON `{error, message}` everywhere, shared type; handler panics become `500` JSON |
| O3 | Health is observable | `/health` (liveness), `/ready` (MongoDB), Prometheus metrics (requests, jobs, breaker, JWKS, transfers) |
| O4 | The run mode is visible | Each service logs production or testing mode at startup |
| O5 | Problems needing a person are recorded | Job error entries (e.g. `inbox_cleanup_incomplete`, `too_many_interruptions`) and inbox error codes |

### 4.7 Maintainability (G8)

| ID | Requirement | How it is met |
|----|-------------|---------------|
| M1 | Cross-service contracts cannot drift | All Barbican↔Citadel bodies defined once in `common::api`, with contract tests |
| M2 | One path per kind of change | E.g. all terminal job outcomes go through `jobs::finish::finish_job`; both executors build paths with one function |
| M3 | Behaviour is tested at every level | Unit tests, MongoDB integration tests (`integration-tests` feature), end-to-end tests of both services together |
| M4 | Documentation is part of the change | Each crate's `src/docs`; design decisions recorded in one place, [section 8](#8-design-decisions) |

## 5. Deployment Requirements

| Area | Requirement |
|------|-------------|
| Kubernetes | Version **≥ 1.33** (the API version that `k8s-openapi` targets, see the workspace `Cargo.toml`) |
| Storage | Inbox and protected areas on shared storage whose clients may chown (CephFS; **not** NFS with `root_squash`), **ReadWriteMany**, described by the volume catalog in `CITADEL_KUBE_JOB_VOLUMES_FILE` (`hostPath` with `type: Directory`, `nfs`, `persistentVolumeClaim` in the job namespace, `cephfs` or `csi`), with the inbox (at `CITADEL_INBOX_BASE_PATH`, absolute), the destinations and the link sources as places on it; the Citadel pod mounts every catalog volume at its mount path. Optional read-only `link_sources` are the only places external symlinks may point to and must hold only content every inbox owner may publish; their volume sources must not overlap inbox or destination storage (not checked) |
| Job pods | `CITADEL_KUBE_CALLBACK_BASE_URL` (how pods reach Citadel); Citadel's service account may `create`, `patch` and `delete` `secrets` in the job namespace (one Secret per job holding its key); `CITADEL_INBOX_ATOMIC_TRANSFER=true`; the job namespace must admit the take-ownership init container (uid 0, `CHOWN` + `FOWNER` + `DAC_READ_SEARCH`) |
| Citadel pod | Runs as the service uid/gid (`CITADEL_SERVICE_UID`/`_GID`), `allowPrivilegeEscalation: true`, capabilities `drop: ALL`, `add: CHOWN` (for the setuid helper); image built with `citadel-mkinbox` mode `4755`; ConfigMap at `/etc/citadel/mkinbox.conf` with `inbox_base` = `CITADEL_INBOX_BASE_PATH`; inbox base owned by the service uid, mode `0711` |
| Keycloak | User tokens carry `preferred_username` and the numeric uid/gid (LDAP mappers, claims `uidNumber`/`gidNumber` by default), **read-only for users** (read-only LDAP federation: ownership is matched on the username); audience mappers so each service's token contains the peer's client ID; Barbican's service account has Citadel's `write` role; Citadel's service account has Barbican's `citadel` role (and nothing else should); Citadel's client roles only for Barbican's service account (`write`) and operators: Citadel has no per-user authorization |
| Secrets | Client secrets from the environment (Kubernetes `secretKeyRef`); callback (master) secret file required, for Citadel only |
| MongoDB | Shared database; both services use the same inbox collection name |
| Mode | `CI_TESTING` **unset** in every deployment |

## 6. Out of Scope

- A root-level adversary on the storage or Kubernetes hosts.
- The upload mechanism and its access control.
- Writes during a publish through a file descriptor the uploader opened
  **before** the take-over and still holds. The published copy of such a
  file can be torn while its checksum verifies (accepted risk; see
  [DD-25](#dd-25-take-ownership-of-the-inbox-before-working-on-it), which also
  describes a candidate mitigation).
- NFS with `root_squash` (clients cannot chown).
- Filesystem snapshots.

## 7. Known Gaps

| Gap | Effect |
|-----|--------|
| F9: catalog/LTA notifiers are no-ops | Published data is not announced downstream. The payloads will also need the inbox's destination |
| F10: inbox lifetime not enforced | Abandoned inboxes are never cleaned up |
| Hard links inside one inbox | A publish refuses any file with more than one link, including links between two files of the same inbox (users must upload copies) |
| Setuid helper on Citadel | Citadel needs `allowPrivilegeEscalation: true`; a privileged sidecar ([DD-26](#dd-26-a-setuid-helper-gives-new-inboxes-to-their-users), option 4) would remove that |
| Cleanup leftovers of a published inbox | Recorded on the job (`inbox_cleanup_incomplete`) but must be removed by an operator |
| Per-destination access | Any user may publish to any destination (DD-23) |
| Mock executor | Development only: no reruns, no real isolation |

## 8. Design Decisions

The one place where design decisions are recorded: what was chosen, why, what
was rejected, and what the choice does not cover. The crate documentation
describes how the code behaves and links here for the reasons.

Decisions are numbered `DD-n`; code comments and crate docs cite these
numbers, so do not renumber them. When a design changes, update its entry (and
the requirement it supports) in the same change.

| Area | Decisions |
|------|-----------|
| [Services and inbox state](#81-services-and-inbox-state) | DD-1 – DD-11 |
| [Jobs](#82-jobs) | DD-12 – DD-17 |
| [Transfer and storage](#83-transfer-and-storage) | DD-18 – DD-23 |
| [Inbox ownership and warehouse paths](#84-inbox-ownership-and-warehouse-paths) | DD-24 – DD-27 |
| [Authentication and configuration](#85-authentication-and-configuration) | DD-28 – DD-36 |
| [Shared code, operations and build](#86-shared-code-operations-and-build) | DD-37 – DD-39 |

### 8.1 Services and Inbox State

#### DD-1: Barbican owns inbox metadata, Citadel owns the files

**Decision**: Both services use one MongoDB inbox collection, but only
Barbican writes it. Citadel reads it directly and requests every state change
through Barbican's API. Citadel owns the directories, the protected area and
the `jobs` and `callback_nonces` collections.

**Rationale**: one writer gives one source of truth for inbox state (no split
brain), and business rules, locking and logging apply to every change. Sharing
the collection avoids synchronizing two copies; a direct read is cheaper than
an API call.

#### DD-2: State changes are actions with one vocabulary

**Decision**: Inbox state changes through actions
(`{create|publish|delete}/{start|progress|complete|failure}`), never by setting
a status (no `PUT /inbox/{id}/status`).

**Rationale**: an action carries its context (job id, progress, error) and its
rules, so Barbican can refuse an invalid transition; one pattern for all three
operations keeps the API and the handlers uniform.

#### DD-3: No write may undo another

**Decision**: Every inbox transition is conditional on the document's
`version`. Every job write is version-checked or guarded by the states it may
leave; none replaces a whole document. The exceptions only append to `errors`
or set a field no other write touches. The guards are listed in
[Citadel's state machine](citadel/src/docs/state-machine.md#job-writes-and-their-guards).

**Rationale**: optimistic locking needs no distributed locks and turns a race
into a `409`. For jobs the race is real: a fast job's callback can finish the
job before the start sequence has recorded `running`; an unguarded write would
put it back to `running` and drop the result.

#### DD-4: Only Citadel starts an operation

**Decision**: Users call only Barbican, which triggers Citadel. Only Citadel
moves an inbox into `creating`, `publishing` or `deleting`, by calling
Barbican's `*/start` while it handles the trigger. Barbican's user handlers
never write these states.

**Rationale**: users deal with one service, and each state change has one
owner. If Barbican also wrote `publishing`, Citadel's `*/start` would find the
inbox in the wrong state.

**Rejected**: letting `*/start` also accept `publishing`/`deleting` while no
job is recorded. Two places would write one state change; a temporary `429`
would still make a create-style fallback mark the inbox `failed`, which is
permanent for a publish; and the stale `current_job_id` kept by that fallback
would block a later delete.

#### DD-5: Publish and delete wait for the job to start

**Decision**: Barbican answers a publish or delete with Citadel's outcome
(`202` + job id, or its error). Only the *start* is synchronous; the transfer is
not. Create is fire-and-forget: it answers `202` with the inbox `active`. A
trigger is re-sent only when it certainly did not arrive; after a timeout
the outcome is unknown, and the user gets a `502`.

**Rationale**: a full queue (`429`) or a refusal reaches the user and leaves
the inbox unchanged. With fire-and-forget the user would get `202` and the
inbox would then become `failed`, which is permanent for a publish. A trigger
is not idempotent (each one creates a job), so re-sending after a timeout could
start a second job.

**Consequence**: every wait must fit inside the one that carries it (R8); see
[the timeout budget](common/src/docs/service-integration.md#timeout-budget).

**Also decided** (2026-11-25): if Barbican's Citadel client cannot be built at
startup, Barbican still starts. Reads keep working, publish and delete answer
`503`, and the cause is logged as an error. This was preferred over refusing to
start.

**Also decided** (2026-12-30): these `502` and `503` responses carry the same
generic message and log reference as every other `5xx`; the specific cause is
only in the log. Accepted limit: the response does not tell the user that a
timed-out operation may have started, so after any `502` the user must check the
inbox status before retrying.

#### DD-6: Start sequences survive a client disconnect

**Decision**: Barbican's trigger call, and Citadel's work from the job insert
(or `create/start`) onwards, run in a spawned task that the handler awaits.

**Rationale**: when a client disconnects, hyper drops the handler's future and
cancels it at its current `.await`. Stopping between `*/start` and
`executor.submit` would leave the inbox `publishing` with a job that never
runs. Dropping a `JoinHandle` does not cancel its task.

#### DD-7: `*/start` is idempotent per job

**Decision**: Repeating `*/start` with the same `job_id` answers `200` without
a write; another job gets `409`.

**Rationale**: Citadel can safely resend after a timeout without failing a
start that already happened.

#### DD-8: One definition of every wire type

**Decision**: Every JSON body sent between Barbican and Citadel, including
errors, is defined once in `common::api` and used by both sides. Create and
publish progress share one type because they have the same shape. The three
failure types stay separate.

**Rationale**: with one copy per service the two can drift apart, and unit
tests against a stub that returns the shape its own side expects do not notice.
A shared type makes a mismatch a compile error, and contract tests pin the JSON
itself. A merged failure type would make every endpoint accept fields that mean
nothing to it.

#### DD-9: End-to-end tests live in their own crate

**Decision**: The test-only crate `e2e` depends on both services, as
dev-dependencies. Neither service depends on the other, not even for tests.

**Rationale**: such tests need both services in one binary; putting them in one
service would couple the two builds. The crate has no code to unit-test, so it
is an exception to the `src/tests/` convention.

#### DD-10: Compensate a started operation, never a submitted one

**Decision**: If an operation fails after its `*/start`, Citadel sends the
matching `*/failure`, marks the job `failed`, and returns the original error.
If `*/start` was definitely rejected (404/409/422, or never sent), it only
removes the job row. If the outcome is ambiguous, it keeps the job and
compensates. It never compensates after a successful `executor.submit`.

**Rationale**: without compensation the inbox stays in progress and the job
holds a queue slot forever. Deleting the job after an ambiguous failure could
leave the inbox `publishing` under a job that no longer exists. Compensating a
submitted job would report a running transfer as failed.

#### DD-11: Bounded retries and a circuit breaker towards Barbican

**Decision**: Citadel retries only transport errors, timeouts, `429` and `5xx`,
a limited number of times. Other `4xx` fail at once and do not count towards
the breaker. The breaker opens after a number of consecutive failed calls and
then lets a single test call through after a fixed cooldown. Its threshold is
separate from the retry count.

**Rationale**: unlimited retries on a refused transition would hang jobs. A
`4xx` (a double-clicked publish, a stale progress report) says nothing about
Barbican's health; counting it could open the breaker, and final transitions
and compensation would be lost while it is open. One test call keeps a
recovering Barbican from being hit by every caller at once.

### 8.2 Jobs

#### DD-12: Transfers are jobs behind a pluggable executor

**Decision**: Publish and delete run as jobs through a `JobExecutor`:
Kubernetes in production, local processes (mock) for development and tests.
Admission is a count of in-flight jobs per type in MongoDB, not a semaphore.

**Rationale**: long file operations must not block HTTP requests, and the same
service must run in a cluster and on a laptop. A count in MongoDB holds across
restarts and replicas.

#### DD-13: Citadel is a job's only coordination channel

**Decision**: Job pods have no database access and never call Barbican. A job
reports progress to Citadel, which forwards it. For a publish, Citadel
re-reads the inbox on each report and answers `stop: true` **only** when the
inbox exists and is no longer `publishing`. A missing inbox or a read error
only logs a warning.

**Rationale**: job pods process untrusted content. With a MongoDB credential, a
compromised pod could write `jobs` and `callback_nonces` and settle any job. A
missing inbox is far more likely a configuration mistake than a deletion
(Barbican does not delete a `publishing` inbox), so stopping on it would turn a
misconfiguration into failed publishes.

**Rejected**: a read-only MongoDB user for job pods. It still puts a database
credential into the pods and adds a second user to manage.

**Trade-off**: if the inbox really is gone, the transfer runs to the end and
its completion is refused by Barbican. A job that cannot reach Citadel keeps
transferring.

#### DD-14: Job pods use Citadel's paths

**Decision**: Job pods mount the storage at the same paths as Citadel. The job
document stores the inbox's `destination` and `warehouse_path` when it is
created, and one function builds the paths for both executors.

**Rationale**: no path translation. Catalog and LTA are told `warehouse_path`,
so the data must be exactly there. The stored values cannot change between job
creation and submission. Paths are checked early (Barbican create, Citadel
publish), so a bad one is a `400` instead of a `failed` inbox.

**Rejected**: a fixed `/data` layout inside the pod (needs translation for
every path); default volumes (a wrong guess shows only as a pod stuck
`Pending`).

#### DD-15: A cancel is a request; the job reports the outcome

**Decision**: Cancelling sets the job to `cancelling`, asks the executor to
stop it, and returns `202`. The job reports what happened; if it had already
committed, `completed` wins. The poller finishes cancels that are never
reported, but not while stopping the job keeps failing. A `queued` job older
than 300 s can be cancelled, and the poller does so by itself.

**Rationale**: marking the job `cancelled` at once would be wrong while the
work may still run or commit. Barbican must learn the outcome, or the inbox
stays in progress. Without background propagation, deleting the Kubernetes Job
would orphan its pod.

A stale `queued` job means the start sequence never finished; without this rule
it would hold a queue slot until the maximum duration. The executor's status is
not used to repair such a job to `running`: it may never have been submitted,
and a missing Job proves nothing. The threshold is a constant because it only
has to exceed the start sequence (about 18 s plus the submit).

#### DD-16: Missed callbacks are settled from evidence

**Decision**: When a job ends without a callback, the poller uses the
executor's state (`Succeeded`, `Failed`, `NotFound`). For `NotFound` it checks
the shared storage: the destination was committed, or the deleted inbox is
gone. Every final outcome, from the callback or the poller, goes through
`jobs::finish::finish_job`. Jobs Barbican has fully accepted are marked
`barbican_synced_at`.

**Rationale**: a finished job without a callback is not necessarily failed; its
data may be committed. A missing Job proves neither, so the storage decides.
One path means a recovered success reaches the catalog, LTA and Barbican like a
reported one. Without the marker, the self-heal step would re-read every
finished job on every tick.

**Why the evidence is reliable**: `citadel-job` exits 0 only after success, and
with the atomic transfer the destination appears only at the commit, at a path
unique to the inbox.

#### DD-17: Failed runs are final; interrupted runs are repeated

**Decision**: Kubernetes Jobs use `backoffLimit: 0` and a `podFailurePolicy`
that replaces only pods the cluster stopped (`DisruptionTarget`). A stopped job
reports `interrupted`, which is not final; the fourth interruption fails the
job. Every run is safe to repeat: stale temporary directories are removed, a
commit marker lets a rerun finish an interrupted cleanup, a delete treats a
missing inbox as done, and the take-over accepts entries it already owns.

**Rationale**: with retries, a pod that already reported `failed` would run
again and repeat an operation Barbican considers failed. Without any, every
node drain would become a failed publish that needs a user.

**Rejected**: Citadel submitting a new Job per attempt (attempt numbers on
callbacks and a Job name per attempt, for the same rerun-safety work); retrying
every failure (repeats real failures); a commit point in MongoDB (a file next to
the destination needs no extra protocol).

**Limits**: needs Kubernetes ≥ 1.26 and the atomic transfer. The mock executor
does not rerun. A pod stopped without `DisruptionTarget` (a plain
`kubectl delete pod`) fails the job.

### 8.3 Transfer and Storage

#### DD-18: Copy, verify, commit, then delete

**Decision**: Every file is copied and its on-disk copy is checked against the
SHA-512 of the bytes read, all into a temporary directory next to the
destination. One `rename` publishes everything. Sources are deleted only after
that commit, and a cleanup failure never fails the transfer. Any error fails
the publish; the error threshold only lets a run report more errors at once. A
non-empty destination is refused.

**Rationale**: no early deletion can lose data, readers never see a partial
dataset, and a dataset is never published with files silently missing. Reading
the copy back detects write-side corruption. A published transfer reported as
failed would let its inbox be deleted and leave the published data orphaned.

**Details chosen with it**:

- Files are written directly to their name inside the temporary directory, with
  no per-file temporary name, so two workers cannot collide on one.
- Parallelism × chunk size bounds the memory of a job; both are settings, so
  throughput can be tuned without risking the memory limit.
- Published files are `0644` and directories `0755` whatever the image's umask:
  warehouse data is world-readable and writable only by the service account.

#### DD-19: Recursive transfer that treats inboxes as untrusted

**Decision**: The tree is walked with loop detection on the active chain of
`(device, inode)`, hop-by-hop symlink resolution, two independent checks for
external targets (canonical prefix and device), and limits on depth, counts and
path length. A read-only scan runs before any copy. Limits are strict by
default. Linux only.

**Rationale**: symlinks are the main attack vector (loops, exfiltration, farms,
races).

- *Hop by hop, not one `canonicalize()`*: each hop can be validated and
  counted, and a cycle is told apart from a chain that is merely long.
- *Active chain, not every directory seen*: two sibling links to one directory
  are not a loop.
- *Scan first*: it costs a second pass over the tree, but fails before anything
  is written and gives a size estimate for the space check.
- *Producer in the transfer task, not spawned*: it borrows local state; the
  bounded channel still gives backpressure.

**Not covered**: a bind mount of the same filesystem looks like an ordinary
directory. Detecting it needs mount-table inspection, which is out of scope for
a controlled environment.

#### DD-20: Copy only the file the scan approved

**Decision**: The scan records the `(device, inode)` of every file it approves.
The copy opens regular entries with `O_NOFOLLOW` and checks the opened
descriptor. A mismatch fails the whole transfer at once.

**Rationale**: users write directly on the filesystem, so a path may lead to
another file by the time it is copied. The take-over (DD-25) prevents this
beforehand; this is the second line. Checking the descriptor also covers a
directory swapped along the path, which `O_NOFOLLOW` alone does not.

**Rejected**: blocking writes at the upload layer; freezing the tree by mode
only (owners can undo it); moving the inbox (open NFS handles survive a rename);
snapshots (possible on Ceph, not on NFS, and much more work); mounting only this
inbox (approved external links may point elsewhere); `flock` (advisory) and
`inotify` (monitoring only).

**Not covered**: hard links made before the scan when the take-over is off, and
in-place changes through a descriptor opened before the take-over (see DD-25).

#### DD-21: A byte budget per publish

**Decision**: One publish may write at most the smaller of a global cap
(required in production) and the inbox's declared size plus a tolerance. The
budget is checked after the scan and again on the bytes actually written.

**Rationale**: a file-count limit does not bound bytes; one inbox could fill
the warehouse and fail every other publish. The scan's total is not a safe
limit: it counts a directory reached through several symlinks once, uses the
apparent size of files, misses growth during the copy, and can be disabled. The
cap is the real protection; the declared size is user-controlled and catches
accidents.

**Rejected**: declared size only (a user can declare anything); cap only (the
declared size would mean nothing); refusing sparse files (legitimate formats
use them); a scan that mirrors the copy's symlink rules (duplicates logic and
still misses growth).

**Not covered**: the disk-space check uses the scan's total, so a copy can
still hit `ENOSPC`; choose a cap well below the free space. The budget is per
publish, not per user.

#### DD-22: External symlinks only into allowed roots

**Decision**: A symlink out of the inbox is followed only if its canonical
target is under an operator-listed root, and never into the inbox base,
Citadel's own paths, or a path containing `.citadel-`. With no roots, all are
refused. There is **no owner check**. With Kubernetes the roots are the
`link_sources` of the job volumes file; setting the roots variable as well is an
error (one source of truth).

**Rationale**: following any link would publish whatever the job pod can read:
other inboxes, other warehouse data, the job's key. Users do need links into
unmanaged areas of the shared filesystem, so roots are allowed instead of
refusing external links altogether.

**Rejected**: refusing all external symlinks (users need them); a conservative
POSIX check that the inbox owner could read the target (not adopted: operators
list only roots whose content every inbox owner may publish); a plain list of
`hostPath` roots (cannot express NFS or CSI).

#### DD-23: Named destinations and a volume catalog

**Decision**: The warehouse is split into named destinations; each inbox names
one, and Barbican stores the resolved name. For Kubernetes, one JSON file
describes a catalog of volumes (in Kubernetes' own schema, storage types only)
and the places on them: the inbox, the destinations and the link sources. A job
mounts only the inbox, its own destination (read-write) and the link sources
(read-only).

**Rationale**: several storage areas must be publishable. A destination is
"where publishes land", not "a Kubernetes volume": several places can share one
mount, and one volume can serve different roles for different jobs. Storing the
resolved name means a changed default never moves an inbox. Mounting only what
is needed keeps a job out of other destinations. Only storage types are allowed
because a Secret as a link source could be published through a symlink.
`hostPath` must set `type: Directory`, so a node without the filesystem fails
the pod instead of offering an empty directory.

**Rejected**: the first path segment choosing the destination (paths would
encode the storage layout); one volume per destination, or PVC names (cannot
express several places on one mount, `hostPath` or NFS); a whole pod template
(could override the security context and the take-over container).

**Accepted risks**:

- Overlap between volume *sources* is not checked, only paths. A link source
  whose storage contains the inbox base or a destination exposes that data.
- Read-only mounts are not recursive (Citadel does not set
  `recursiveReadOnly`).
- Destination names must match between the services; a name only Barbican knows
  fails the inbox at create.
- Any user may publish to any destination. Entries are objects, so allowed
  groups can be added later without a format change.

### 8.4 Inbox Ownership and Warehouse Paths

#### DD-24: An inbox belongs to the user who created it

**Decision** (F11): The owner (username, uid, gid) comes from the creating
token, never from the request body. Only the owner and `admin` can see, publish
or delete an inbox; anyone else gets `404`. A token without a valid identity
cannot create one.

**Rationale**:

- *Username, not `sub`*: the owner must map to a POSIX account on the storage.
- *Ids from the token*: no LDAP or NSS lookup in the services.
- *`404`, not `403`*: does not confirm that another user's inbox exists.
- *One loader for every per-inbox handler*: a new handler cannot forget the
  check.
- *Allowed id range*: a badly mapped token cannot make root or a system account
  the owner of a directory.

**Not covered**: there is no transfer or sharing of an inbox. `admin` acts on
any inbox, for operator repair.

#### DD-25: Take ownership of the inbox before working on it

**Decision** (F11): While open, the inbox directory belongs to its user. Before
a publish or delete, an init container (uid 0 with only `CHOWN`, `FOWNER` and
`DAC_READ_SEARCH`) gives the whole tree to the service account. It works by
file descriptor, top-down, and freezes each directory (owner and mode `0700`)
before listing it. The main container stays unprivileged and continues only
with a successful report. A publish refuses entries with a foreign owner,
several hard links, a special type or an unsafe name; a delete leaves them alone
and unlinks them. Details:
[Inbox Take-Over](citadel/src/docs/security-considerations.md#inbox-take-over).

**Rationale**:

- *Closes in-place changes*: afterwards the user owns nothing in the inbox.
- *A separate container*: Kubernetes cannot give a non-root process a
  capability, so the alternatives were running the whole job as root or dropping
  privileges inside one process.
- *Modes as well as owners*: a chown keeps the mode, so a `0777` directory would
  stay writable. The user could then swap a sub-directory for a symlink and
  steer the root container into another inbox.
- *Foreign owners and hard links* are the two ways to make the walk take over
  someone else's file. Unlinking needs only the directory, so a delete can be
  lenient.
- *Verdict in a file, always exit 0*: the main container can report the code
  through the normal callback; a failed init container would only be a failed
  pod.
- *No `fsGroup`*: the kubelet would change the group of the users' files on
  every pod start.

**Rejected**: failing a publish with group- or other-writable directories
(`chmod -R 777` is common, and a delete would stay exposed); mounting only this
inbox with `subPath` (the kubelet creates a missing directory as root, which
breaks reruns, and the main container must remove the directory from its base).

**Accepted risk**: a file the user opened for writing before the take-over
stays writable through that descriptor. The published copy can be torn while
its checksum verifies, because the checksum covers the bytes read. The file
cannot be swapped for another. This cannot be fully prevented on a shared
filesystem: `flock` is advisory, `inotify` only monitors, and read leases work
on local filesystems only.

*Candidate mitigation*: `fstat` the open source before and after the copy and
fail the transfer if size, `mtime` or `ctime` changed. Compare only the file's
own values, never clock time (CephFS clients use their own clocks). Blind
spots: NFS attribute caching, and shared `mmap` writes that update `mtime` only
on write-back.

#### DD-26: A setuid helper gives new inboxes to their users

**Decision** (F11): Citadel runs as an unprivileged service account. It creates
the directory itself and runs `citadel-mkinbox`, a small setuid-root binary that
changes the owner of that one directory. The helper trusts only its root-owned
configuration file, never its caller.

| Option | Advantages | Disadvantages |
|--------|------------|---------------|
| 1. POSIX ACL for the user | No privilege | Needs ACL support; subtle mask rules; the user does not own the directory |
| 2. Create as a job | Citadel fully unprivileged; reuses jobs | Seconds of pod latency; asynchronous create; most code |
| **3. Setuid helper** (chosen) | Small, fast, no new protocol | Citadel needs `allowPrivilegeEscalation: true`; a setuid binary is attack surface |
| 4. Privileged sidecar | Citadel keeps `no_new_privs`; fast | Another process and an IPC protocol to secure |

**Consequence**: the Citadel pod needs the settings in section 5. Job pods run
the same image without privilege escalation, so the setuid bit has no effect
there. Option 4 remains the way to remove `allowPrivilegeEscalation`.

#### DD-27: Warehouse paths are first come, first served

**Decision**: There are no namespaces. Within one destination a new inbox is
refused when another inbox has the same path (ever), is open with a path above
or below it, or is published with a path below it. A path below a *published*
dataset is allowed, for any user. The full table is in
[Create Inbox](barbican/src/docs/api-reference.md#create-inbox).

**Rationale**: a unique string is not enough. Of two nested open inboxes, the
second to publish would either fail at commit or write into the other's tree,
and a user could block a dataset by claiming a path inside it. Adding
directories to published data later (new runs) is an explicit product choice.

**Rejected**: namespaces, per group from a token claim or managed by an admin.

**Not covered**: two concurrent creates of nested paths can both pass, because
a unique index cannot express prefixes. The result stays inside the policy: the
outer one fails at commit, or the inner one lands under a published dataset.

### 8.5 Authentication and Configuration

#### DD-28: Shared auth parsing with a prefix per service

**Decision**: `common::AuthConfig` parses the Keycloak and JWT settings for
both services from variables with the service's prefix. The base URL includes
any path prefix. The default audience is the lowercase prefix. Tests pass a
lookup function instead of changing the environment.

**Rationale**: both services validate tokens identically, two services in one
environment cannot shadow each other's settings, and mistakes fail at startup
naming the variable. Keycloak 17+ has no `/auth` path and older versions do, so
it is not assumed. Changing process-wide variables would race under parallel
tests.

**Consequence**: unprefixed `KEYCLOAK_*` variables are silently ignored.

#### DD-29: Roles are fixed per route, in the router

**Decision**: Each route group states its roles in the router. Handlers do not
check roles, role names are not configurable, and an empty list admits only
`admin`. Setting `{P}_REQUIRED_ROLES` is a startup error.

**Rationale**: a route cannot be added without choosing its roles. One
configurable "any of these roles" list cannot tell read from write, and checks
in handlers can be forgotten or disagree with the router. Nothing needs
configurable names. The variable is refused rather than ignored because whoever
sets it believes it restricts access.

#### DD-30: A dedicated role for Barbican's internal routes

**Decision**: The `*/{start,progress,complete,failure}` routes require the
Barbican client role `citadel` (or `admin`), granted only to Citadel's service
account.

**Rationale**: Keycloak puts `barbican` in `aud` for every user with a Barbican
role, and these routes share the public listener. If any valid token were
enough, a `read` user could fabricate a completed publish.

**Rejected**: a separate cluster-internal listener. It needs a second port and
a network policy, and protects nothing if the network is misconfigured. It can
be added later as defence in depth.

**Trust boundary**: Keycloak role assignment. `admin` can call these routes, for
operator repair.

#### DD-31: Service tokens from client credentials

**Decision**: Both directions between the services use one mechanism: a
Keycloak client-credentials token, cached, refreshed before it expires, and
fetched again once after a `401`. The secret comes from an environment
variable. A static token file is accepted only in testing mode.

**Rationale**: tokens expire while a service runs, so reading one at startup is
not enough. The peer needs no special authentication path. An environment
variable maps directly to a Kubernetes Secret; rotation is a pod restart.

#### DD-32: Job routes accept an admin token or a job signature

**Decision**: The callback and progress routes sit outside the user JWT layer.
They accept a Citadel `admin` JWT, or a job's signature when there is no
`Authorization` header. A present header is final: there is no fall-through.

**Rationale**: `citadel-job` has no Keycloak identity. Operators need a logged
way to settle a job by hand. The no-fall-through rule keeps a low-privilege
token from being combined with a job's signature.

#### DD-33: Each job signs with its own key

**Decision**: Citadel holds a master secret that never leaves it and is
required at startup with every executor. Each job receives only a key derived
from the master and its job id, and signs method, path and body with it. The
scheme is described in
[Job Request Signatures](citadel/src/docs/authentication.md#job-request-signatures).

**Rationale**: job pods process untrusted content. With one shared secret, any
pod could settle any job, for example report `completed` for a publish that
never ran. Without a required secret, a request with only a fresh timestamp and
nonce could finish any job. One rule for all executors is simpler than one per
mode.

| Rejected | Why |
|----------|-----|
| Projected service-account token checked with TokenReview | A Kubernetes API call per callback, more RBAC, a separate path for the mock executor |
| One shared secret with a request MAC | Any job could still act for any other |
| Final callbacks only from `running`/`cancelling` | Breaks fast jobs whose callback arrives before `running` is recorded; adds nothing with per-job keys |

**Trade-offs**: rotating the master invalidates the keys of running jobs. The
poller settles those jobs (DD-16), so results are late, not lost. Rotate
between batches; accepting the previous master for a while is a possible
extension. A compromised Citadel can derive every key, but it controls every
job anyway.

#### DD-34: Callback nonces are claimed atomically and expire

**Decision**: Every report carries a timestamp and a single-use nonce, both
inside the signed body and new for each send attempt. The nonce is claimed with
one upsert against a unique index and expires when its timestamp stops being
accepted. A TTL index on BSON dates removes old rows.

**Rationale**: a separate read and insert would let two concurrent requests
with one nonce both pass. Counting the expiry from receipt would leave a replay
window for a request stamped in the future. A new pair per attempt means retries
are not replays and job duration does not matter. TTL indexes work only on BSON
dates, and without an index each report would scan the collection.

**Rejected**: a plain insert that relies on the TTL monitor. It runs about once
a minute, so an expired row could block a legitimate reuse.

#### DD-35: Production mode by default, strict configuration

**Decision**: Services run in production mode unless `CI_TESTING` is set.
Testing mode only relaxes what a developer machine or CI runner cannot provide.
Every setting is parsed strictly, and a bad value stops startup and names the
variable. Service URLs must use `https` in production. Defaults are literals
that do not read the environment.

**Rationale**: with opt-in production checks, a forgotten or mistyped variable
would disable them silently. The Keycloak URL is required instead of guessing
intent from host names. Citadel refuses values its job pods would refuse, since
otherwise every job would fail. Whoever can alter the JWKS response can forge
any token, so plain `http` is not accepted.

#### DD-36: Keep the last good signing keys during an outage

**Decision**: When Keycloak cannot be reached, the last good JWKS is used for a
limited time (24 h by default). Unknown key ids force a refresh, but at a
limited rate.

**Trade-off**: during an outage, a key that was removed from Keycloak (for
example because it was compromised) stays accepted until the limit. A lower
limit shortens that window but makes authentication fail sooner.

### 8.6 Shared Code, Operations and Build

#### DD-37: `common` holds only what both services need

**Decision**: If both services need it, it belongs in `common`; otherwise in the
service. `common` has no business logic. Handlers use the `InboxStore` trait,
not MongoDB. JWT code is behind the `auth` feature and test tools behind
`test-utils`.

**Rationale**: the model, the wire types and the error contract exist once and
cannot drift. The trait lets handlers be tested without a database. The feature
gates keep mock and key-generation crates out of production builds. Test keys
are generated at run time, so no private key is stored in the repository.

#### DD-38: Errors and metrics do not leak

**Decision**: A `5xx` response carries a generic message and a reference id; the
detail goes only to the log line with that id. Metric labels are bounded (route
templates, never raw paths) and never contain file paths or link targets.

**Rationale**: driver errors and setting names are not for clients. Request
metrics are recorded before authentication, so a raw path as a label would let
anyone create series without limit.

#### DD-39: Pinned, reproducible image builds

**Decision**: Base images are pinned by tag and multi-arch index digest,
dependencies are installed with `--locked`, and versions are set by a script in
the repository. Updates arrive only as Dependabot pull requests.

**Rationale**: the image ships a setuid-root binary, so its build uses no
unpinned tools or dependencies. The index digest resolves to the native image on
x86 and ARM; a per-platform digest would not.

## 9. Where to Find the Details

- Barbican: [architecture](barbican/src/docs/architecture.md),
  [state machine](barbican/src/docs/state-machine.md),
  [Citadel integration](barbican/src/docs/citadel-integration.md),
  [authentication](barbican/src/docs/authentication.md)
- Citadel: [architecture](citadel/src/docs/architecture.md),
  [state machine](citadel/src/docs/state-machine.md),
  [configuration](citadel/src/docs/configuration.md),
  [security considerations](citadel/src/docs/security-considerations.md),
  [recursive transfer](citadel/src/docs/recursive-transfer.md)
- Common: [auth](common/src/docs/auth.md), [wire types](common/src/docs/api.md),
  [service integration](common/src/docs/service-integration.md),
  [development](common/src/docs/development.md)
- End-to-end tests: [e2e](e2e/README.md)
