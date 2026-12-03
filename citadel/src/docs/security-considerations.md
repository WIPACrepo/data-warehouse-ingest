# Security Considerations: Recursive File Transfer

Threat model, attack vectors, mitigations, hardening guidance, and incident
response for the recursive transfer engine
([`storage/transfer.rs`](../storage/transfer.rs)). Companion documents:
[Recursive Transfer](recursive-transfer.md) (mechanism) and
[Symlink Limitations](symlink-limitations.md) (edge cases).

## Table of Contents

- [Threat Model](#threat-model)
- [Symlink Attack Vectors](#symlink-attack-vectors)
- [Mitigations](#mitigations)
- [Filesystem Requirements](#filesystem-requirements)
- [Job Callback Replay Protection](#job-callback-replay-protection)
- [Accepted Risks](#accepted-risks)
- [Configuration Hardening Guide](#configuration-hardening-guide)
- [Observability & Audit Logging](#observability--audit-logging)
- [Incident Response](#incident-response)
- [Compliance Requirements](#compliance-requirements)

---

## Threat Model

### Attackers

| Actor | Capability | Motivation |
|-------|-----------|------------|
| **Malicious file submitter** | Writes files/symlinks into *their* inbox before publish; nothing else | Exfiltrate data, DoS the pipeline, corrupt published data, hide malicious payloads |
| **Compromised internal service** | Code execution as a service principal; may read other inboxes or the warehouse | Lateral movement, data theft, sabotage |
| **Root-level adversary** | Full filesystem access (kernel, other tenants on a shared host) | Bypass everything — **out of scope**; controls below are *defense in depth*, not root-proofing |
| **Accidental misconfiguration** | Ops lists a too-broad external-symlink root (or a link-source volume whose storage contains inboxes or destinations), shrinks limits, points a destination at a writable location | Data exposure, clobbering |

### Assets

1. **Data confidentiality** — inbox contents and, especially, files *outside* the inbox (the main reason external symlinks are refused unless they point under an allowed root).
2. **Data integrity** — warehouse contents must exactly match verified inbox contents (checksums, atomic commit).
3. **Availability** — the pipeline must not be exhausted by crafted trees (loops, farms, depth bombs).
4. **Warehouse isolation** — a destination must never be partially populated or overwritten.
5. **Auditability** — security events must be logged with enough detail for forensics.

---

## Symlink Attack Vectors

### 1. Symlink loops (DoS)

`a → b → a`, or a directory link back to an ancestor. Naive followers loop
forever (stack exhaustion, infinite I/O).

**Mitigation:** active-chain `(dev, ino)` tracking for directory recursion
plus a visited-link set inside chain resolution; both surface
`TransferError::SymlinkLoop` (audit event `SymlinkLoopDetected`). See
[Loop Detection Algorithm](recursive-transfer.md#loop-detection-algorithm).

### 2. External symlinks (data exfiltration / disclosure)

A link in the inbox pointing at `/etc/passwd`, another tenant's inbox, or
credential files. The transfer would copy that content into the warehouse.

**Mitigation:** multi-layer external check (canonical prefix **and**
`st_dev` vs inbox root — the second catches bind-mounted subtrees);
an external target is allowed only under an allowed root, outside the
inbox base, `/etc/citadel` and `/run/citadel`, and with no path component
containing `.citadel-` (in-progress publishes and commit markers); no roots
means every external symlink is refused (`ExternalSymlinkNotAllowed`, audit
event `ExternalSymlinkRejected`; [architecture decision 27](architecture.md#27-external-symlinks-only-into-allowed-roots-job-volumes-from-a-file),
[decision 28](architecture.md#28-destinations-and-a-volume-catalog)).
A destination, the job's own included, is readable only when a link source
covers it.
External sources are never deleted even when allowed. See
[Risks of Allowed External Symlink Roots](symlink-limitations.md#risks-of-allowed-external-symlink-roots).

### 3. Symlink farms (resource exhaustion)

Thousands of links to one large inode, or one inode linked from many
directories, multiplying copy work.

**Mitigation:** `max_symlink_references` (per resolved inode, default 10),
`max_total_symlinks` (default 1000), `max_total_files` (default 100 000),
plus the pre-transfer size sum + disk-space check. See
[Symlink Farm Attacks](symlink-limitations.md#symlink-farm-attacks).

### 4. TOCTOU (race conditions)

Swap a checked file (or a directory on its path, or an approved link's
target) between the scan and the copy, e.g. replace `sub/a.txt` with a
symlink to a file outside the inbox. Submitters write directly on the
filesystem and own their files while the inbox is open.

**Primary mitigation (DESIGN_GOALS F11, architecture decision 23):** before
any scan, the job takes ownership of the whole inbox for the service
account (init container, `storage::ownership`). Each directory is chowned
**and** made `0700` before it is listed (a chown alone keeps group/other
write bits), and the walk acts only through
descriptors of already-frozen parents, so a swapped-in symlink cannot
redirect it. A publish also makes every file `0600`. Once the walk has
reached an entry the user can no longer add, remove, rename or rewrite
anything there. The swap is then only
possible through a file descriptor the user opened for writing **before**
the take-over and still holds (residual risk: the content of that file
may change during the copy, and the published copy can be torn while its
checksum verifies; it cannot be swapped for another file). See
[Accepted Risks](#accepted-risks), 1a.

**Second line:** the copy opens only the file the
scan approved (`open_verified_source`). The scan records each file's
`(device, inode)` (for an approved symlink, its resolved target's); the
copy opens regular entries with `O_NOFOLLOW` and checks the opened file
with `fstat` (regular file, same `(device, inode)`). A mismatch is
`SourceChangedDuringTransfer`: the whole transfer fails at once (not one of
the tolerated per-file errors), nothing is copied from it, and an audit
event (`SourceChangedDuringTransfer`) and metric
(`citadel_security_events_total{type="source_changed_during_transfer"}`)
are recorded. The check is on the opened file descriptor, so it also covers
directories swapped along the path, which `O_NOFOLLOW` alone does not.
Supporting controls: non-following scan syscalls, checksum verification of
the on-disk target, atomic commit. See
[TOCTOU](symlink-limitations.md#toctou-vulnerabilities).

### 5. Invalid symlink targets (injection / traversal)

Targets with null bytes, control characters, or `..` components — attempting
to escape the inbox at the string level.

**Mitigation:** `validate_symlink_target` rejects every hop of the chain
(`InvalidSymlinkTarget`); the warehouse path is derived from the
**inbox-relative link position**, never from the target string, so even an
allowed external link cannot redirect *where* data lands. Warehouse paths
are additionally validated to stay inside the job's destination path
(`CITADEL_PROTECTED_BASE_PATH`, set per job by the executor;
`InvalidWarehousePath`, audit event `WarehousePathValidationFailed`).

### 6. Depth bombs

Extremely deep directory nesting or long link chains.

**Mitigation:** `max_recursion_depth` (25) for directories,
`max_symlink_depth` (10) for chains; both fail the transfer with specific
errors (`MaxRecursionDepthExceeded`, `MaxSymlinkDepthExceeded`).

### 7. Path-length bombs

Long names engineered to exceed filesystem limits after joining.

**Mitigation:** `max_path_length` (4096 bytes, the Linux `PATH_MAX`
default) checked against the *warehouse target path* for every entry
(`PathTooLong`).

### 8. Partial warehouse exposure

Crash or error mid-transfer leaving half-written data in a destination
(where downstream consumers read it).

**Mitigation:** atomic transfer pattern — everything is written to a
`{name}.citadel-transfer-{ts}-{rand}` sibling directory and only committed by a
single `rename()` after **all** files are verified; any failure deletes the
temp tree (audit event `AtomicRollbackTriggered`, metric
`citadel_transfer_atomic_rollbacks_total`). Non-atomic mode rolls back via
the transfer manifest. Sources are deleted **only after** successful commit.

### 9. Warehouse clobbering

A transfer targeting a path that already holds published data.

**Mitigation:** the atomic commit refuses to rename over a **non-empty**
existing warehouse directory (rejected with an error, existing data
untouched); an existing *empty* directory is removed and replaced.

---

## Mitigations (summary)

| Control | Where |
|---------|-------|
| External symlinks only into allowed roots, never into the inbox base, Citadel's own paths or `.citadel-` entries | `InboxConfig.external_symlink_roots` (empty by default), `ExternalPolicy` |
| Multi-layer external check (canonical prefix + `st_dev`) | collector + integrity scan |
| Loop detection (active chain + visited links) | collector, `resolve_symlink_chain` |
| Per-hop target validation (nulls, control chars, `..`) | `validate_symlink_target` |
| Depth/count/path-length limits | collector, `InboxConfig` |
| Symlink-farm inode reference counting | `count_symlink_reference` |
| Pre-transfer integrity scan (fail fast) | `pre_transfer_integrity_scan` |
| Disk space check with 10% buffer (`statvfs`) | `check_disk_space` |
| Byte budget per publish (global cap + declared size), enforced on bytes actually written | `ByteBudget`, `TransferCounters::reserve_bytes` (decision 26) |
| Take ownership of the inbox before work (init container; foreign owners, hard links and special files refused) | `storage::ownership` (F11) |
| Copy only the scanned file (`O_NOFOLLOW` + `fstat` `(dev, ino)` check) | `open_verified_source` |
| Warehouse containment validation | `validate_warehouse_path` |
| Chunked copy + SHA-512 verify of on-disk target + atomic rename | `copy_file_worker` |
| Temp-dir + rename atomic commit / rollback | `transfer_files` |
| Bounded error collection + coordinated cancellation | `TransferContext`, `CancellationToken` |
| Security audit events (every violation, incl. on failure) | `SecurityAuditEvent`, `TransferError::TransferFailed` |
| Metrics without paths (privacy) | `CitadelMetrics` |
| Warehouse permission policy: published files `0644`, directories `0755` (world-readable, writable only by the service account), independent of the image's umask | `citadel-job` sets umask `022` at start |

## Job Pod Credentials

Job pods process untrusted user content, so they get as little as possible:

| Credential | Job pod has it? | Notes |
|------------|-----------------|-------|
| MongoDB URI | **No** | The publish bail-out is decided by Citadel and returned in the progress response (architecture decision 13). Previously the full URI, credentials included, was a plain pod env var |
| Per-job key | Yes, its own only (per-job Secret `citadel-job-{job_id}-key`, read-only volume) | Signs the job's callback and progress requests; valid for its own job only. Derived from Citadel's master secret, which is never mounted into job pods ([architecture decision 25](architecture.md#25-each-job-signs-its-requests-with-its-own-key)). Previously one shared secret was mounted into every job pod, so any job could settle any other job |
| Kubernetes API token | **No** (`automountServiceAccountToken: false`) | Neither container calls the API. Pods also run with seccomp `RuntimeDefault`; the image's default user is `1000:1000`, not root |

## Inbox Take-Over (DESIGN_GOALS F11)

The privileged part of a job is one init container (architecture decision
23):

| Control | Detail |
|---------|--------|
| Privileges | uid 0, capabilities `drop: ALL`, `add: [CHOWN, FOWNER, DAC_READ_SEARCH]`; no privilege escalation; read-only root filesystem |
| Inputs | only `INBOX_PATH`, `INBOX_OWNER_UID`, service ids, job id/type; no job key, no MongoDB URI; mounts only the inbox volume and the report `emptyDir` |
| Walk | top-down and descriptor-based: each directory is chowned and made `0700` (relative to its frozen parent's descriptor, `AT_SYMLINK_NOFOLLOW`), then opened `O_DIRECTORY \| O_NOFOLLOW`, checked against the listing's `(dev, ino)`, and listed; publish files become `0600`; symlinks are changed, never followed |
| Refused on publish | `foreign_owner` (owned by someone other than the inbox owner or service), `hard_link` (`nlink > 1`), `special_file` (FIFO, socket, device), `inbox_not_a_directory` |
| Audit | refusals are logged on the `citadel::security_audit` target with the job id and code; the job records the code and Barbican receives it |
| Result | always exit 0; verdict in `/run/citadel/ownership.json` (mode `0644`); a missing report fails the job with `ownership_not_taken` |

The main container stays unprivileged and only continues with a
successful report. Job pods have no `fsGroup` (the kubelet would chgrp the
users' files recursively).

## Inbox Creation Helper (`citadel-mkinbox`)

The only setuid binary in the image (architecture decision 24). It must
not let a compromised Citadel process hand out directories it should not:

| Threat | Control |
|--------|---------|
| Chown something outside the inbox base (e.g. the protected warehouse) | Base read only from root-owned `/etc/citadel/mkinbox.conf` (must not be group/other-writable); no environment, no path argument |
| Path tricks in the id (`..`, `/`) | Id must be exactly 24 lowercase hex characters |
| Hand a directory to root, a system account, `nobody`, or make the chown a no-op with `(uid_t)-1` | uid and gid must be in `min_id..=max_id` (default 1000..=65533) and not reserved (`common::ids`) |
| Use by anyone but the service account | Caller's real uid must own the inbox base |
| Swap the inbox for a symlink or another file between checks | Opened once with `O_PATH | O_NOFOLLOW`; `fstat` and `fchownat(AT_EMPTY_PATH)` act on that descriptor; only directories (cannot be hard links) |
| Take over another user's inbox | Entry must be owned by the caller (new) or already by the target (retry, no-op) |
| Broader privilege | Needs only `CAP_CHOWN`, which is all the Citadel pod's bounding set keeps |

Exit codes: 0 done, 2 usage, 3 configuration, 4 refused, 5 I/O; the
message goes to stderr and into Citadel's create error.

## Filesystem Requirements

The inbox and warehouse controls assume local POSIX semantics on the shared
storage. They are designed for **CephFS** (kernel client); anything else must
be checked first.

| The code relies on | Used by | If missing |
|--------------------|---------|------------|
| A root client may `chown`/`chmod` any file (no `root_squash`) | take-over init container, setuid helper | publishes fail with `ownership_failed` |
| `O_PATH`, `O_NOFOLLOW`, `AT_EMPTY_PATH`, `*at` calls on directory descriptors | take-over walk, setuid helper, transfer source checks | walk or helper fails |
| Permission checks at `open()` against the server-side owner and mode | the take-over's freeze | a user could keep writing after the take-over |
| Stable `(st_dev, st_ino)` for a file during a transfer | `open_verified_source` | spurious `SourceChangedDuringTransfer`, or a swap not detected |
| `rename` within one directory is atomic | atomic commit | a crash could leave a half-visible destination |
| `protected_hardlinks` (or equivalent) on clients where users run | hard-link refusal at take-over | a user could hard-link files they do not own into an inbox before the take-over |

**NFS** (supported as a destination's catalog volume, decision 28): only without `root_squash`;
attribute caching can delay owner and mode changes seen by other clients.
**Lustre/GPFS**: not verified.

**Job pod volumes** (Kubernetes, [decision 28](architecture.md#28-destinations-and-a-volume-catalog)):
`hostPath` catalog volumes need the job namespace's Pod Security exemption
(already needed for the take-over init container's capabilities), and must
set `type: Directory` so a node without the shared filesystem fails the pod.
The Citadel pod must mount every catalog volume at its mount path. A job
mounts only the inbox, its own destination (read-write) and link-source
volumes (read-only); other destinations are not mounted.

Verify on the production filesystem before relying on it: the tests create
their files under `TMPDIR`, so run them as root with `TMPDIR` on that
filesystem, e.g. `TMPDIR=/data/test-dir cargo test -p citadel ownership
mkinbox rerun`. Some ownership tests (such as
`world_writable_directory_is_frozen`) only run as root.

## Job Callback Replay Protection

The transfer result reaches Citadel via `citadel-job` → `POST /api/v1/job/callback` (terminal result) and `POST /api/v1/job/progress` (periodic counts). Both routes accept two credentials (D11, [`middleware/job_auth.rs`](../middleware/job_auth.rs)): a Bearer JWT with Citadel `admin` (manual operator action; the JWT signature and `exp` are its replay protection, and the caller's `sub` is logged), or — with **no** `Authorization` header — the worker credentials below. A present `Authorization` header is authoritative: an invalid (`401`) or non-admin (`403`) token is rejected even if a valid `X-Citadel-Signature` accompanies it, so a leaked low-privilege JWT cannot be combined with a job's signature. On the worker path, both routes run the same checks: the signature in `middleware/job_auth.rs`, the rest in `authenticate_job_caller` ([`handlers/job_callback.rs`](../handlers/job_callback.rs); `timestamp` and `nonce` are mandatory there, missing → `401 auth_error`):

| Check | Rule |
|-------|------|
| `X-Citadel-Signature` | `v1=` + HMAC-SHA256 with the key of the body's `job_id` (derived from the hot-reloaded master) over method, path and `SHA-256(body)`; constant-time verify. Missing/invalid → `401 invalid_callback_signature`; no master loaded → `503`. Body at most 64 KiB |
| `job_id` | Must be the signing job (`403 forbidden` otherwise) |
| `timestamp` | `now - timestamp < 300 s` (`NONCE_TTL_SECS`) and `> -60 s` (`TIMESTAMP_SKEW_SECS`) |
| `nonce` | Claimed atomically (`db::claim_nonce`: one upsert + unique index on `nonce`); rejected if a *live* row exists, even when two requests race. Expires at `timestamp + 300 s`; the TTL index on the BSON-date `expires_at` removes old rows |

**Fresh credentials per send.** `citadel-job` mints a new `timestamp` (`Utc::now()`) and UUID v4 `nonce` for **every** send attempt — each callback attempt (initial + 2 retries) and each progress attempt (up to 3) — via `build_callback_request` / `build_progress_request` in [`job_main.rs`](../job_main.rs). A retry therefore never looks like a replay, and the 300 s window bounds only in-flight delay, not job duration.

> **Fixed defect**: previously the worker captured one timestamp and nonce when it started (`JobConfig::from_env`) and reused them for the completion callback and its retries. Any job running longer than 5 minutes therefore had its callback rejected as `callback_timestamp_expired`, and a retry reused an already-stored nonce. The Kubernetes executor also injected `CITADEL_CALLBACK_TIMESTAMP` / `CITADEL_CALLBACK_NONCE`, which the worker never read. The executor no longer sets these variables ([`jobs/executor/kubernetes.rs`](../jobs/executor/kubernetes.rs)).

**Residual risk:** a captured request cannot be replayed verbatim: while its nonce row is live it is rejected as reused, and the row lives until `timestamp + 300 s`, exactly when the timestamp leaves the acceptance window. (It used to expire 300 s after *receipt*; a request stamped up to 60 s in the future could then be replayed for up to 60 s. Fixed since.) Because `timestamp` and `nonce` are inside the signed body, they cannot be swapped on a captured request. An attacker who holds a job's key can mint new requests for that job only; only the master (held by Citadel alone) yields keys for every job. Keys never travel in requests, only signatures; TLS / in-cluster network policy still protect the request contents. Rotating the master invalidates running jobs' keys; the poller then settles those jobs (architecture decision 19). Any holder of a Citadel `admin` JWT can also report job results; protect that role accordingly.

## Accepted Risks

1. **Ownership does not stop root.** A root-level actor is out of scope.
1a. **Writes through descriptors opened before the take-over (not
   mitigated).** Permissions are checked at `open()`, so a file the user
   opened for writing (or `mmap`ed shared) before the take-over stays
   writable after the chown and `chmod 0600`. If they write while the job
   copies that file:
   - the published copy can be **torn** (part old, part new content);
   - its SHA-512 still **verifies**, because it is computed over the bytes
     read, so the checksum gives false assurance about what the user
     uploaded;
   - the warehouse itself is not exposed: the job copies (it never renames
     user files into the warehouse), the file cannot be swapped for another
     (`open_verified_source` checks `(dev, ino)`), and nothing outside the
     inbox is reached.

   This is accepted for now (a deliberate decision, not an oversight). It
   cannot be fully prevented on a shared filesystem. `flock()` (advisory,
   bypassable), `inotify` (monitoring, not prevention) and read leases
   (`F_SETLEASE`, local filesystems only) were rejected. **Candidate
   mitigation** if this needs closing: in the copy worker, `fstat` the
   already-open source descriptor before and after the copy and fail the
   transfer (with its own code, forwarded to Barbican) when size, `mtime` or
   `ctime` (nanoseconds) changed. Compare only the file's own before/after
   values, never against clock time (CephFS clients set timestamps from
   their own clocks). Known blind spots: NFS attribute caching can hide a
   write from another client, and writes through a shared `mmap` update
   `mtime` only on write-back. Meanwhile, users should close all handles to
   their files before publishing.
2. **Hard links** (see vector 4). A publish now **refuses** any
   non-directory with more than one link (`hard_link`): taking ownership of
   it would also take the other link's file. This also rejects legitimate
   hard links inside one inbox; users must upload separate copies. A delete
   leaves such entries alone and just unlinks them.
3. **Same-filesystem bind mounts** are not distinguishable from ordinary
   directories by `(dev, ino)`/`st_dev` (see
   [Bind Mount Detection](symlink-limitations.md#bind-mount-detection)).
   Requires mount-table inspection to rule out.
4. **External content under allowed roots** is fully in scope of the
   transfer, with **no owner check** (by decision): anything under a root
   that the service account can read can be published by any user who links
   to it (see [risks](symlink-limitations.md#risks-of-allowed-external-symlink-roots)). Adding a root must be a reviewed configuration
   change, and only roots whose content every inbox owner may publish
   belong on the list.
5. **Job volume sources are not checked for overlap; read-only mounts are
   not recursive** (by decision, [architecture decision 28](architecture.md#28-destinations-and-a-volume-catalog)).
   The job volumes file's mount and place paths are checked, its volume
   sources are not: a link source whose underlying storage contains the
   inbox base or a destination (e.g. a `hostPath` of `/data`) exposes other
   users' inboxes, or published and in-progress data, to symlinks, and puts
   them in the pod read-only. Operators must keep link-source storage
   disjoint from inbox and destination storage at the source level.
   Read-only mounts do not cover filesystems mounted below a link-source
   volume's host path, which stay writable in the job pod
   (`recursiveReadOnly` needs Kubernetes >= 1.30; `k8s-openapi` targets
   1.28).
6. **Destination names must match** between Barbican
   (`BARBICAN_DESTINATIONS`) and Citadel; a name only Barbican knows fails
   the inbox at create (Citadel answers 400). Per-destination access
   control is not implemented: any user may publish into any destination.

---

## Configuration Hardening Guide

Security-critical defaults (already the `InboxConfig::default()` values):

```bash
# CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS unset, no link_sources: no external symlinks
CITADEL_INBOX_MAX_RECURSION_DEPTH=25
CITADEL_INBOX_MAX_SYMLINK_DEPTH=10
CITADEL_INBOX_MAX_TOTAL_FILES=100000
CITADEL_INBOX_MAX_TOTAL_SYMLINKS=1000
CITADEL_INBOX_MAX_SYMLINK_REFERENCES=10
# No default; required in production. Keep well below the warehouse's free space.
CITADEL_INBOX_MAX_TOTAL_BYTES=<bytes>
CITADEL_INBOX_MAX_ERRORS_BEFORE_FAIL=1
CITADEL_INBOX_ATOMIC_TRANSFER=true
CITADEL_INBOX_PRE_TRANSFER_INTEGRITY_SCAN=true
CITADEL_INBOX_MAX_PATH_LENGTH=4096
```

**Production recommendations:**

- List no external-symlink roots (no `link_sources` in
  `CITADEL_KUBE_JOB_VOLUMES_FILE`) unless users need to link to unmanaged
  areas. Each root must hold only content every inbox owner may publish
  (there is no owner check); keep roots narrow, mount link sources only
  from storage types (enforced), alert on `ExternalSymlinkRejected`, and
  record each root in the change log.
- Tighten `MAX_RECURSION_DEPTH` (e.g. 10) and `MAX_TOTAL_FILES` (e.g. 50000)
  to the real maximum published tree; smaller limits fail faster and
  shrink the disk-space pre-check's required headroom.
- `MAX_ERRORS_BEFORE_FAIL` above 1 only reports more problems per failed
  run; any error still fails the publish, so raising it never publishes a
  dataset with files skipped.
- Never raise `MAX_SYMLINK_DEPTH`/`MAX_SYMLINK_REFERENCES` above 10 without
  review — they are farm defenses.
- Keep link-source volumes disjoint from inbox and destination storage at
  the source level (not checked; Accepted Risk 5).
- Ensure the job user owns the inbox base and cannot write a destination
  path's *parent* (temp transfer dirs are created as siblings of the
  warehouse path).
- Mount inboxes and the destinations on filesystems that **support** `st_dev`
  distinctions you rely on (tmpfs bind mounts, overlay layers, etc. change
  `st_dev` semantics — test before deploying).

**Environment-specific settings:**

| Environment | Suggested delta |
|-------------|-----------------|
| Development | `EXTERNAL_SYMLINK_ROOTS=<test dir>` (mock executor), deeper limits, `PRE_TRANSFER_INTEGRITY_SCAN=false` for speed |
| Staging | production defaults + alerting on all `security_events_total` |
| Production | production defaults; audit log shipped to SIEM; secrets from vault |

---

## Observability & Audit Logging

**Metrics** (privacy: **no paths or targets** in metric names/labels —
paths belong in logs and audit events, not in scrapeable label space):

| Metric | Type | Labels |
|--------|------|--------|
| `citadel_transfer_files_total` | counter | — |
| `citadel_transfer_bytes_total` | counter | — |
| `citadel_transfer_errors_total` | counter | `error_type` (snake_case variant name) |
| `citadel_transfer_duration_seconds` | histogram | — |
| `citadel_transfer_atomic_rollbacks_total` | counter | — |
| `citadel_security_events_total` | counter | `event_type` |

**Audit events** (`SecurityAuditEvent`, severity `Info|Warning|Error|Critical`):
every security-relevant incident records a typed event
(`SymlinkLoopDetected`, `ExternalSymlinkRejected`, `MaxRecursionDepthExceeded`,
`MaxSymlinkDepthExceeded`, `InvalidSymlinkTarget`, `InboxIntegrityCheckFailed`,
`AtomicRollbackTriggered`, `InsufficientDiskSpace`,
`WarehousePathValidationFailed`,
`MaxSymlinkReferencesExceeded`, `MaxTotalFilesExceeded`,
`MaxTotalSymlinksExceeded`) with structured `details` (paths, dev/ino,
counts) and optional `inbox_id` / `job_id` context. Events are collected in
`TransferResult.audit_events` on success **and** wrapped into
`TransferError::TransferFailed { errors, audit_events }` on failure, so the
trail survives to `citadel-job` and the callback regardless of outcome.
Example shape:

```json
{
  "timestamp": "2024-01-01T00:00:00Z",
  "event_type": "SymlinkLoopDetected",
  "inbox_id": "665f1c2e9b0a4d3f8a1b2c3d",
  "job_id": "job-123",
  "severity": "Error",
  "details": { "path": "/data/inboxes/.../sub/loop", "dev": 2096, "ino": 36548415 }
}
```

**Logging levels:** `info` transfer start/end + counts; `debug` per-file
copies; `warn` symlink activity, rejections, farm skips; `error` failures,
security violations, rollbacks.

**Retention & integrity:** audit logs must be forwarded to the centralized
SIEM with immutable (write-once or cryptographically signed) storage and
retained ≥ 90 days (see [Compliance](#compliance-requirements)).

---

## Incident Response

### Transfer failure investigation

1. **Read the job's log lines** for `Publish failed:` / `Transfer failed:`
   — `citadel-job` prints every error inside `TransferFailed`, and the
   handler logs the same from the callback.
2. **Classify** by `error_type` (or the specific variant):
   - `symlink_loop` / `max_*` / `invalid_symlink_target` → likely hostile
     or corrupted submitter: quarantine the inbox (it is left untouched on
     failure — do not delete before analysis), notify the submitter's
     admin, check for other inboxes from the same principal.
   - `external_symlink_not_allowed` → potential exfiltration attempt:
     pull the `details.symlink_path` + `resolved_target` from the audit
     event; verify the target was not readable content; alert security.
   - `broken_symlink` → probably benign (submitter cleanup race); confirm
     with the submitter.
   - `insufficient_disk_space` / `file_transfer_failed` → infrastructure:
     check warehouse volume, disk health, temp-dir space (atomic mode needs
     ~2× the payload briefly).
3. **Check the warehouse**: on failure it must contain **no** new data.
   Look for stray `*.citadel-transfer-*` directories or `*.citadel-commit`
   markers older than any running job (interrupted-run or rollback failure indicator)
   and `*.tmp.<pid>` files (crash indicator); alert if found.
4. **Verify inbox integrity**: source files must be intact. If they are
   missing on a *failed* transfer, that is a P1 — engage storage owners
   immediately (possible lock defeat or cleanup bug).

### Security violation handling

- Any `ExternalSymlinkRejected`, `SymlinkLoopDetected`, or
  `WarehousePathValidationFailed` at production scale → open a security
  incident, preserve the inbox + audit events, and rotate the callback
  secret if the warehouse path validation failure involved an unexpected
  destination path (`CITADEL_PROTECTED_BASE_PATH` in the job).
- Repeated violations from one submitter → block at the Barbican layer
  (inbox creation), not just transfer rejection.

### Audit log analysis

- Query SIEM by `event_type` and time window; join `inbox_id`/`job_id` to
  the `jobs` collection for the full callback trail.
- Reconstruct loop chains from consecutive `SymlinkLoopDetected` `details`
  (path + dev/ino) entries.
- Correlate `AtomicRollbackTriggered` with the preceding error events to
  confirm rollback completeness.

---

## Compliance Requirements

- **Tamper evidence:** audit logs are append-only at the source and
  forwarded to SIEM immutable storage; `SecurityAuditEvent` structures are
  stable and versioned through the `event_type` enum.
- **Retention:** ≥ 90 days (configurable upward by policy), covering both
  job logs and SIEM copies.
- **Alerting:** page on `citadel_transfer_atomic_rollbacks_total`
  increments, `citadel_security_events_total` for
  `external_symlink_rejected` / `warehouse_path_validation_failed`, and
  sustained `citadel_transfer_errors_total{error_type="symlink_loop"}`.
- **Reporting:** failed transfers with security violations are reported to
  the compliance dashboard via the job callback result
  (`success=false` + logged error list); the audit trail travels with the
  failure (`TransferFailed.audit_events`).
