# data-warehouse-ingest

Data warehouse ingestion services.

**Rust Version Requirement**: 1.85+ (edition 2024)

![Architecture Diagram](whiteboard_mvp.jpg)

## Quick Navigation

System-wide design goals, requirements and known gaps:
[DESIGN_GOALS.md](DESIGN_GOALS.md).

| Component | Documentation | API Reference | Architecture |
|-----------|---------------|---------------|--------------|
| Barbican (Frontend) | [Docs](barbican/src/docs/README.md) | [API](barbican/src/docs/api-reference.md) | [Architecture](barbican/src/docs/architecture.md) |
| Citadel (Backend) | [Docs](citadel/src/docs/README.md) | [API](citadel/src/docs/api-reference.md) | [Architecture](citadel/src/docs/architecture.md) |
| Common (Shared Lib) | [Docs](common/src/docs/README.md) | [Wire types](common/src/docs/api.md) | [Overview](common/src/docs/overview.md) |
| End-to-end tests | [README](e2e/README.md) | N/A | N/A |

## Project Overview

This is a Rust workspace containing three crates, plus a test-only crate:

- **Barbican**: User-facing frontend service managing inbox metadata.
- **Citadel**: Backend service controlling protected data areas. Ships two
  binaries — `citadel` (long-running HTTP service) and `citadel-job` (one-shot
  job executor, using Kubernetes in production).
- **Common**: Shared library with data models, the Barbican ↔ Citadel wire
  types (`common::api`), storage abstractions, and infrastructure utilities.
- **e2e** (test-only, `publish = false`): end-to-end tests that run Barbican
  and Citadel together. Neither service depends on the other; only this
  crate sees both. See [e2e/README.md](e2e/README.md).

Both services share the `common` crate via workspace dependencies.

## Build & Development

### Workspace Structure

```toml
[workspace]
members = ["citadel", "barbican", "common", "e2e"]
resolver = "3"
```

### Rust Version

Requires **Rust 1.85+** — all crates use `edition = "2024"`, which mandates
`resolver = "3"` in the workspace root.

### Building

```bash
# Build all crates
cargo build --workspace

# Build specific crate
cargo build -p barbican
cargo build -p citadel
cargo build -p common

# Build Citadel binaries separately
cargo build -p citadel --bin citadel
cargo build -p citadel --bin citadel-job
```

### Testing

```bash
# Run unit + integration tests (uses the `test-integration` alias from .cargo/config.toml)
cargo test-integration
cargo test-integration --workspace   # runs all crates with the integration-tests feature

# Equivalent explicit form
cargo test -p citadel --features integration-tests
cargo test -p common --features integration-tests   # implies test-utils (needed for the InboxBuilder fixtures)

# Citadel compensation integration test only (MongoDB)
cargo test -p citadel --test compensation --features integration-tests

# Barbican + Citadel end-to-end tests only (MongoDB)
cargo test -p e2e --features integration-tests

# common on its own (CI runs both)
cargo check -p common --no-default-features
cargo test -p common                       # auth tests skipped: no feature enabled
cargo test -p common --features test-utils # + auth and signed-token tests
```

> Auth-config tests use `AuthConfig::from_lookup` with an in-memory map, so they
> never mutate the process environment. Signed-token tests generate a 2048-bit
> RSA key at runtime (no key is stored in the repo), adding a few seconds per
> test binary.

### Feature Flags

- `common`:
  - `auth` (enables JWT authentication, service-to-service tokens and auth
    metrics: `jsonwebtoken`, `prometheus`, `once_cell`)
  - no feature (default): models, storage trait, errors, DB, logging and
    HTTP metrics; builds with `--no-default-features`
  - `test-utils` (enables `auth` plus the `test_utils` module: builders,
    fixtures, runtime RSA signing key / signed test tokens / mock Keycloak,
    and `MockInboxStore`; turns on the optional `mockall`, `rsa` and `base64`
    dependencies)
  - `integration-tests` (implies `test-utils`; gates the MongoDB tests in
    `common/tests/` via `#![cfg(feature = "integration-tests")]`)
