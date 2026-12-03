# Configuration

Complete guide to configuring Citadel via environment variables.

## Table of Contents

- [Overview](#overview)
- [HTTP Server](#http-server)
- [Storage Paths](#storage-paths)
- [MongoDB](#mongodb)
- [Keycloak Authentication](#keycloak-authentication)
- [Job Execution](#job-execution)
- [Transfer Settings](#transfer-settings)
- [Inbox Ownership](#inbox-ownership)
- [Callback Authentication](#callback-authentication)
- [Barbican API Coordination](#barbican-api-coordination)
- [Polling & Progress](#polling--progress)
- [Job Queue Limits](#job-queue-limits)
- [Integration Retries](#integration-retries)
- [Example Configurations](#example-configurations)
- [Environment Variables Quick Reference](#environment-variables-quick-reference)

---

## Overview

Citadel is configured entirely through environment variables, loaded in [`src/config.rs`](../config.rs) by `CitadelConfig::from_env()`. Each variable falls back to a sensible default, so a bare `cargo run --bin citadel` works with defaults (though `CITADEL_JOB_EXECUTOR=kubernetes` will try to connect to a cluster — use `mock` for local development).

### Configuration Loading

```rust
pub fn from_env() -> Result<Self, ConfigError> {
    let mut config = Self::default();
    // ... override each field if the env var is present ...
    Ok(config)
}
```

> **Note**: `CitadelConfig::from_env` holds only non-auth settings. A malformed value is a startup error naming the variable: non-numeric numbers, `0` for `CITADEL_TRANSFER_PARALLELISM`, `CITADEL_TRANSFER_CHUNK_SIZE_MB`, `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS`, `CITADEL_JOB_STATUS_POLL_INTERVAL_SECS`, `CITADEL_JOB_CANCEL_GRACE_SECS` (the job pod rejects 0 too), a `CITADEL_JOB_EXECUTOR` other than `kubernetes`/`mock`, and a `CITADEL_BARBICAN_API_URL` that is not an `http(s)` URL. Authentication settings are parsed separately by `common::AuthConfig::from_env_prefixed("CITADEL")` in `main.rs` (decision D10) — see [Keycloak Authentication](#keycloak-authentication).

---

## HTTP Server

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_BIND_ADDRESS` | `127.0.0.1:8081` | Main HTTP API bind address |
| `CITADEL_PROMETHEUS_PORT` | `9090` | Port for the Prometheus metrics endpoint (separate server) |

**Examples:**
```bash
CITADEL_BIND_ADDRESS=127.0.0.1:8081        # local dev
CITADEL_BIND_ADDRESS=0.0.0.0:8081          # container (all interfaces)
CITADEL_PROMETHEUS_PORT=9090
```

---

## Storage Paths

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_INBOX_BASE_PATH` | `./data/inboxes` | Base path for inbox directories |
| `CITADEL_DESTINATIONS` | `warehouse=./data/protected` | **Mock executor only**: the warehouse destinations, comma-separated `name=/path` pairs ([architecture decision 28](architecture.md#28-destinations-and-a-volume-catalog)). Names `a-z`, `0-9`, `-`, 1–63 characters; at least one; paths must not overlap each other or the inbox base. With `CITADEL_KUBE_JOB_VOLUMES_FILE` the destinations come from the file and setting this is a startup error. Must match Barbican's `BARBICAN_DESTINATIONS` |
| `CITADEL_PROTECTED_BASE_PATH` | — | **Job-internal**: set per job by the executor to the job's destination path (the transfer's containment check). Do not set it on the service; the service ignores it |

Inbox directories are created as `{INBOX_BASE_PATH}/{inbox_id}`; published data lands at `{destination path}/{warehouse_path}` (leading `/` ignored), where the destination is the inbox's (`InboxDB.destination`, snapshotted on the publish job). Both executors pass exactly these paths to `citadel-job` as `INBOX_PATH` and `WAREHOUSE_PATH`, plus the destination path as `CITADEL_PROTECTED_BASE_PATH` (`jobs/executor/mod.rs::job_path_env`). Create and publish refuse an inbox whose destination Citadel does not know (400).

**`warehouse_path` rules** (`common::warehouse`): only plain segments; empty, root-only, `.` and `..` are rejected. Barbican rejects such a path at create (400) and stores the canonical spelling (`/a/b`); Citadel's publish refuses one with `400 invalid_publish_parameters` before creating a job.

With `CITADEL_JOB_EXECUTOR=kubernetes` the inbox base and every destination path **must be absolute**: job pods mount the shared volumes at these same paths (see [Job storage](#job-storage-kubernetes)).

**Examples:**
```bash
CITADEL_INBOX_BASE_PATH=./data/inboxes      # dev
CITADEL_DESTINATIONS=warehouse=./data/protected,sim=./data/sim   # mock executor
```

---

## MongoDB

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_MONGODB_URI` | `mongodb://localhost:27017` | MongoDB connection string |
| `CITADEL_MONGODB_DATABASE` | `data_warehouse` | Database name |
| `CITADEL_MONGODB_INBOX_COLLECTION` | `inboxes` | Shared inbox collection. **Must match Barbican's `BARBICAN_MONGODB_INBOX_COLLECTION`.** Read by Citadel only (job pods get no MongoDB settings: [architecture decision 13](architecture.md#13-the-metadata-poll-cancels-only-on-a-confirmed-status-change)). Blank is a startup error |

Citadel uses three collections (`jobs` and `callback_nonces` are constants in [`src/db.rs`](../db.rs)):

| Collection | Owner | Purpose |
|------------|-------|---------|
| `inboxes` (`CITADEL_MONGODB_INBOX_COLLECTION`) | Barbican (shared) | Read-only access for Citadel |
| `jobs` | Citadel | Job queue storage |
| `callback_nonces` | Citadel | Replay-attack prevention; unique index `uniq_nonce` and TTL index `ttl_expires_at`, created at startup (Citadel exits if they cannot be) |

```bash
CITADEL_MONGODB_URI=mongodb://localhost:27017
CITADEL_MONGODB_DATABASE=data_warehouse
CITADEL_MONGODB_INBOX_COLLECTION=inboxes
```

---

## Keycloak Authentication

Auth parsing lives in `common` ([`common/src/auth/config.rs`](../../../common/src/auth/config.rs), decision D10) so Barbican and Citadel validate JWTs identically, but each service owns its variable prefix. `main.rs` calls `AuthConfig::from_env_prefixed("CITADEL")` and then `common::build_auth_state(&cfg, "citadel")`. `CitadelConfig` has **no** auth fields.

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_KEYCLOAK_URL` | *(required; testing mode: `http://localhost:8080`)* | Keycloak base URL **including any path prefix** (legacy Keycloak < 17: `https://host/auth`). Must be an `http(s)` URL; trailing `/` is trimmed |
| `CITADEL_KEYCLOAK_REALM` | `data-warehouse` | Keycloak realm name |
| `CITADEL_KEYCLOAK_CLIENT_ID` | `citadel` | Expected `aud` claim. Keycloak only includes it when the client has an **audience mapper** |
| ~~`CITADEL_REQUIRED_ROLES`~~ | — | **Removed**: roles are fixed per route ([API reference](api-reference.md#role-based-authorization)). Setting it is a startup error |
| `CITADEL_ALLOWED_ALGORITHMS` | `RS256` | Allowed JWT algorithms (comma-separated): any of `RS256`, `RS384`, `RS512`, `ES256`, `ES384`, `EdDSA`. Anything else (incl. `HS*`, `none`) is a startup error |
| `CITADEL_JWKS_REFRESH_SECS` | `60` | JWKS cache refresh interval; minimum `60` |
| `CITADEL_JWKS_MAX_STALE_SECS` | `86400` | Last good JWKS usable this long while Keycloak is unreachable; ≥ refresh interval ([details](../../../common/src/docs/auth.md#jwks-cache)) |
| `CITADEL_TOKEN_LEEWAY_MS` | `5000` | Clock-skew leeway for `exp`/`nbf`; maximum `60000` |
| `CI_TESTING` | *(unset)* | Global (unprefixed). Any non-empty value selects testing mode (Keycloak URL may be unset; Barbican service token may be missing or a static file). Unset = production mode ([run mode](../../../common/src/docs/auth.md#run-mode-production-by-default)) |

Any validation failure, or a non-integer numeric value, aborts startup with an error naming the variable.

> **Units**: `jsonwebtoken` takes leeway in seconds, so `AuthConfig::leeway_secs()` converts the millisecond value, rounding up (5000 ms → 5 s). Before this fix the value was passed through unconverted (≈ 83 minutes of leeway).

**Removed variables**: `CITADEL_KEYCLOAK_CLIENT_SECRET` (never used for validation) and the unprefixed `KEYCLOAK_URL` / `KEYCLOAK_REALM` / `REQUIRED_ROLES` / ... names, and `CITADEL_REQUIRED_ROLES` (roles are now fixed per route; setting it is a startup error). Before D10 Citadel's JWT validator actually read the *unprefixed* `KEYCLOAK_URL` / `KEYCLOAK_REALM` / `KEYCLOAK_CLIENT_ID` / `ALLOWED_ALGORITHMS` / `JWKS_REFRESH_SECS` / `TOKEN_LEEWAY_MS`, so the documented `CITADEL_KEYCLOAK_*` settings were silently ignored (only `CITADEL_REQUIRED_ROLES` was honoured); deployments must now set the `CITADEL_` names.

**Derived URLs** (`AuthConfig::jwks_url()` / `issuer()`; `/auth` is no longer hard-coded):

```
JWKS:    {CITADEL_KEYCLOAK_URL}/realms/{CITADEL_KEYCLOAK_REALM}/protocol/openid-connect/certs
Issuer:  {CITADEL_KEYCLOAK_URL}/realms/{CITADEL_KEYCLOAK_REALM}
```

```bash
CITADEL_KEYCLOAK_URL=http://localhost:8080          # legacy Keycloak: http://localhost:8080/auth
CITADEL_KEYCLOAK_REALM=data-warehouse
CITADEL_KEYCLOAK_CLIENT_ID=citadel
CITADEL_ALLOWED_ALGORITHMS=RS256
CITADEL_JWKS_REFRESH_SECS=60
CITADEL_TOKEN_LEEWAY_MS=5000
```

---

## Job Execution

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_JOB_EXECUTOR` | `kubernetes` | `kubernetes` or `mock` (any case); anything else is a startup error |
| `CITADEL_KUBE_CONFIG_PATH` | *(unset)* | Path to Kubernetes config file; **effective** — when set, `KubernetesExecutor` loads it via `kube::Config::from_path` (else in-cluster/default resolution) |
| `CITADEL_KUBE_NAMESPACE` | `citadel-jobs` | Namespace for K8s jobs; **effective** — passed into every job spec |
| `CITADEL_KUBE_JOB_VOLUMES_FILE` | *(unset)* | Path to the JSON file describing job storage: a volume catalog plus the inbox, the destinations and optional link sources (see [Job storage](#job-storage-kubernetes)). **Required** with the Kubernetes executor (startup error otherwise) |
| ~~`CITADEL_KUBE_INBOX_PVC`~~, ~~`CITADEL_KUBE_PROTECTED_PVC`~~ | — | **Removed**: replaced by `CITADEL_KUBE_JOB_VOLUMES_FILE`. Setting either is a startup error |
| `CITADEL_JOB_IMAGE` | `citadel:latest` | Container image for K8s jobs |
| `CITADEL_JOB_BINARY` | `citadel-job` | Binary name within the image |
| `CITADEL_JOB_MAX_DURATION_SECS` | `86400` | Maximum job duration (24h); enforced as the K8s `activeDeadlineSeconds` and by the poller's timeout detection |

```bash
# Local development: no cluster needed
CITADEL_JOB_EXECUTOR=mock

# Production
CITADEL_JOB_EXECUTOR=kubernetes
CITADEL_KUBE_CONFIG_PATH=/etc/kubernetes/config
CITADEL_KUBE_NAMESPACE=citadel-jobs
CITADEL_KUBE_JOB_VOLUMES_FILE=/etc/citadel-config/job-volumes.json
CITADEL_JOB_IMAGE=registry.example.com/citadel:latest
CITADEL_JOB_BINARY=citadel-job
CITADEL_JOB_MAX_DURATION_SECS=86400
```

> **Status**: both executors are functional — `KubernetesExecutor` creates real K8s Jobs (`submit`/`cancel`/`status`), and `MockExecutor` spawns local `citadel-job` processes. See [Implementation Status](architecture.md#implementation-status).

---


### Job storage (Kubernetes)

Job pods mount the shared storage at Citadel's own paths
([architecture decision 14](architecture.md#14-job-pods-see-citadels-storage-at-citadels-paths)).
The operator describes it in `CITADEL_KUBE_JOB_VOLUMES_FILE`, a JSON file
([architecture decision 28](architecture.md#28-destinations-and-a-volume-catalog)):
a **volume catalog** (name → mount path + Kubernetes volume source, in
Kubernetes' own schema) and **places** (the inbox, each destination, each
link source: a path plus the catalog volumes that reach it). A typical
place for it is a ConfigMap mounted into the Citadel pod; Citadel reads it
at startup, and job pods never see the file.

```json
{
  "volumes": {
    "ceph-sim": { "mount_path": "/data/sim",
                  "source": { "hostPath": { "path": "/data/sim", "type": "Directory" } } },
    "ceph-in":  { "mount_path": "/data/inboxes",
                  "source": { "hostPath": { "path": "/data/inboxes", "type": "Directory" } } },
    "raw-nfs":  { "mount_path": "/mnt/raw",
                  "source": { "nfs": { "server": "nfs.example.org", "path": "/raw" } } }
  },
  "inbox": { "path": "/data/inboxes", "volumes": ["ceph-in"] },
  "destinations": {
    "sim": { "path": "/data/sim/warehouse", "volumes": ["ceph-sim"] },
    "raw": { "path": "/mnt/raw/warehouse",  "volumes": ["raw-nfs"] }
  },
  "link_sources": [ { "path": "/data/sim", "volumes": ["ceph-sim"] } ]
}
```

| Key | Required | Meaning |
|-----|----------|---------|
| `volumes.{name}` | yes | `mount_path` (where every container that needs it mounts it) and `source` (a Kubernetes volume source); the catalog key is the Kubernetes volume name |
| `inbox` | yes | `path` must equal `CITADEL_INBOX_BASE_PATH` |
| `destinations.{name}` | yes (at least one) | Where publishes into `{name}` land; these are Citadel's destinations (`CITADEL_DESTINATIONS` must then be unset) |
| `link_sources[i]` | no | Allowed external-symlink roots (their `path`s); setting `CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS` as well is a startup error |

**Mounts per job** (`JobVolumes::mounts_for`): each volume is mounted at its
`mount_path`, once per container.

| Volume | Publish job (main) | Delete job (main) | `take-ownership` init |
|--------|--------------------|-------------------|-----------------------|
| an `inbox` volume | read-write | read-write | read-write |
| a volume of the job's own destination | read-write | — | — |
| a volume of link sources only | **read-only** | **read-only** | — |
| a volume used both ways (own destination or inbox, and link source) | read-write (mounted once) | per the rows above | — |
| a volume of other destinations only | not mounted | not mounted | — |

File rules (startup error otherwise):

- Volume and destination names: `a-z`, `0-9`, `-`, 1–63 characters;
  volume names `job-key`, `tmp` and `ownership` are reserved (the pod's own
  volumes).
- Each `source` is a Kubernetes volume source **without** `name` (the
  catalog key names it), with exactly one type out of `hostPath`, `nfs`,
  `persistentVolumeClaim`, `cephfs`, `csi`. Storage only: a Secret or
  ConfigMap as a link source would let users publish its content through a
  symlink. A `hostPath` must set `"type": "Directory"` (a node without the
  shared filesystem must fail the pod, not hand it an empty local
  directory). Kubernetes validates the rest when the Job is created.
- Unknown keys are refused, at every level of the file.
- Mount paths and place paths are absolute with plain segments only; mount
  paths must not be equal or nested.
- Each place names at least one volume, only known volumes, and its `path`
  lies under the mount path of one of its own volumes.
- Destinations must not overlap each other or the inbox base; link-source
  paths follow the root rules of `CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS`
  (see [Inbox Security Settings](#inbox-security-settings-inboxconfig)).

> **Not checked: volume sources.** Mount paths are compared, sources are
> not. A link source whose underlying storage contains the inbox base or a
> destination (e.g. a `hostPath` of `/data`) exposes other users' inboxes,
> or published and in-progress data, to symlinks. Keep link-source storage
> disjoint from inbox and destination storage at the source level. Also,
> read-only mounts are **not recursive**: filesystems mounted below a
> link-source volume's host path stay writable (`recursiveReadOnly` needs
> Kubernetes >= 1.30; Citadel's `k8s-openapi` targets 1.28).

Deployment requirements:

- **Same data as Citadel.** Every catalog volume must show the job pod the
  same files Citadel sees at its mount path: Citadel creates inbox
  directories, the job reads and writes them, and create, the poller's
  storage evidence and the job-route checks use these paths. Mount every
  catalog volume in the Citadel pod at its mount path.
- **Destination names match Barbican.** `BARBICAN_DESTINATIONS` and the
  file's `destinations` must name the same destinations; a name only
  Barbican knows fails the inbox at create (Citadel answers 400).
- **Job namespace.** A `persistentVolumeClaim` source names a claim in
  `CITADEL_KUBE_NAMESPACE` (default `citadel-jobs`): a pod can only mount a
  PVC from its own namespace. `hostPath`, `nfs`, `cephfs` and `csi` sources
  need no claim.
- **ReadWriteMany.** Citadel and several job pods use the storage at the
  same time.
- **Ownership.** Job pods run as `CITADEL_SERVICE_UID`/`_GID` (default
  1000), with no `fsGroup`: the kubelet would otherwise chgrp the whole
  shared volume, users' files included, on every pod start. With
  `CITADEL_INBOX_OWNERSHIP=enforce` each pod also has a `take-ownership`
  init container running as uid 0 with only `CHOWN` + `FOWNER` +
  `DAC_READ_SEARCH`
  (see [Inbox Ownership](#inbox-ownership)), so the job namespace's Pod
  Security admission level must allow it (`baseline` does not allow added
  capabilities other than its default set; use `privileged` for this
  namespace or an exemption). `hostPath` volumes need the same exemption.

Startup check (`CitadelConfig::validate_job_storage`, service only): with
`CITADEL_JOB_EXECUTOR=kubernetes`, `CITADEL_KUBE_JOB_VOLUMES_FILE` and `CITADEL_KUBE_CALLBACK_BASE_URL` must be set, `CITADEL_INBOX_BASE_PATH`
absolute, and `CITADEL_INBOX_ATOMIC_TRANSFER=true` (only the atomic
transfer is safe to rerun, see below), or Citadel exits. The mock executor
needs none of these.

### Job retries (Kubernetes)

Requires **Kubernetes >= 1.26** (`podFailurePolicy` and the `DisruptionTarget`
pod condition: beta and on by default; GA in 1.31). Each Job gets
`backoffLimit: 0` and this policy ([architecture decision 20](architecture.md#20-failed-runs-are-final-cluster-stopped-pods-are-rerun)):

| Rule | Matches | Action |
|------|---------|--------|
| 1 | Pod condition `DisruptionTarget=True` (eviction incl. node drain, preemption, taint eviction, pod GC after node loss) | `Ignore`: Kubernetes starts a replacement pod, which continues the job |
| 2 | Non-zero exit of the `citadel-job` container | `FailJob`: never rerun; the job already reported its failure |

Citadel allows 3 interruptions per job; the fourth fails it with
`too_many_interruptions`. Not configurable.

> **Changed:** job pods used to get `INBOX_PATH=/data/inboxes/<id>` and
> `WAREHOUSE_PATH=/data/protected/<id>` on an `emptyDir`, a fresh empty
> folder per pod, so every Kubernetes publish and delete failed.

## Transfer Settings

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_TRANSFER_PARALLELISM` | `4` | Max concurrent file transfers per job |
| `CITADEL_TRANSFER_CHUNK_SIZE_MB` | `16` | Chunk size (MB) for streaming copies |

**Memory bound**: `CITADEL_TRANSFER_CHUNK_SIZE_MB × CITADEL_TRANSFER_PARALLELISM` (e.g. 16 MB × 4 = 64 MB max per job).

**Strict parsing (`citadel-job`)**: `JobConfig::from_lookup` ([`job_main.rs`](../job_main.rs)) requires `CITADEL_TRANSFER_PARALLELISM`, `CITADEL_TRANSFER_CHUNK_SIZE_MB` and `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS` to be positive integers when set; a malformed or zero value aborts the job at startup with an error naming the variable. `INBOX_ID` must be a MongoDB `ObjectId`, or the job exits the same way (previously such values silently fell back to the default, and a zero interval would panic `tokio::time::interval`). Unset → default.

```bash
CITADEL_TRANSFER_PARALLELISM=4
CITADEL_TRANSFER_CHUNK_SIZE_MB=16
```

### Inbox Security Settings (`InboxConfig`)

Inbox-specific transfer settings are nested in `CitadelConfig` as
`config.inbox` and loaded from the `CITADEL_INBOX_*` environment variables.
Limits are security-hardened by default; a value of `0` disables the limit
(`None`). See [Recursive Transfer](recursive-transfer.md) and
[Security Considerations](security-considerations.md) for what each control
defends against.

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS` | *(empty)* | Comma-separated absolute paths: the allowed roots for symlinks pointing outside the inbox ([architecture decision 27](architecture.md#27-external-symlinks-only-into-allowed-roots-job-volumes-from-a-file)). Empty: every external symlink is refused. **Mock executor only**: with `CITADEL_KUBE_JOB_VOLUMES_FILE` the roots are its `link_sources` paths and setting this is a startup error. Job pods receive the roots in this variable (⚠ security-critical) |
| ~~`CITADEL_INBOX_ALLOW_EXTERNAL_SYMLINKS`~~ | — | **Removed**: replaced by the allowed roots. Setting it is a startup error |
| `CITADEL_INBOX_MAX_RECURSION_DEPTH` | `25` | Maximum directory traversal depth |
| `CITADEL_INBOX_MAX_ERRORS_BEFORE_FAIL` | `1` | Keep walking past up to N-1 errors to report more of them at once (stops on the Nth). Any error still fails the transfer; nothing is published with files skipped |
| `CITADEL_INBOX_MAX_PATH_LENGTH` | `4096` | Maximum combined warehouse path length in bytes (`0` = unlimited) |
| `CITADEL_INBOX_MAX_TOTAL_FILES` | `100000` | Maximum total files to process (resource-exhaustion prevention; `0` = unlimited) |
| `CITADEL_INBOX_MAX_TOTAL_SYMLINKS` | `1000` | Maximum total symlinks to process (symlink-farm prevention; `0` = unlimited) |
| `CITADEL_INBOX_MAX_SYMLINK_DEPTH` | `10` | Maximum symlink chain resolution depth (`0` = unlimited) |
| `CITADEL_INBOX_MAX_SYMLINK_REFERENCES` | `10` | Maximum references to the same inode via different symlinks (`0` = unlimited) |
| `CITADEL_INBOX_ATOMIC_TRANSFER` | `true` | Use the atomic transfer pattern (temp dir + commit marker + rename; rollback on failure; safe to rerun). **Must be `true`** with the Kubernetes executor |
| `CITADEL_INBOX_PRE_TRANSFER_INTEGRITY_SCAN` | `true` | Perform a read-only security scan before transfer begins (fail fast) |
| `CITADEL_INBOX_MAX_TOTAL_BYTES` | *(required in production; testing mode: unlimited)* | Most bytes one publish may write into the warehouse, counted as bytes actually written ([architecture decision 26](architecture.md#26-a-byte-budget-per-publish)). Positive integer; Citadel refuses to start without it in production |
| `CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT` | `10` | Headroom over the inbox's declared size: a publish may write at most `size × (1 + percent/100)` when the inbox declared a size (not `0`), and never more than the cap |

```bash
# Security-critical defaults (already the built-in values;
# CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS unset = no external symlinks)
CITADEL_INBOX_MAX_RECURSION_DEPTH=25
CITADEL_INBOX_MAX_SYMLINK_DEPTH=10
CITADEL_INBOX_MAX_TOTAL_FILES=100000
CITADEL_INBOX_MAX_TOTAL_SYMLINKS=1000
CITADEL_INBOX_ATOMIC_TRANSFER=true
CITADEL_INBOX_PRE_TRANSFER_INTEGRITY_SCAN=true
# Required in production (no default): bytes one publish may write
CITADEL_INBOX_MAX_TOTAL_BYTES=10995116277760   # e.g. 10 TiB
```

**External symlink roots.** A symlink whose fully resolved target lies
outside the inbox is published only if its canonical target is under an
allowed root, not under the inbox base, `/etc/citadel` or `/run/citadel`,
and no component of the target path contains `.citadel-` (another
publish's temporary directory or commit marker, or this job's own output)
([architecture decision 28](architecture.md#28-destinations-and-a-volume-catalog)).
The integrity scan and the copy both check it; otherwise the publish fails
(`ExternalSymlinkNotAllowed` in the copy, an integrity failure in the scan).
A destination, the job's own included, is readable only if a root covers
it: roots may now equal, contain or lie inside a destination. Each root
must be absolute with plain segments only (no `.`/`..`), not `/`, without
`,`, and must not equal, contain or lie inside the inbox base,
`/etc/citadel` or `/run/citadel` (startup error otherwise, in the service
and in jobs). Roots are canonicalized at transfer time: a root that is a
symlink grants nothing in those forbidden areas, and a root that is not
mounted grants nothing. The check is on paths only: whether a link
source's underlying storage overlaps the inbox or a destination is not
checked (see [Job storage](#job-storage-kubernetes)).

> **Warning**: there is **no owner check**. The job reads as the service
> account, so anything under a root that the service account can read can
> be published by any user who links to it. Only list roots whose content
> every inbox owner may publish; see
> [Symlink Limitations](symlink-limitations.md#risks-of-allowed-external-symlink-roots).
>
> **Note**: in a job, `CITADEL_PROTECTED_BASE_PATH` (the job's destination
> path, set per job by `job_path_env`) also gates the transfer engine — the
> warehouse path must stay inside it (`InvalidWarehousePath` otherwise).
> Job executors forward all `CITADEL_INBOX_*` variables to spawned jobs
> (`CitadelConfig::inbox_env_vars()`).

---

## Inbox Ownership

Inbox directories belong to their users while open; a job takes the inbox
over before it publishes or deletes it ([architecture decision 23](architecture.md#23-inbox-ownership-on-the-storage-take-ownership-before-work)).

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_INBOX_OWNERSHIP` | `enforce` | `enforce` or `off`. `off` (no take-over; directories stay service-owned) is accepted only in testing mode (`CI_TESTING`); otherwise startup fails |
| `CITADEL_SERVICE_UID` | `1000` | Service account uid: job pods' `runAsUser`, owner of taken-over inboxes and published data. Non-zero |
| `CITADEL_SERVICE_GID` | `1000` | Service account gid (`runAsGroup`). Non-zero |
| `CITADEL_OWNER_MIN_ID` / `CITADEL_OWNER_MAX_ID` | `1000` / `65533` | Owner uids the take-over step accepts (`INBOX_OWNER_UID`); reserved ids always refused. A publish with an owner outside the range fails `ownership_failed`; a delete proceeds as if it had no owner. Keep equal to Barbican's `BARBICAN_MIN_UID`/`_MAX_UID` and the helper's `min_id`/`max_id`. Forwarded to jobs |
| `CITADEL_MKINBOX_PATH` | `/usr/local/bin/citadel-mkinbox` | Setuid helper that gives a new inbox to its owner ([decision 24](architecture.md#24-a-setuid-helper-gives-new-inboxes-to-their-users)); with `enforce`, startup fails unless it is root-owned with the setuid bit |

**`/etc/citadel/mkinbox.conf`** (fixed path; mount a ConfigMap there,
read-only, so it is root-owned and not writable): the helper's own
settings. `inbox_base` must equal `CITADEL_INBOX_BASE_PATH` (checked at
startup). Mount the single key with `subPath` so the file is a regular file:
a whole-directory ConfigMap mount exposes its keys as symlinks, which the
helper refuses. It also refuses the file if any directory above it is not
owned by root or is writable by others (unless sticky).

```text
inbox_base = /srv/inboxes
min_id = 1000
max_id = 65533
```

`min_id`/`max_id` (defaults 1000/65533) bound the uid and gid the helper
chowns to; the reserved ids (`nobody`, 65535, `(uid_t)-1`, which `fchownat`
would treat as "unchanged") are refused regardless (`common::ids`).

**Citadel pod** (with `enforce`): `runAsUser`/`runAsGroup` = the service
ids, `allowPrivilegeEscalation: true` (setuid needs it), capabilities
`drop: [ALL]`, `add: [CHOWN]`. The inbox base directory: owned by the
service uid, mode `0711` (or `0755`).

Passed to jobs (both containers) with the inbox settings, plus
`INBOX_OWNER_UID` (the owner's uid recorded on the job) and
`CITADEL_OWNERSHIP_REPORT` (`/run/citadel/ownership.json`, a shared
`emptyDir`). With `off` the job also receives `CI_TESTING=1`, since it must
accept `off` too.

The mock executor runs `citadel-job take-ownership` locally before the job
(and waits for it); without root that only works with `off`.

Storage: clients must be able to chown (CephFS). NFS with `root_squash`
is not supported.

## Callback Authentication

| Variable | Default | Set on | Description |
|----------|---------|--------|-------------|
| `CITADEL_JOB_CALLBACK_SECRET_FILE` | `/etc/citadel/secrets/callback-secret` | Citadel service | Path to the **master** secret from which each job's key is derived. **Required**: Citadel exits at startup if it is missing, unreadable or blank. Never leaves Citadel and is not mounted into job pods |
| `CITADEL_KUBE_CALLBACK_BASE_URL` | *(unset; required for `kubernetes`)* | Citadel service | Base URL job pods use to reach Citadel, e.g. `https://citadel.example.org` (Citadel's TLS gateway domain; `https` required outside testing mode, so network policies must let job pods reach the gateway); the callback is `{base}/api/v1/job/callback`. Replaces a hard-coded `citadel.citadel.svc` host |
| `CITADEL_JOB_KEY_FILE` | `/etc/citadel/job-key/job-key` | `citadel-job` (set by the executor) | File holding this job's own key. The Kubernetes executor mounts the per-job Secret `citadel-job-{job_id}-key` here (read-only); the mock executor points it at a `0600` temp file. A missing or empty file fails the job's callbacks |

Each job gets `job_key = hex(HMAC-SHA256(master, "citadel job key v1\0" || job_id))`, derived at job start and passed to the executor. `citadel-job` signs every callback and progress report with it and sends `X-Citadel-Signature: v1=<hex>` (no `Authorization` header); see [architecture decision 25](architecture.md#25-each-job-signs-its-requests-with-its-own-key). Requests with a Bearer JWT must instead carry Citadel `admin` and need no signature (D11, see [Job Route Security](authentication.md#job-route-security)). On the worker path Citadel derives the key of the body's `job_id`, verifies the signature in constant time and rejects a missing/invalid one with `401 invalid_callback_signature`; a valid signature only lets a job act for itself. If no master is loaded, which `main` prevents, the worker path is closed (`503`) and job starts fail. The master is hot-reloaded from this file via the `notify` watcher; changing it invalidates the keys of running jobs, whose results the poller then settles ([architecture decision 19](architecture.md#19-missed-callbacks-are-settled-from-evidence-through-the-callbacks-path)).

**Kubernetes RBAC**: besides `jobs`, Citadel's service account needs `create`, `patch` and `delete` on `secrets` in `CITADEL_KUBE_NAMESPACE`. The executor creates the per-job Secret right before the Job, then makes the Job its owner (garbage-collected with the Job), and deletes it on cancel or when the Job cannot be created. The former shared Secret (`CITADEL_KUBE_CALLBACK_SECRET`) is no longer used.

```bash
CITADEL_JOB_CALLBACK_SECRET_FILE=/etc/citadel/secrets/callback-secret
```

---

## Barbican API Coordination

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_BARBICAN_API_URL` | `http://barbican:8080` (testing mode only) | Barbican API base URL (its TLS gateway domain). **`https` required outside testing mode** (an on-path attacker could otherwise forge tokens via the JWKS, steal client secrets or replay service tokens). Checked at service startup only (`validate_service_urls`; job pods do not use it). Redirects are not followed |
| `CITADEL_BARBICAN_API_RETRY_MAX` | `2` | Max retries for Barbican API calls (transport errors, timeouts, 429, 5xx only; 4xx is never retried) |
| `CITADEL_BARBICAN_BREAKER_THRESHOLD` | `5` | Consecutive failed Barbican calls (each after its retries) that open the circuit breaker; must be `>= 1`. It used to be the retry count |
| `CITADEL_BARBICAN_API_RETRY_BACKOFF_MS` | `1000` | Initial backoff (doubles, max 30s) |
| `CITADEL_BARBICAN_API_TIMEOUT_SECS` | `5` | Per-request timeout |

**Timeout budget.** Barbican waits for Citadel's publish/delete start
sequence, which includes Citadel's call to Barbican's `*/start` (D-B1.2).
Every wait must fit inside the one that carries it:

| Step | Bound | Default |
|------|-------|---------|
| Citadel → Barbican `*/start`, worst case | `(CITADEL_BARBICAN_API_RETRY_MAX + 1) × CITADEL_BARBICAN_API_TIMEOUT_SECS + backoff` | 3 × 5 s + 1 s + 2 s = 18 s |
| Citadel request timeout (its trigger routes wait for that call) | `CITADEL_REQUEST_TIMEOUT_SECS`, **must exceed** the line above (startup check) | 25 s |
| Barbican → Citadel trigger, total incl. retries (5 s connect timeout per attempt) | `BARBICAN_CITADEL_API_TIMEOUT_SECS`; keep it **above** `CITADEL_REQUEST_TIMEOUT_SECS` so Barbican hears Citadel's answer (not checkable across services) | 30 s |
| Barbican request timeout (publish/delete wait for the trigger) | `BARBICAN_REQUEST_TIMEOUT_SECS`, **must exceed** the line above (startup check) | 45 s |

Each request timeout used to be a fixed 10 s for every route, which cut off
slow but successful starts: the user got a `500` while the operation ran.

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_REQUEST_TIMEOUT_SECS` | `25` | Request timeout for Citadel's routes; must exceed `(RETRY_MAX + 1) × TIMEOUT_SECS + backoff` (startup error otherwise) and stay below Barbican's `BARBICAN_CITADEL_API_TIMEOUT_SECS` |

```bash
CITADEL_BARBICAN_API_URL=http://barbican:8080
CITADEL_BARBICAN_API_RETRY_MAX=2
CITADEL_BARBICAN_API_RETRY_BACKOFF_MS=1000
CITADEL_BARBICAN_API_TIMEOUT_SECS=5
```

### Barbican Service Token

Barbican's internal routes require a Bearer JWT with `barbican` in `aud` and the Barbican client role `citadel` (grant it to this service account in Keycloak). Parsed by `common::ServiceTokenSource::from_env("CITADEL", "BARBICAN", &auth_config)` in `main.rs`:

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_BARBICAN_CLIENT_ID` | *(unset)* | Keycloak client for the client-credentials grant |
| `CITADEL_BARBICAN_CLIENT_SECRET` | *(unset)* | Its secret, read from this **environment variable** (Kubernetes: `env.valueFrom.secretKeyRef`). Rotation requires a pod restart |
| `CITADEL_BARBICAN_SERVICE_TOKEN_FILE` | *(unset)* | **Development only**: pre-issued token file, re-read on each refresh |

Tokens come from `{CITADEL_KEYCLOAK_URL}/realms/{CITADEL_KEYCLOAK_REALM}/protocol/openid-connect/token` and are cached, refreshed 30 s before expiry (capped at half the lifetime). Startup fails if only one of ID/secret is set, if client credentials and the token file are both set, or — in production mode (`CI_TESTING` unset) — if the token file is used or nothing is configured. With nothing configured in testing mode, Citadel logs a warning and sends no `Authorization` header, so Barbican rejects its calls. The Keycloak client needs an **audience mapper** adding `barbican` to `aud`. Behaviour on `401` and errors: [Authentication](authentication.md#outbound-citadel--barbican-service-token).

```bash
CITADEL_BARBICAN_CLIENT_ID=citadel
CITADEL_BARBICAN_CLIENT_SECRET=...   # from a Kubernetes Secret
```

---

## Polling & Progress

| Variable | Default | Description |
|----------|---------|-------------|
Three distinct knobs — two service-side, one passed to the job pod:

| Variable | Default | Where it runs | Description |
|----------|---------|---------------|-------------|
| `CITADEL_JOB_STATUS_POLL_INTERVAL_SECS` | `30` | Citadel service | Cadence of the background job-status poller (`polling/job_status.rs`): K8s job status, timeouts, missed-callback reconciliation. Must be `>= 1` (startup error otherwise) |
| `CITADEL_JOB_CANCEL_GRACE_SECS` | `60` | Citadel service | How long a `cancelling` job may take to report before the poller marks it `cancelled` and tells Barbican. Kubernetes gives a pod 30 s after SIGTERM; keep this above that plus callback time. Must be `>= 1` |
| `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS` | `30` | `citadel-job` (pod env) | Cadence at which the worker POSTs `POST /api/v1/job/progress`, forwarded to Barbican's `publish/progress`/`delete/progress` (P4.1). For a publish, Citadel re-reads the inbox on each report and answers `stop: true` when it is no longer `publishing`; not found or a read error only warns ([architecture decision 13](architecture.md#13-the-metadata-poll-cancels-only-on-a-confirmed-status-change)). This is the bail-out latency. Positive integer (job startup error otherwise) |

```bash
CITADEL_JOB_STATUS_POLL_INTERVAL_SECS=30
CITADEL_JOB_CANCEL_GRACE_SECS=60
CITADEL_PROGRESS_UPDATE_INTERVAL_SECS=30
```

> **Status**: the background job status poller (`polling/job_status.rs`) is active: it settles jobs whose callback was missed (from the executor's state, or the shared storage when the executor no longer knows the job), detects timeouts, finishes stale `queued`/`cancelling` jobs, and re-sends Barbican transitions that were not accepted (decision 19). `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS` is forwarded to job executors (Kubernetes + mock) so in-cluster jobs report progress on the same cadence (P4.1). No MongoDB setting is forwarded.

---

## Job Queue Limits

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_QUEUE_PUBLISH_RATE_LIMIT` | `10` | Max in-flight publish jobs (`queued`/`running`/`cancelling`); **enforced** via a MongoDB count — submissions above it get `429 Too Many Requests` and the JobDB is rolled back (D8) |
| `CITADEL_QUEUE_DELETE_RATE_LIMIT` | `20` | Max in-flight delete jobs; **enforced** the same way |
| `CITADEL_QUEUE_PUBLISH_CPU_LIMIT` | `"2"` | K8s CPU limit for publish jobs |
| `CITADEL_QUEUE_PUBLISH_MEMORY_LIMIT` | `"4Gi"` | K8s memory limit for publish jobs |
| `CITADEL_QUEUE_DELETE_CPU_LIMIT` | `"1"` | K8s CPU limit for delete jobs |
| `CITADEL_QUEUE_DELETE_MEMORY_LIMIT` | `"2Gi"` | K8s memory limit for delete jobs |

The CPU/memory limits are applied to the container `ResourceRequirements` in the K8s job spec (see `jobs/executor/kubernetes.rs`); the rate limits are enforced by an in-flight MongoDB count — there is no semaphore (`JobQueue`/`JobProcessor` were removed as dead code, D8).

```bash
CITADEL_QUEUE_PUBLISH_RATE_LIMIT=10
CITADEL_QUEUE_DELETE_RATE_LIMIT=20
```

---

## Integration Retries

Retry settings used by the HTTP catalog and LTA notifiers (`integrations/catalog.rs`, `integrations/lta.rs`); `*_RETRY_MAX` is the total number of attempts. Note `main.rs` currently wires the `NoOp` notifiers, so these only take effect once the HTTP notifiers are enabled.

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_CATALOG_NOTIFY_RETRY_MAX` | `3` | Max retries for catalog notifications |
| `CITADEL_CATALOG_NOTIFY_RETRY_BACKOFF_MS` | `5000` | Backoff between catalog notify retries |
| `CITADEL_CATALOG_NOTIFY_TIMEOUT_SECS` | `30` | Timeout for catalog notify requests |
| `CITADEL_LTA_NOTIFY_RETRY_MAX` | `3` | Max retries for LTA notifications |
| `CITADEL_LTA_NOTIFY_RETRY_BACKOFF_MS` | `5000` | Backoff between LTA notify retries |
| `CITADEL_LTA_NOTIFY_TIMEOUT_SECS` | `30` | Timeout for LTA notify requests |

```bash
CITADEL_CATALOG_NOTIFY_RETRY_MAX=3
CITADEL_CATALOG_NOTIFY_RETRY_BACKOFF_MS=5000
CITADEL_CATALOG_NOTIFY_TIMEOUT_SECS=30
CITADEL_LTA_NOTIFY_RETRY_MAX=3
CITADEL_LTA_NOTIFY_RETRY_BACKOFF_MS=5000
CITADEL_LTA_NOTIFY_TIMEOUT_SECS=30
```

---

## Example Configurations

### Development Environment

```bash
# HTTP Server
CITADEL_BIND_ADDRESS=127.0.0.1:8081
CITADEL_PROMETHEUS_PORT=9090

# Storage
CITADEL_INBOX_BASE_PATH=./data/inboxes
CITADEL_DESTINATIONS=warehouse=./data/protected   # must match BARBICAN_DESTINATIONS

# MongoDB
CITADEL_MONGODB_URI=mongodb://localhost:27017
CITADEL_MONGODB_DATABASE=data_warehouse

# Keycloak
CITADEL_KEYCLOAK_URL=http://localhost:8080
CITADEL_KEYCLOAK_REALM=data-warehouse
CITADEL_KEYCLOAK_CLIENT_ID=citadel
CITADEL_ALLOWED_ALGORITHMS=RS256

# Job executor (mock = no cluster)
CITADEL_JOB_EXECUTOR=mock

# Barbican (without a service token Barbican rejects Citadel's calls;
# set CITADEL_BARBICAN_CLIENT_ID/SECRET or CITADEL_BARBICAN_SERVICE_TOKEN_FILE)
CITADEL_BARBICAN_API_URL=http://localhost:8080

# Transfer
CITADEL_TRANSFER_PARALLELISM=2
CITADEL_TRANSFER_CHUNK_SIZE_MB=8

# Inbox (development: permissive)
# Symlinks out of an inbox may point under this path (mock executor only;
# anything readable there can be published by any inbox owner)
CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS=/some/path
CITADEL_INBOX_MAX_RECURSION_DEPTH=50
CITADEL_INBOX_MAX_TOTAL_FILES=1000000

# Master secret for per-job keys
CITADEL_JOB_CALLBACK_SECRET_FILE=./dev/callback-secret

# Logging
RUST_LOG=debug
```

### Production Environment (Kubernetes)

```bash
# HTTP Server
CITADEL_BIND_ADDRESS=0.0.0.0:8081
CITADEL_PROMETHEUS_PORT=9090

# Storage: absolute path where the inbox volume is mounted, in the Citadel
# pod AND (by the job volumes file below) in every job pod; must equal the
# file's inbox.path. Destinations come from the file (no CITADEL_DESTINATIONS).
CITADEL_INBOX_BASE_PATH=/data/inboxes

# MongoDB
CITADEL_MONGODB_URI=mongodb://mongo-0:27017,mongo-1:27017,mongo-2:27017/?replicaSet=rs0
CITADEL_MONGODB_DATABASE=data_warehouse

# Keycloak
CITADEL_KEYCLOAK_URL=https://auth.example.com
CITADEL_KEYCLOAK_REALM=data-warehouse-prod
CITADEL_KEYCLOAK_CLIENT_ID=citadel-service
CITADEL_ALLOWED_ALGORITHMS=RS256,RS384

# Job executor
CITADEL_JOB_EXECUTOR=kubernetes
CITADEL_KUBE_NAMESPACE=citadel-jobs
# volume catalog + inbox, destinations and link sources (ConfigMap mounted
# into the Citadel pod); the link_sources paths are the external-symlink roots
CITADEL_KUBE_JOB_VOLUMES_FILE=/etc/citadel-config/job-volumes.json
CITADEL_KUBE_CALLBACK_BASE_URL=https://citadel.example.org
CITADEL_JOB_IMAGE=registry.example.com/citadel:latest
CITADEL_JOB_MAX_DURATION_SECS=86400

# Barbican
CITADEL_BARBICAN_API_URL=https://barbican.example.org
CITADEL_BARBICAN_API_RETRY_MAX=2
CITADEL_BARBICAN_API_TIMEOUT_SECS=5
CITADEL_BARBICAN_CLIENT_ID=citadel-service   # required in production mode
# CITADEL_BARBICAN_CLIENT_SECRET injected via env.valueFrom.secretKeyRef

# Transfer
CITADEL_TRANSFER_PARALLELISM=8
CITADEL_TRANSFER_CHUNK_SIZE_MB=16

# Inbox (production: high-security)
CITADEL_INBOX_MAX_RECURSION_DEPTH=10
CITADEL_INBOX_MAX_TOTAL_FILES=50000
CITADEL_INBOX_MAX_TOTAL_BYTES=10995116277760
CITADEL_INBOX_ATOMIC_TRANSFER=true
CITADEL_INBOX_PRE_TRANSFER_INTEGRITY_SCAN=true

# Master secret for per-job keys (Kubernetes Secret mounted into the Citadel pod only)
CITADEL_JOB_CALLBACK_SECRET_FILE=/etc/citadel/secrets/callback-secret

# Logging
RUST_LOG=info,citadel=info
```

---

## Environment Variables Quick Reference

| Variable | Default |
|----------|---------|
| `CITADEL_BIND_ADDRESS` | `127.0.0.1:8081` |
| `CITADEL_PROMETHEUS_PORT` | `9090` |
| `CITADEL_INBOX_BASE_PATH` | `./data/inboxes` |
| `CITADEL_DESTINATIONS` | `warehouse=./data/protected` (mock executor only) |
| `CITADEL_PROTECTED_BASE_PATH` | *(job-internal; set per job by the executor)* |
| `CITADEL_MONGODB_URI` | `mongodb://localhost:27017` |
| `CITADEL_MONGODB_DATABASE` | `data_warehouse` |
| `CITADEL_MONGODB_INBOX_COLLECTION` | `inboxes` |
| `CITADEL_KEYCLOAK_URL` | `http://localhost:8080` |
| `CITADEL_KEYCLOAK_REALM` | `data-warehouse` |
| `CITADEL_KEYCLOAK_CLIENT_ID` | `citadel` |
| `CITADEL_ALLOWED_ALGORITHMS` | `RS256` |
| `CITADEL_JWKS_REFRESH_SECS` | `60` |
| `CITADEL_TOKEN_LEEWAY_MS` | `5000` |
| `CITADEL_JOB_EXECUTOR` | `kubernetes` |
| `CITADEL_KUBE_CALLBACK_BASE_URL` | *(unset; required for `kubernetes`)* |
| `CITADEL_KUBE_CONFIG_PATH` | *(unset)* |
| `CITADEL_KUBE_NAMESPACE` | `citadel-jobs` |
| `CITADEL_KUBE_JOB_VOLUMES_FILE` | *(unset; required for `kubernetes`)* |
| `CITADEL_JOB_IMAGE` | `citadel:latest` |
| `CITADEL_JOB_BINARY` | `citadel-job` |
| `CITADEL_JOB_MAX_DURATION_SECS` | `86400` |
| `CITADEL_TRANSFER_PARALLELISM` | `4` |
| `CITADEL_TRANSFER_CHUNK_SIZE_MB` | `16` |
| `CITADEL_INBOX_OWNERSHIP` | `enforce` (`off`: testing mode only) |
| `CITADEL_SERVICE_UID` / `CITADEL_SERVICE_GID` | `1000` / `1000` |
| `CITADEL_MKINBOX_PATH` | `/usr/local/bin/citadel-mkinbox` |
| `CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS` | *(empty; mock executor only)* |
| `CITADEL_INBOX_MAX_RECURSION_DEPTH` | `25` |
| `CITADEL_INBOX_MAX_ERRORS_BEFORE_FAIL` | `1` |
| `CITADEL_INBOX_MAX_PATH_LENGTH` | `4096` |
| `CITADEL_INBOX_MAX_TOTAL_FILES` | `100000` |
| `CITADEL_INBOX_MAX_TOTAL_BYTES` | *(none; required in production)* |
| `CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT` | `10` |
| `CITADEL_INBOX_MAX_TOTAL_SYMLINKS` | `1000` |
| `CITADEL_INBOX_MAX_SYMLINK_DEPTH` | `10` |
| `CITADEL_INBOX_MAX_SYMLINK_REFERENCES` | `10` |
| `CITADEL_INBOX_ATOMIC_TRANSFER` | `true` |
| `CITADEL_INBOX_PRE_TRANSFER_INTEGRITY_SCAN` | `true` |
| `CITADEL_JOB_CALLBACK_SECRET_FILE` | `/etc/citadel/secrets/callback-secret` |
| `CITADEL_BARBICAN_API_URL` | `http://barbican:8080` |
| `CITADEL_BARBICAN_API_RETRY_MAX` | `2` |
| `CITADEL_BARBICAN_API_RETRY_BACKOFF_MS` | `1000` |
| `CITADEL_BARBICAN_API_TIMEOUT_SECS` | `5` |
| `CITADEL_REQUEST_TIMEOUT_SECS` | `25` |
| `CITADEL_BARBICAN_CLIENT_ID` | *(unset)* |
| `CITADEL_BARBICAN_CLIENT_SECRET` | *(unset)* |
| `CITADEL_BARBICAN_SERVICE_TOKEN_FILE` | *(unset; dev only)* |
| `CITADEL_JOB_STATUS_POLL_INTERVAL_SECS` | `30` |
| `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS` | `30` |
| `CITADEL_QUEUE_PUBLISH_RATE_LIMIT` | `10` |
| `CITADEL_QUEUE_DELETE_RATE_LIMIT` | `20` |
| `CITADEL_QUEUE_PUBLISH_CPU_LIMIT` | `"2"` |
| `CITADEL_QUEUE_PUBLISH_MEMORY_LIMIT` | `"4Gi"` |
| `CITADEL_QUEUE_DELETE_CPU_LIMIT` | `"1"` |
| `CITADEL_QUEUE_DELETE_MEMORY_LIMIT` | `"2Gi"` |
| `CITADEL_CATALOG_NOTIFY_RETRY_MAX` | `3` |
| `CITADEL_CATALOG_NOTIFY_RETRY_BACKOFF_MS` | `5000` |
| `CITADEL_CATALOG_NOTIFY_TIMEOUT_SECS` | `30` |
| `CITADEL_LTA_NOTIFY_RETRY_MAX` | `3` |
| `CITADEL_LTA_NOTIFY_RETRY_BACKOFF_MS` | `5000` |
| `CITADEL_LTA_NOTIFY_TIMEOUT_SECS` | `30` |

---

## Validation & Hot Reload

### Validation

`from_env()` fails on unparseable values (numeric fields return `ConfigError::InvalidValue`); missing optional variables fall back to defaults. Booleans (e.g. `CITADEL_INBOX_ATOMIC_TRANSFER`) accept `true/false`, `1/0`, `yes/no`, `on/off` (case-insensitive) via `parse_bool`.

### Hot Reload

Main configuration is **not** hot-reloaded. The **callback (master) secret** is: `secret_reloader.rs` starts a `notify`-based file watcher on `CITADEL_JOB_CALLBACK_SECRET_FILE` that atomically swaps the in-memory `Arc<RwLock<Option<String>>>` when the file changes — no service restart required (see [Architecture](architecture.md)).

---

## Security Monitoring

Transfer security events surface two ways:

1. **Metrics** — scrape `citadel_security_events_total{event_type=...}` and
   `citadel_transfer_errors_total{error_type=...}` (no paths in labels, by
   design). The `error_type` vocabulary actually emitted by `storage/transfer.rs`:

   - transfer errors (`citadel_transfer_errors_total`): `symlink_loop`,
     `path_too_long`, `external_symlink_not_allowed`, `max_total_files_exceeded`,
     `max_total_symlinks_exceeded`, `max_symlink_references_exceeded`,
     `inbox_integrity_failed`, `insufficient_disk_space`, `file_transfer_failed`
     (plus `warehouse_path_validation_failed` for the corresponding early
     failure);
   - security events (`citadel_security_events_total`): `symlink_loop_detected`,
     `external_symlink_rejected`, `inbox_integrity_check_failed`,
     `insufficient_disk_space`.

   Alert on structural rejections (`symlink_loop`, `external_symlink_rejected`,
   `inbox_integrity_*`) and any `citadel_transfer_atomic_rollbacks_total`
   increment.
2. **Audit log** — every security incident emits a structured
   `SecurityAuditEvent` (paths, dev/ino, counts) that is logged and carried
   to the job callback. Forward these to the centralized SIEM with
   immutable storage (retention ≥ 90 days). See
   [Security Considerations → Observability & Audit Logging](security-considerations.md#observability--audit-logging).

Catalog/LTA notification failures are metered separately as
`citadel_notify_errors_total{target="catalog"|"lta"}` and pushed onto the
JobDB's `errors` array (P2.3).

---

*See also:*
- [Architecture](architecture.md) - System design
- [Authentication](authentication.md) - Keycloak/JWT settings
- [Barbican Integration](barbican-integration.md) - Barbican coordination settings
- [Development Guide](development.md) - Building and running locally
