# Design Goals and Requirements

High-level design goals and the major requirements of the data-warehouse
ingestion system (Barbican, Citadel, `citadel-job`, and the shared `common`
crate). Each requirement names where it is met; details live in the crate
documentation linked at the end.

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
| F1 | Create an inbox for a warehouse path in a destination; one inbox per path and destination | `POST /api/v1/inbox` (optional `destination`, default `BARBICAN_DEFAULT_DESTINATION`); path validated and stored in a canonical form; unique `{destination, warehouse_path}` index rejects duplicates (`400`/`409`) | Met |
| F2 | Inbox directories are created and owned by Citadel | Citadel's create runs `create/start` → directory → `create/complete`; failures compensate to `failed` | Met |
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
| C5 | Requests that are not safe to retry are not retried | Barbican retries a trigger only when nothing was sent; a timeout after sending is "outcome unknown" (`502`) |

### 4.5 Security (G4)

| ID | Requirement | How it is met |
|----|-------------|---------------|
| S1 | All API calls are authenticated | Keycloak JWTs (RS256/384/512, ES256/384, EdDSA), checked for signature, `exp`, `nbf`, issuer and audience (string or list) |
| S2 | Least privilege | User roles `read`/`write`/`admin`; Barbican's internal routes require the dedicated `citadel` role (or `admin`); job routes require an `admin` JWT or the worker credentials |
| S3 | Workers have no user identity, but every report is authenticated | Each job signs its requests with its own key, derived from a master secret that never leaves Citadel (required; startup fails without it), so a job can only report for itself; plus fresh timestamp + single-use nonce inside the signed body |
| S4 | Secure by default | Production mode unless `CI_TESTING` is set; production requires the Keycloak URL and client credentials |
| S5 | Unusable or unexpected input fails closed | Unknown algorithms, empty values and malformed URLs stop startup; an empty role list admits `admin` only; unusable signing keys are `503` |
| S6 | Uploaded content cannot reach outside data | D3, D4; the take-over refuses entries owned by other users, hard-linked files and special files; job pods run as the service account with a read-only root filesystem and no capabilities, except a short init container (uid 0, only `CHOWN` + `FOWNER` + `DAC_READ_SEARCH`) that takes the inbox over (owners and modes, by descriptor) |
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
| M4 | Documentation is part of the change | Each crate's `src/docs`; design decisions recorded in the architecture documents |

## 5. Deployment Requirements

| Area | Requirement |
|------|-------------|
| Kubernetes | Version **≥ 1.26** (`podFailurePolicy`, `DisruptionTarget`) |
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
  file can be torn while its checksum verifies (accepted risk; see Citadel
  security considerations, *Accepted Risks* 1a, which also describes the
  candidate mitigation).
- NFS with `root_squash` (clients cannot chown).
- Filesystem snapshots.

## 7. Known Gaps

| Gap | Effect |
|-----|--------|
| F9: catalog/LTA notifiers are no-ops | Published data is not announced downstream |
| F10: inbox lifetime not enforced | Abandoned inboxes are never cleaned up |
| Hard links inside one inbox | A publish refuses any file with more than one link, including links between two files of the same inbox (users must upload copies) |
| Setuid helper on Citadel | Citadel needs `allowPrivilegeEscalation: true`; a privileged sidecar (Citadel decision 24, option 4) would remove that |
| Cleanup leftovers of a published inbox | Recorded on the job (`inbox_cleanup_incomplete`) but must be removed by an operator |
| Mock executor | Development only: no reruns, no real isolation |

## 8. Where to Find the Details

- Barbican: [architecture](barbican/src/docs/architecture.md),
  [state machine](barbican/src/docs/state-machine.md),
  [Citadel integration](barbican/src/docs/citadel-integration.md),
  [authentication](barbican/src/docs/authentication.md)
- Citadel: [architecture](citadel/src/docs/architecture.md) (numbered design
  decisions), [state machine](citadel/src/docs/state-machine.md),
  [configuration](citadel/src/docs/configuration.md),
  [security considerations](citadel/src/docs/security-considerations.md),
  [recursive transfer](citadel/src/docs/recursive-transfer.md)
- Common: [auth](common/src/docs/auth.md), [wire types](common/src/docs/api.md)
- End-to-end tests: [e2e](e2e/README.md)