- `citadel`:
  - `integration-tests` (bare **marker** feature — gates `#[cfg(feature =
    "integration-tests")]` tests in `tests/`; it does not enable anything else)
  - Like Barbican, also declares `common` as a dev-dependency with
    `test-utils` (signed test JWTs, mock Keycloak in unit tests).
- `e2e`:
  - `integration-tests` (bare marker feature; gates `tests/publish_delete.rs`).
    Without it the crate compiles to nothing, so plain `cargo test` skips it.
- `barbican`:
  - `integration-tests` (bare marker feature, so `cargo test-integration
    --workspace` resolves for every crate).
  - Depends on `common` with `auth` (normal dep) plus an additional `common`
    **dev-dependency** with `test-utils`. Cargo unifies the feature during test
    compilation, so `cargo test -p barbican` compiles Barbican's unit tests
    (which use `common::test_utils` builders + `common::MockInboxStore`)
    **without needing an explicit `--features test-utils`** — per AGENTS.md,
    tests run under plain `cargo test`.
  - The normal dependency (`auth` only) keeps `mockall`, `rsa` and `base64`
    **out of the Barbican production graph**: `MockInboxStore` is generated
    only under `cfg(any(test, feature = "test-utils"))` and `mockall` is an
    optional dependency of `common`. Check with
    `cargo tree -p barbican --edges normal`.

### Dependencies

- **MongoDB** — required for integration tests (CI provides a `mongo:8.0` service container) and at runtime.
- **Kubernetes** — required for the Citadel job executor in production.

## Architecture

Both services are coordinated around the shared `common` crate: Barbican
exposes the user-facing inbox API, and Citadel performs the protected-area
operations behind the scenes.

See detailed architecture docs:

- [Barbican Architecture](barbican/src/docs/architecture.md)
- [Citadel Architecture](citadel/src/docs/architecture.md)
- [Common Overview](common/src/docs/overview.md)

## Barbican

A user frontend for writing files to the Citadel.

MVP: An API allowing limited operations:

| Method | Path | Description |
| ------ | ---- | ----------- |
| `POST` | `/api/v1/inbox` | Create a new inbox |
| `GET`  | `/api/v1/inbox/[id]` | Get info on inbox |
| `DELETE` | `/api/v1/inbox/[id]` | Delete inbox |
| `POST` | `/api/v1/inbox/[id]/publish` | Publish inbox to data warehouse |

### Creating an Inbox

Creating an inbox takes various parameters:

* Destination (optional; a named warehouse area, default `BARBICAN_DEFAULT_DESTINATION`)
* Final data warehouse path (within the destination)
* Estimated size
* Expected lifetime of inbox
* Should data be archived via LTA?
  * If so, which sites to archive the data at

Additional metadata may be added here in the future.

> Note: if an existing inbox exists for the specified data warehouse path
> in the same destination, the new request is rejected — the fast in-process
> check returns `400`, and the unique `{destination, warehouse_path}` index
> (`uniq_destination_warehouse_path`, created at startup) turns a concurrent race or soft-deleted duplicate into a
> `409 Conflict` (P1.5/D3).

### Using an Inbox

Once an inbox has been created, files can be uploaded to it via normal methods.

An inbox is exclusive to a single user, and will not allow group writes.

### Publishing an Inbox

When all data has been uploaded to an inbox and it is ready to be moved into
the data warehouse, the publish action will instruct the Citadel to proceed.
Barbican waits until Citadel has **started** the publish job, then answers
`202` with the job id; the inbox is then `publishing`. If Citadel refuses
(e.g. its queue is full: `429`), that error is returned and the inbox is
unchanged.

The transfer itself is asynchronous and takes some time. The inbox status is
updated as it progresses.

When publishing completes, the inbox is left in the `Published` state, which
is final: `DELETE /api/v1/inbox/{id}` is allowed only from `ready` or
`failed`, so a published inbox is not deleted, automatically or through the
API. See [Barbican State Machine](barbican/src/docs/state-machine.md).

See full documentation: [Barbican Docs](barbican/src/docs/README.md)

## Citadel

Controls the protected data areas of the data warehouse. This is a backend
service that should not be called by users.

Some available operations:
1. Create a temporary inbox for new data.
2. Move data from an inbox into a protected area.
3. Delete / cleanup an inbox.
4. Inform a file catalog of the newly controlled files.
5. Inform the Long Term Archive of new data that should be archived.

Citadel provides two binaries:

- `citadel`: Long-running HTTP service.
- `citadel-job`: One-shot job executor for file transfers (uses Kubernetes in production).

See full documentation: [Citadel Docs](citadel/src/docs/README.md)

## Common Library

The `common` crate provides shared types and utilities:

- Inbox data model (`InboxDB`, `InboxStatus`, `InboxProgress`, `InboxError`)
- Storage abstraction (`InboxStore` trait)
- Error handling (`AppError`, `AppJson`)
- Infrastructure utilities (logging, metrics, shutdown signals)
- JWT/Keycloak authentication behind the `auth` feature (`AuthConfig`,
  `build_auth_state`, `auth_middleware`) — see [Authentication](common/src/docs/auth.md)

See full documentation: [Common Docs](common/src/docs/README.md)

## Configuration

Key environment variables by service:

- **Barbican**: See [Configuration](barbican/src/docs/configuration.md)
- **Citadel**: See [Configuration](citadel/src/docs/configuration.md)
- **Common**: See [Infrastructure](common/src/docs/infrastructure.md)
  (logging: `LOG_LEVEL`, `HTTP_LOG_LEVEL`, `THIRD_PARTY_LOG_LEVEL`)

### Authentication Variables

Both services load Keycloak/JWT settings through the shared parser
`common::AuthConfig::from_env_prefixed(prefix)` (decision D10), using their own
prefix `{P}` = `BARBICAN` or `CITADEL`:

| Variable | Default | Notes |
|----------|---------|-------|
| `{P}_KEYCLOAK_URL` | *(required; testing mode: `http://localhost:8080`)* | Base URL **including** any path prefix (e.g. `https://kc.example.com/auth` for Keycloak < 17); trailing `/` trimmed; `https` required outside testing mode |
| `{P}_KEYCLOAK_REALM` | `data-warehouse` | |
| `{P}_KEYCLOAK_CLIENT_ID` | `barbican` / `citadel` | Expected `aud`; requires a Keycloak audience mapper |
| `{P}_ALLOWED_ALGORITHMS` | `RS256` | Any of `RS256`, `RS384`, `RS512`, `ES256`, `ES384`, `EdDSA`; anything else is a startup error |
| `{P}_JWKS_REFRESH_SECS` | `60` | Minimum 60 |
| `{P}_JWKS_MAX_STALE_SECS` | `86400` | Last good keys usable this long while Keycloak is unreachable; ≥ refresh interval |
| `{P}_TOKEN_LEEWAY_MS` | `5000` | Maximum 60000 |
| `CI_TESTING` | unset | Any non-empty value = testing mode (localhost Keycloak default, optional/static service tokens). Unset = production mode |

Issuer is `{URL}/realms/{realm}`; JWKS is
`{URL}/realms/{realm}/protocol/openid-connect/certs`. Malformed numbers fail
startup with an error naming the variable. Full details:
[Authentication](common/src/docs/auth.md).

Service-to-service Bearer tokens (`common::ServiceTokenSource`, caller `{P}`,
peer `{Q}`; Citadel uses `CITADEL_BARBICAN_*`, Barbican `BARBICAN_CITADEL_*`):

| Variable | Notes |
|----------|-------|
| `{P}_{Q}_CLIENT_ID` | Caller's Keycloak client; client-credentials grant at the caller's realm |
| `{P}_{Q}_CLIENT_SECRET` | From the environment (Kubernetes: `env.valueFrom.secretKeyRef`); never logged |
| `{P}_{Q}_SERVICE_TOKEN_FILE` | Testing mode only; rejected in production mode |

Set ID and secret together, or the file, not both. In production mode
client credentials are required. See
[Service-to-service tokens](common/src/docs/auth.md#service-to-service-tokens).

### Upgrading

Breaking configuration changes in this release:

- **Auth variables are now service-prefixed.** Set `BARBICAN_KEYCLOAK_URL`,
  `BARBICAN_KEYCLOAK_REALM`, `BARBICAN_KEYCLOAK_CLIENT_ID`,
  `BARBICAN_ALLOWED_ALGORITHMS`,
  `BARBICAN_JWKS_REFRESH_SECS`, `BARBICAN_TOKEN_LEEWAY_MS` (and the same
  names with `CITADEL_` for Citadel). The unprefixed `KEYCLOAK_URL`,
  `KEYCLOAK_REALM`, `KEYCLOAK_CLIENT_ID`, `REQUIRED_ROLES`,
  `ALLOWED_ALGORITHMS`, `JWKS_REFRESH_SECS` and `TOKEN_LEEWAY_MS` are no
  longer read (`AuthConfig::from_env()` was removed).
- **`/auth/` is no longer appended to the Keycloak URL.** Legacy Keycloak
  (< 17) deployments must include it: `{P}_KEYCLOAK_URL=https://host/auth`.
- **The default audience changed** from `default-client` to the service name
  (`barbican` / `citadel`); set `{P}_KEYCLOAK_CLIENT_ID` if your client differs.
- **Removed variables:** `BARBICAN_KEYCLOAK_CLIENT_SECRET`,
  `CITADEL_KEYCLOAK_CLIENT_SECRET`, `BARBICAN_MONGODB_TIMEOUT_SECS`,
  `BARBICAN_MONGODB_RETRY_MAX`, `BARBICAN_INBOX_BASE_PATH` (they were unused).
  Barbican no longer fails at startup when `BARBICAN_KEYCLOAK_CLIENT_SECRET`
  is unset.
- **New variable:** `CITADEL_JOB_STATUS_POLL_INTERVAL_SECS` (default `30`,
  must be ≥ 1) sets how often Citadel polls Kubernetes job status.
- **Service-to-service credentials (new).** Set `CITADEL_BARBICAN_CLIENT_ID` /
  `CITADEL_BARBICAN_CLIENT_SECRET` (Citadel → Barbican) and
  `BARBICAN_CITADEL_CLIENT_ID` / `BARBICAN_CITADEL_CLIENT_SECRET`
  (Barbican → Citadel). Secrets are read from environment variables; in
  Kubernetes, inject them from Secrets. In production mode they are
  required, and both services fail startup if they are missing.
- **`BARBICAN_CITADEL_SERVICE_TOKEN_FILE` is now development-only** and is
  rejected at startup in production mode.
- **Keycloak setup.** Add audience mappers so each caller's token contains the
  peer's client ID in `aud` (`citadel` client → `barbican`, `barbican` client
  → `citadel`), and grant the `barbican` service account the Citadel client
  role `write`.
- **New Barbican role `citadel` (required).** Barbican's internal
  `*/{start,progress,complete,failure}` routes now require the Barbican client
  role `citadel` (or `admin`); previously any valid token was accepted, so any
  Barbican user could rewrite inbox state. Create the `citadel` client role
  on the `barbican` client and grant it **only** to Citadel's service account
  (`CITADEL_BARBICAN_CLIENT_ID`). Without it, every Citadel → Barbican call
  gets `403` and no create, publish or delete can complete. The role name is
  fixed; there is no variable for it.
- **Job routes.** `POST /api/v1/job/callback` and `/api/v1/job/progress` now
  accept either a Bearer JWT with Citadel `admin` or (with no
  `Authorization` header) the signed request + timestamp + nonce sent by
  `citadel-job` (see **Each job signs with its own key** below). Previously
  the JWT layer rejected `citadel-job` callbacks.
- **Malformed numbers fail startup.** Barbican
  (`BARBICAN_CITADEL_API_TIMEOUT_SECS`, `BARBICAN_CITADEL_API_RETRY_MAX`,
  `BARBICAN_PROMETHEUS_PORT`) and the `citadel-job` pod
  (`CITADEL_TRANSFER_PARALLELISM`, `CITADEL_TRANSFER_CHUNK_SIZE_MB`,
  `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS`) now exit with an error naming the
  variable instead of silently using the default.
- **New `CITADEL_MONGODB_INBOX_COLLECTION` (default `inboxes`).** Citadel
  now reads the inbox collection named here instead of a hard-coded
  `inboxes`. If you set `BARBICAN_MONGODB_INBOX_COLLECTION`,
  set this to the same value.
- **Production mode by default; `PRODUCTION` removed.** Services run in
  production mode unless `CI_TESTING` is set (any non-empty value), which
  allows a missing Keycloak URL (localhost default) and missing/static
  service tokens. `*_KEYCLOAK_URL` is therefore required in deployments. Also
  new startup errors: empty realm/client ID, unknown `*_ALLOWED_ALGORITHMS`,
  malformed service URLs, `0` for Citadel's transfer/interval settings, an
  unknown `CITADEL_JOB_EXECUTOR`, and (Kubernetes executor) a missing
  `CITADEL_KUBE_CALLBACK_BASE_URL` (replaces the hard-coded
  `citadel.citadel.svc` callback host).
- **Kubernetes >= 1.26; no retry of failed runs.** Jobs use
  `backoffLimit: 0` with a `podFailurePolicy`: a pod stopped by the cluster
  (drain, eviction, preemption, node loss) is replaced and the job continues
  automatically (up to 3 times); a failed run is never repeated. The
  Kubernetes executor requires `CITADEL_INBOX_ATOMIC_TRANSFER=true`, and
  `warehouse_path` may not contain `.citadel-`.
- **Job cancel is a request.** `POST /api/v1/job/{job_id}/cancel` now
  returns `202` with `cancelling` (was `200` with `cancelled`) and accepts
  `running` jobs, and `queued` jobs stuck for over 5 minutes (the poller also
  cancels those itself). The job is stopped (Kubernetes pods are deleted,
  the mock process gets SIGTERM), reports its own outcome, and Barbican is
  told (`*_failure` code `cancelled`), so the inbox no longer stays
  `publishing`/`deleting`. New `CITADEL_JOB_CANCEL_GRACE_SECS` (default 60).
- **Callback nonces fixed.** Nonce dates are now stored as BSON dates, so
  the TTL index finally removes old rows, and a unique index on `nonce` makes
  lookups indexed and replay rejection atomic. Citadel exits at startup if it
  cannot create these indexes.
- **Callback secret required.** Citadel exits at startup if
  `CITADEL_JOB_CALLBACK_SECRET_FILE` is missing, unreadable or empty (any
  executor). Previously job callbacks were accepted without any secret check
  in that case. The secret stays in Citadel: it is the master from which
  per-job keys are derived (see **Each job signs with its own key** below).
- **Kubernetes job storage (required).** Job pods now mount the inbox and
  warehouse storage at Citadel's own base paths instead of an empty scratch
  volume. Describe both volumes in `CITADEL_KUBE_JOB_VOLUMES_FILE` (see
  **External symlinks only into allowed roots** below; ReadWriteMany, backed
  by the same storage Citadel mounts) and make `CITADEL_INBOX_BASE_PATH` / `CITADEL_PROTECTED_BASE_PATH`
  absolute (both later changed by **Destinations and a volume catalog**
  below). With `CITADEL_JOB_EXECUTOR=kubernetes`, Citadel exits at startup
  otherwise. Previously every Kubernetes publish and delete failed.
- **Publish writes to the inbox's `warehouse_path`.** Data now lands at
  `{CITADEL_PROTECTED_BASE_PATH}/{warehouse_path}` (now `{destination
  path}/{warehouse_path}`, see **Destinations** below), the path Barbican, catalog
  and LTA are told; previously it went to `<protected>/<inbox_id>`.
  `warehouse_path` may contain only plain segments (no `.`/`..`), and Barbican
  stores it canonically (`/a/b`). Existing inboxes with a non-conforming path
  get `400 invalid_publish_parameters` on publish.
- **Publish no longer cancels itself.** The metadata bail-out poll
  looked the inbox up by a string id that never matched, and cancelled every
  publish as soon as MongoDB was reachable. It now uses the `ObjectId`, and
  only a confirmed status change cancels a transfer.
- **Compensation.** When a create/publish/delete fails after Barbican's
  `*/start` transition (storage error, executor submission failure, Barbican
  rejecting the completing transition), Citadel calls Barbican's
  `*/failure` so the inbox becomes `failed` instead of staying
  `creating`/`publishing`/`deleting`; for publish/delete it also marks the
  job `failed` so it leaves the in-flight quota. Compensation is best-effort
  and the original error is still returned.
- **Inbox ownership (required).** Every inbox now has an owner, and the
  inbox directory belongs to that user ([DESIGN_GOALS](DESIGN_GOALS.md) F11):
  - *Keycloak*: user tokens must carry `preferred_username` and the user's
    numeric uid and gid (LDAP *User Attribute* mappers; claims `uidNumber` /
    `gidNumber`, or set `BARBICAN_UID_CLAIM` / `BARBICAN_GID_CLAIM`). Ids
    outside `BARBICAN_MIN_UID`..=`BARBICAN_MAX_UID` (default 1000..=65533)
    and the reserved ids (`nobody`, `(uid_t)-1`) are refused. Without them
    users cannot create inboxes (`403`). Usernames and ids must be read-only
    for users (a read-only LDAP federation): ownership is matched on the
    username.
  - *API*: users see and act only on their own inboxes; others get `404`.
    `admin` sees all and may filter lists with `?owner=`.
  - *Citadel pod*: run as the service uid/gid (`CITADEL_SERVICE_UID` /
    `_GID`, default 1000) with `allowPrivilegeEscalation: true` and
    capabilities `drop: [ALL]`, `add: [CHOWN]`; mount a ConfigMap at
    `/etc/citadel/mkinbox.conf` with `inbox_base = <CITADEL_INBOX_BASE_PATH>`.
    The image installs the setuid helper `citadel-mkinbox`; Citadel refuses
    to start if it is missing or not setuid root. Make the inbox base owned
    by the service uid with mode `0711`.
  - *Job pods*: a `take-ownership` init container (uid 0, `CHOWN` +
    `FOWNER` + `DAC_READ_SEARCH`) runs before each publish/delete; the job namespace's
    Pod Security admission must allow it. Job pods no longer set `fsGroup`.
  - *Storage*: clients must be able to chown (CephFS). NFS with
    `root_squash` is not supported.
  - *Behaviour*: a publish fails with `foreign_owner`, `hard_link`,
    `special_file` or `invalid_file_name` if the inbox holds files of another
    user, hard-linked files, FIFOs/sockets/devices, or names that are not
    UTF-8 or contain control characters. The `chmod 555` inbox lock is gone.
  - *Development/CI*: `CITADEL_INBOX_OWNERSHIP=off` (only with `CI_TESTING`)
    skips the chown steps.
- **Roles are fixed per route; `{P}_REQUIRED_ROLES` removed.** Both
  services now check roles only in the router: `GET` routes accept `read` or
  `write`, create/publish/delete accept `write` only, Citadel's cancel only
  `admin` (`admin` always passes). Previously one configurable list guarded
  all user routes, and Barbican's handlers never checked for `write`, so a
  `read`-only user could create, publish and delete inboxes. Remove
  `BARBICAN_REQUIRED_ROLES` / `CITADEL_REQUIRED_ROLES` from deployments:
  setting either is now a startup error. Users who only hold `read` lose
  write access, as documented.
- **`https` required for service URLs in production.** `{P}_KEYCLOAK_URL`,
  `BARBICAN_CITADEL_API_URL`, `CITADEL_BARBICAN_API_URL` and (Kubernetes)
  `CITADEL_KUBE_CALLBACK_BASE_URL` must use `https` unless `CI_TESTING` is
  set; there is no override, `http://localhost` included. Point them at the
  services' TLS gateway domains (the `http://citadel:8081` /
  `http://barbican:8080` defaults now only work in testing mode), and let
  job pods reach Citadel's gateway in the network policies. HTTP clients no
  longer follow redirects.
- **Warehouse paths may not nest with open inboxes.** Creating an inbox is
  refused (`400`) when its `warehouse_path` is above or below the path of
  another inbox that is not yet published or deleted, or above a published
  one. Paths under a published dataset are allowed (by any user); a path
  that was ever used stays taken. See Barbican architecture decision 14.
- **Destinations and a volume catalog (breaking).** The warehouse is split
  into named destinations. Barbican: `BARBICAN_DESTINATIONS` and
  `BARBICAN_DEFAULT_DESTINATION` (both default `warehouse`); `POST
  /api/v1/inbox` takes an optional `destination` (absent: the default; the
  resolved name is stored), and path uniqueness and nesting apply per
  destination (index `{destination, warehouse_path}`). Citadel refuses an
  unknown destination at create and publish (`400`), so both services must
  list the same names. `CITADEL_KUBE_JOB_VOLUMES_FILE` has a **new format**
  that replaces the old one (inline `inbox`/`protected` sources and
  `link_sources` with `mount_path`/`source` are refused): a volume catalog
  `volumes: {name: {mount_path, source}}` plus places `inbox: {path,
  volumes}` (`path` must equal `CITADEL_INBOX_BASE_PATH`), `destinations:
  {name: {path, volumes}}` and `link_sources: [{path, volumes}]`; a
  `hostPath` source must set `"type": "Directory"`. A job mounts the inbox
  and its own destination read-write, link-only volumes read-only, and no
  other destination. The mock executor uses `CITADEL_DESTINATIONS=name=/path,...`
  (default `warehouse=./data/protected`; an error together with the volumes
  file). `CITADEL_PROTECTED_BASE_PATH` is no longer a service setting: the
  executor sets it per job to the job's destination path; remove it from
  deployments. Symlinks may now point into a destination listed as a link
  source; any path component containing `.citadel-` is refused. **Not
  checked**: volume sources may overlap (a link source on a `hostPath` of
  `/data` would expose inboxes and destinations), and read-only mounts are
  not recursive (needs Kubernetes >= 1.30); `hostPath` also needs the job
  namespace's Pod Security exemption, and the Citadel pod must mount every
  catalog volume at its mount path. See
  [Citadel architecture decision 28](citadel/src/docs/architecture.md#28-destinations-and-a-volume-catalog).
- **External symlinks only into allowed roots; job volumes from a file
  (required with Kubernetes).** `CITADEL_INBOX_ALLOW_EXTERNAL_SYMLINKS`,
  `CITADEL_KUBE_INBOX_PVC` and `CITADEL_KUBE_PROTECTED_PVC` are removed;
  setting any of them is a startup error. Job pod volumes now come from
  `CITADEL_KUBE_JOB_VOLUMES_FILE`, a JSON file (for example a ConfigMap
  mounted into the Citadel pod) in Kubernetes' volume schema, limited to
  `hostPath`, `nfs`, `persistentVolumeClaim`, `cephfs` and `csi`. (The
  file's format was later replaced by the volume catalog of **Destinations
  and a volume catalog** above.)
  A symlink pointing outside the inbox is published only if its target is
  under an allowed root (and not under the inbox base, `/etc/citadel` or
  `/run/citadel`; the warehouse was forbidden too until destinations): the `link_sources` paths
  (mounted read-only in job pods) with Kubernetes, or
  `CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS` (comma-separated absolute paths)
  with the mock executor. No roots: every external symlink is refused.
  **There is no owner check**: anything under a root that the service
  account can read can be published by any user who links to it, so list
  only roots whose content every inbox owner may publish. See
  [Citadel architecture decision 27](citadel/src/docs/architecture.md#27-external-symlinks-only-into-allowed-roots-job-volumes-from-a-file).
- **A byte limit per publish (required).** Set
  `CITADEL_INBOX_MAX_TOTAL_BYTES` (bytes one publish may write); Citadel
  refuses to start without it in production. An inbox's declared `size` is
  now a limit too: a publish may write at most `size` + 10 %
  (`CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT`) when `size` is not `0`.
  Exceeding either fails the publish with `max_total_bytes_exceeded` or
  `declared_size_exceeded` (forwarded to Barbican). See Citadel architecture
  decision 26.
- **Job pods no longer talk to MongoDB.** `citadel-job` used to receive
  Citadel's `CITADEL_MONGODB_URI` (with credentials) in its plain pod
  environment for the publish bail-out poll. Citadel now makes that decision
  when the job reports progress, and answers `stop: true` in the
  `POST /api/v1/job/progress` response. `CITADEL_JOB_METADATA_POLL_INTERVAL_SECS`
  is removed; the bail-out now runs on `CITADEL_PROGRESS_UPDATE_INTERVAL_SECS`
  (default 30 s, was 15 s). Job pods need no network path to MongoDB.
- **Each job signs with its own key.** Job pods used to share one callback
  secret, so any job could settle any other job. Citadel now derives a key
  per job from `CITADEL_JOB_CALLBACK_SECRET_FILE` (the master, which never
  leaves Citadel) and puts it in a per-job Secret `citadel-job-{job_id}-key`,
  mounted at `/etc/citadel/job-key` and read via `CITADEL_JOB_KEY_FILE`.
  `citadel-job` signs every callback and progress request with
  `X-Citadel-Signature: v1=<hex>` (HMAC over method, path and body); the
  `X-Callback-Secret` header is gone. Remove `CITADEL_KUBE_CALLBACK_SECRET`
  and the shared Secret in the job namespace; the job no longer reads
  `CITADEL_CALLBACK_SECRET_FILE` / `CITADEL_CALLBACK_SECRET`. Grant Citadel's
  service account `create`, `patch` and `delete` on `secrets` in
  `CITADEL_KUBE_NAMESPACE`. The error code `invalid_callback_secret` is now
  `invalid_callback_signature`. Rotating the master invalidates running
  jobs' keys; the poller settles those jobs. See
  [architecture decision 25](citadel/src/docs/architecture.md#25-each-job-signs-its-requests-with-its-own-key).

## Testing

- Unit tests: `cargo test`
- `common` alone: `cargo test -p common` (add `--features test-utils` for the auth tests)
- Integration tests: `cargo test-integration` (alias defined in `.cargo/config.toml`; requires MongoDB)
- Integration tests for one crate: `cargo test -p common --features integration-tests`
  (`integration-tests` implies `test-utils` in `common`)
- Test utilities and `MockInboxStore`: available in `common` only under
  `cfg(test)` or with the `test-utils` feature

See [Testing Guide](common/src/docs/testing.md).

## CI/CD

The CI pipeline (`.github/workflows/ci.yaml`) runs:
`cargo machete`, `cargo fmt -- --check`, `cargo clippy -- --deny warnings`,
`cargo verify-project`, `cargo doc --no-deps`, `cargo build`,
`cargo check -p common --no-default-features`, `cargo test -p common`,
`cargo test-integration`, and `cargo tarpaulin`
(with a `mongo:8.0` service container for tests).

## Health & Readiness Endpoints

| Service | Health | Readiness |
|---------|--------|-----------|
| Barbican | `GET /health` | `GET /ready` |
| Citadel | `GET /health` | `GET /ready` |

## Contributing

See [AGENTS.md](AGENTS.md) for development conventions.

## Additional Resources

- [Barbican Design Plan](barbican/src/docs/01-design-plan.md)
- [Barbican Completion Report](barbican/src/docs/02-completion-report.md)
- [Barbican State Machine](barbican/src/docs/state-machine.md)
- [Citadel State Machine](citadel/src/docs/state-machine.md)
- [Citadel Recursive Transfer](citadel/src/docs/recursive-transfer.md)
- [Citadel Security Considerations](citadel/src/docs/security-considerations.md)
- [Citadel Symlink Limitations](citadel/src/docs/symlink-limitations.md)
- [Common Data Model](common/src/docs/models.md)
- [Common Authentication (D10)](common/src/docs/auth.md)
