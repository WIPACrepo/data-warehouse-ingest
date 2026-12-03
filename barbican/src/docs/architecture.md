# Barbican Architecture

This document describes the system architecture, component relationships, and module structure of the Barbican service.

## Table of Contents

- [System Overview](#system-overview)
- [High-Level Architecture](#high-level-architecture)
- [Component Flow](#component-flow)
- [Module Structure](#module-structure)
- [Data Flow](#data-flow)
- [Key Design Decisions](#key-design-decisions)

---

## System Overview

**Barbican** is the user-facing frontend service in the data warehouse ingestion system. It serves as the API gateway for managing inbox metadata and orchestrating data ingestion operations with the Citadel backend.

### Primary Responsibilities

1. **Inbox Metadata Management**: CRUD operations for inbox records in MongoDB
2. **State Machine Orchestration**: Managing inbox lifecycle through well-defined states
3. **Authentication & Authorization**: JWT validation and role-based access control
4. **Citadel Coordination**: Automatically triggering backend operations
5. **Progress Tracking**: Receiving and persisting updates from Citadel

---

## High-Level Architecture

```
+-------------+      JWT      +-------------+
|  External   | ------------> |  Barbican   |
|  Clients    |               |  (Frontend) |
+-------------+               +------+------+
                                  |       ^
           JWT, Citadel `write` role  |       |  JWT, Barbican `citadel` role
           (create/publish/delete)    v       |  (*/start, progress, complete, failure)
                              +-------------+
                              |  Citadel    |
                              |  (Backend)  |
                              +------+------+
                                     |
        +----------------------------+----------------------------+
        |                            |                            |
        v                            v                            v
+-------------+              +-------------+              +-------------+
|  MongoDB    |              |  POSIX      |              |  K8s Job    |
|  (inboxes)  |              |  Storage    |              |  Executor   |
|  (shared)   |              |  (Citadel)  |              |  (Citadel)  |
+-------------+              +-------------+              +-------------+
```

### Architecture Principles

- **Separation of Concerns**: Barbican handles metadata and API; Citadel handles physical operations
- **Shared Data Model**: Both services use the same MongoDB inbox collection
- **Action-Based API**: State transitions triggered by actions, not direct state updates
- **Automatic Orchestration**: External clients only interact with Barbican; Citadel is triggered transparently
- **Optimistic Concurrency**: Version-based locking prevents race conditions

---

## Component Flow

### Typical Inbox Creation Flow

1. **External Client** → Creates inbox metadata via Barbican API (with JWT auth)
2. **Barbican** → Validates request, creates inbox record with status `Active`
3. **Barbican** → Automatically triggers Citadel create operation (Bearer service token)
4. **Citadel** → Creates physical directory structure
5. **Citadel** → Reports progress back to Barbican via `/create/progress`
6. **Citadel** → Calls Barbican's `/create/complete` or `/create/failure` endpoint
7. **Barbican** → Updates inbox state in MongoDB
8. **External Client** → Can query inbox status at any time via `/api/v1/inbox/{id}`

### Key Interactions

| Interaction | Direction | Protocol | Auth |
|-------------|-----------|----------|------|
| Client → Barbican | External | HTTP/REST | JWT (user roles) |
| Barbican → Citadel | Internal | HTTP/REST | Bearer JWT from Keycloak client-credentials (`BARBICAN_CITADEL_CLIENT_ID`/`_SECRET`); `aud` must contain `citadel`, role `write` |
| Citadel → Barbican | Internal | HTTP/REST | Bearer JWT from Keycloak client-credentials (`CITADEL_BARBICAN_CLIENT_ID`/`_SECRET`); `aud` must contain `barbican`, Barbican role `citadel` (or `admin`) — decision 12 |
| Barbican → MongoDB | Internal | MongoDB Wire | Native auth |
| Citadel → MongoDB | Internal | MongoDB Wire | Native auth |

---

## Module Structure

```
barbican/src/
├── main.rs                  # Application entry point, server startup, metrics server
├── lib.rs                   # Library exports, router configuration, AppState
├── config.rs                # Service env config (no auth fields; auth = common::AuthConfig, D10)
├── db.rs                    # ensure_inbox_indexes (unique warehouse_path, P1.5)
├── metrics.rs               # BarbicanMetrics (inboxes_total gauge, api_requests counter, P4.3)
│
├── clients/                 # External service clients
│   ├── mod.rs               # Module exports
│   └── citadel.rs           # CitadelClient: triggers on Citadel /create|publish|delete
│
├── handlers/                # HTTP request handlers
│   ├── mod.rs               # Module exports
│   ├── create_inbox.rs      # POST /api/v1/inbox (202 envelope)
│   ├── get_inbox.rs         # GET /api/v1/inbox/{id}
│   ├── list_inboxes.rs      # GET /api/v1/inbox (pagination envelope, offset)
│   ├── delete_inbox.rs      # DELETE /api/v1/inbox/{id} (waits for Citadel; 202 + job_id)
│   ├── publish_inbox.rs     # POST /api/v1/inbox/{id}/publish (waits for Citadel; 202 + job_id)
│   ├── trigger.rs           # Synchronous publish/delete trigger, detached (D-B1.2/D-B1.3)
│   ├── health.rs            # GET /health
│   ├── ready.rs             # GET /ready (pings MongoDB via InboxStore::ping)
│   └── transition/          # Internal action endpoints (called only by Citadel)
│       ├── mod.rs           # apply_versioned_update (P1.1), check_start_replay (D-B1.4), apply_trigger_failure (create, D2)
│       ├── create.rs        # /create/start, /progress, /complete, /failure
│       ├── publish.rs       # /publish/start, /progress, /complete, /failure
│       └── delete.rs        # /delete/start, /progress, /complete, /failure
│
├── middleware/              # Re-exports (auth lives in common::auth)
│   └── mod.rs               # Re-exports common::auth_middleware
│
├── test_utils/              # Test utilities (cfg(test))
│   ├── mod.rs               # create_test_state, test_auth_state; re-exports common::test_utils
│   └── citadel_stub.rs      # Stub Citadel for handler tests
│
└── tests/                   # Unit/integration tests
    ├── mod.rs               # Test module exports
    ├── main_tests.rs        # Health endpoint tests
    ├── metrics_tests.rs     # Barbican metrics tests (P4.3)
    ├── config_tests.rs      # Config defaults, overrides, malformed-number errors
    ├── citadel_client_tests.rs # CitadelClient service token: Bearer sent, 401 refresh/retry
    ├── integration_tests.rs # Handler tests
    └── handlers/            # Per-handler tests (incl. ready_tests.rs: /ready ping 200/503)
```

### Shared Library (common crate)

Barbican depends on the `common` workspace library which provides:

- **Data Models**: `InboxDB`, `InboxStatus`, `InboxProgress`, `InboxError`
- **Traits**: `InboxStore` for database abstraction
- **Implementations**: `MongoInboxStore` for MongoDB operations
- **Error Types**: `AppError` unified error handling
- **Utilities**: Logging, shutdown signals, JSON response wrappers

---

## Data Flow

### Request Processing Pipeline

```
HTTP Request
    ↓
┌─────────────────────────────────────┐
│  Axum Router                        │
│  - Route matching                   │
│  - Method validation                │
└─────────────────────────────────────┘
    ↓
┌─────────────────────────────────────┐
│  Auth Middleware                    │
│  - JWT extraction                   │
│  - Signature validation             │
│  - Role verification                │
└─────────────────────────────────────┘
    ↓
┌─────────────────────────────────────┐
│  Handler Function                   │
│  - Request parsing                  │
│  - Business logic                   │
│  - State validation                 │
└─────────────────────────────────────┘
    ↓
┌─────────────────────────────────────┐
│  InboxStore (MongoDB)               │
│  - Optimistic locking               │
│  - Atomic updates                   │
└─────────────────────────────────────┘
    ↓
HTTP Response
```

### State Transition Flow

Two kinds of request change inbox state:

```
Citadel → Barbican  (*/start, */progress, */complete, */failure)
    ↓
  Validate current state (+ job_id; */start is idempotent, D-B1.4)
    ↓
  Versioned update: set state, version + 1, timestamps  (409 on conflict)
    ↓
  200 + updated inbox


Client → Barbican  (POST /inbox/{id}/publish, DELETE /inbox/{id})
    ↓
  Read-only fast checks (no write)
    ↓
  Trigger Citadel and wait (spawned task, D-B1.2/D-B1.3)
    │        └─ Citadel calls back publish/start or delete/start (above)
    ↓
  202 + job_id, or Citadel's error passed through (inbox unchanged)
```

Create (`POST /inbox`) inserts the inbox as `active`, triggers Citadel
without waiting (D2), and returns 202.

---

## Key Design Decisions

### 1. Action-Based API

**Decision**: State transitions are triggered by actions (e.g., `/create/complete`) rather than direct state updates (e.g., `PUT /inbox/{id}/status`).

**Rationale**:
- Ensures business logic validation happens in Barbican
- Prevents invalid state transitions
- Provides clear audit trail of operations
- Aligns with event-driven architecture

### 2. Shared MongoDB Collection

**Decision**: Barbican and Citadel share the same inbox collection in MongoDB.

**Rationale**:
- Single source of truth for inbox state
- Citadel can read inbox metadata directly
- Barbican owns all writes (enforced by API design)
- Eliminates need for data synchronization

### 3. Automatic Citadel Triggers

**Decision**: Barbican automatically triggers Citadel operations for inbox lifecycle events.
Create is fire-and-forget (D2); publish and delete wait for Citadel (see 10).

**Rationale**:
- External clients only need to interact with one service
- Ensures consistent orchestration
- Reduces client complexity

### 4. Optimistic Locking

**Decision**: All state transitions use version-based optimistic locking.

**Rationale**:
- Prevents concurrent modification conflicts
- Simpler than pessimistic locking (no distributed locks)
- Detects race conditions between Barbican and Citadel
- Returns 409 Conflict on version mismatch

### 5. Unified Action Terminology

**Decision**: All operations follow the pattern: `start` → `progress` → `complete`/`failure`.

**Rationale**:
- Consistent API design across create/publish/delete
- Easier to understand and document
- Simplifies handler implementation
- Clear semantic meaning for each action

### 6. JWT Service Account for Citadel

**Decision**: Citadel authenticates to Barbican using a service account JWT,
obtained by Keycloak client-credentials (`CITADEL_BARBICAN_CLIENT_ID`/
`_CLIENT_SECRET`) and refreshed by `common::ServiceTokenProvider`. (Earlier
Citadel sent no token, so every state-transition call was rejected.)

**Rationale**:
- Consistent authentication mechanism
- State-transition endpoints gated by the generic auth layer on a dedicated
  `citadel` role (decision 12)
- Audit trail of Citadel operations
- No special authentication paths needed

### 7. Shared, Prefixed Auth Configuration (D10)

**Decision**: Keycloak/JWT settings are parsed by
`common::AuthConfig::from_env_prefixed("BARBICAN")`, not by Barbican's
`Config`. `main.rs` loads them before connecting to MongoDB and exits on
error; `serve(client, config, auth_config, citadel_token)` builds the
middleware state with `common::build_auth_state(&auth_config, "barbican")` and
passes it to `AppState::new(store, config, auth_state, citadel_token)`.

**Rationale**:
- Every service validates JWTs identically (one parser, one validator)
- Each service keeps its own namespace (`BARBICAN_*`), fixing the earlier bug
  where the documented `BARBICAN_*` names were ignored and the unprefixed
  `KEYCLOAK_*` names were what was actually read
- Misconfiguration fails at startup with a message naming the variable,
  instead of panicking inside `AppState::new`

See [Configuration](configuration.md#keycloak-authentication).

### 8. Refreshing Service Token for Citadel

**Decision**: Barbican obtains its Citadel Bearer token with a Keycloak
client-credentials grant (`BARBICAN_CITADEL_CLIENT_ID` + a secret from the
`BARBICAN_CITADEL_CLIENT_SECRET` environment variable) through the shared
`common::ServiceTokenProvider`, which caches the token, refreshes it 30 s
before expiry (capped at half the lifetime) and is invalidated after a 401
so the call is retried once. `main.rs` loads the source with
`ServiceTokenSource::from_env("BARBICAN", "CITADEL", &auth_config)`; `serve`
wraps it in an `Arc<ServiceTokenProvider>` passed to `CitadelClient::new`.

**Rationale**:
- The previous design read `BARBICAN_CITADEL_SERVICE_TOKEN_FILE` once at
  startup, so every trigger failed with 401 once that token expired.
- The same mechanism serves Citadel → Barbican, so both directions behave
  identically.
- A secret in an environment variable maps directly to a Kubernetes Secret
  (`env.valueFrom.secretKeyRef`); rotation is a pod restart.
- The static token file remains for development only (re-read on every
  refresh) and is rejected in production mode (unless `CI_TESTING` is set).

See [Configuration](configuration.md#citadel-service-token).

### 9. Strict Service Configuration

**Decision**: `Config::default()` holds literal defaults and reads no
environment; `Config::from_env()` overlays `BARBICAN_*` variables via
`Config::from_lookup`, and a malformed `BARBICAN_CITADEL_API_TIMEOUT_SECS`,
`BARBICAN_CITADEL_API_RETRY_MAX` or `BARBICAN_PROMETHEUS_PORT` is a startup
error naming the variable (`main.rs` logs it and exits 1).

**Rationale**: a typo previously fell back to the default silently; tests
can build a `Config` without being affected by the process environment.

### 10. Citadel Owns the Start of Every Operation (D-B1.1–D-B1.4)

**Decision**:
- **D-B1.1** Only Citadel moves an inbox into `creating`, `publishing` or
  `deleting`, by calling `*/start`. Barbican's user handlers never write
  these states.
- **D-B1.2** Publish and delete wait for Citadel: Barbican returns Citadel's
  outcome (202 + `job_id`, or its 404/409/422/429/503; 502 when Citadel cannot
  be reached). The *transfer* stays asynchronous; only "the job has started"
  is synchronous. This replaces the D2 fire-and-forget pattern for publish and
  delete; create keeps D2.
- **D-B1.3** The Citadel call runs in a spawned task that Barbican awaits, so
  a client disconnect (which drops the handler future) cannot cut it off
  part-way.
- **D-B1.4** `*/start` is idempotent for the same `job_id` (200, no write);
  a different job gets 409.

**Rationale**:
- Barbican used to set `publishing`/`deleting` before triggering Citadel,
  whose `*/start` then required `ready` and returned 422: every publish and
  delete started through Barbican failed. One owner per state
  change removes the conflict, and matches create, where the inbox already
  waited in `active` for Citadel's `create/start`.
- With a synchronous trigger, a full Citadel queue (429) or a refusal
  reaches the user, and the inbox stays as it was. Under fire-and-forget the
  user got 202 and the inbox was then marked `failed`, which for publish is
  permanent.
- Idempotent `*/start` lets Citadel safely resend after a timeout.

**Rejected alternative**: let `*/start` also accept `publishing`/`deleting`
while no job is recorded. Two writers for one state change, a temporary 429
would still make the D2 fallback mark the inbox `failed`, and the stale
`current_job_id` kept by that fallback would block a later delete.

See [Citadel Integration](citadel-integration.md#who-changes-the-inbox-state-d-b11)
and [State Machine](state-machine.md#who-changes-the-state).

### 11. Shared Wire Types (D-B1.5)

**Decision**: Every JSON body sent between Barbican and Citadel is defined
once in `common::api` and used by both sides (request and response types for
the triggers and the `*/{start,progress,complete,failure}` actions, and the
`ErrorBody` every error uses).

**Rationale**: Each service used to define its own copy. Barbican's copy of
Citadel's trigger response (`{job_id, message}`) matched nothing Citadel
sent, so every successful trigger failed to parse, and a stub
in the unit tests hid it. A shared type makes such a mismatch a compile
error; contract tests in `common` pin the JSON format. See
[common: API wire types](../../../common/src/docs/api.md).

### 12. Dedicated `citadel` Role for the Internal Routes

**Decision**: The 12 internal `*/{start,progress,complete,failure}` routes
require the Barbican client role `citadel` (`barbican::INTERNAL_ROLE`) or
`admin`. Only Citadel's service account is granted `citadel`. The role name
is fixed in code, like `admin`, and grants nothing on the user API.

This replaces D9's "any valid Bearer token" rule for these routes. The
shared `common::auth_middleware` now fails closed: an empty role list admits
`admin` only.

**Rationale**: Keycloak puts `barbican` in `aud` for every user with any
Barbican role, and the internal routes share the public listener. Under D9 an
ordinary `read` user could call `publish/complete` and fabricate inbox state
. A role reuses the existing middleware and needs no
deployment change.

**Rejected alternative**: a separate, cluster-internal listener. It would
need a second port and network policy, and protects nothing if the network
is misconfigured. It can still be added later as defence in depth.

**Not covered**: `admin` users can still call these routes directly, by
design (operator repair). Keycloak role assignment is the trust boundary:
granting `citadel` to anything other than Citadel's service account reopens
the internal routes to it.

### 13. Inbox Ownership (DESIGN_GOALS F11)

**Decision**: Every inbox has an owner, `InboxDB.owner { username, uid,
gid }`, taken from the creating token: `preferred_username` plus the numeric
POSIX ids in the claims named by `BARBICAN_UID_CLAIM` / `BARBICAN_GID_CLAIM`
(defaults `uidNumber` / `gidNumber`, from a Keycloak LDAP mapper). The
request body cannot set it. Access rules, all in
`handlers/ownership.rs`:

| Who | Get / publish / delete | List |
|-----|------------------------|------|
| Owner (`preferred_username` = `owner.username`) | yes | own inboxes |
| `admin` | any inbox | all, or `?owner=` |
| Anyone else | `404 inbox_not_found` | own inboxes; `?owner=` is `403` |

A token without a username, or without valid uid/gid claims (missing, not a
number, below `BARBICAN_MIN_UID`), cannot create an inbox (`403`).

**Rationale**:

- *Username, not `sub`*: the owner must map to a POSIX account, because
  Citadel makes the inbox directory owned by `uid:gid`; the username is the
  same name the user has on the storage.
- *uid/gid from the token*: no user lookup (LDAP/NSS) inside the services;
  Keycloak, usually LDAP-backed already, is the one source.
- *404 for non-owners*: does not confirm that another user's inbox id
  exists, and is the answer the user would get for a wrong id anyway.
- *One loader* (`load_owned_inbox`) for every per-inbox handler, so a new
  handler cannot forget the check.
- *Minimum id*: keeps a mis-mapped token from making root (0) or a system
  account the owner of a directory.

**Not covered**: the owner is fixed at creation; there is no transfer or
sharing. `admin` acts on any inbox by design (operator repair). Barbican
compares usernames only; filesystem ownership is Citadel's part (Citadel
architecture, "Inbox ownership on the storage").

---

### 14. Warehouse Path Nesting

**Decision**: paths are first come, first served (no namespaces). At create,
`common::warehouse::conflict_filter(destination, path)` refuses a
`warehouse_path` when another inbox **of the same destination**

- has the **same** path, in any status (a path is never reused; the unique
  index also enforces this);
- is **open** (any status but `published`/`deleted`; `failed` still holds its
  path) and its path is **above or below** the new one;
- is **published** and its path is **below** the new one (the new publish
  could never commit: Citadel refuses a non-empty destination).

A path **below a published** dataset is allowed: adding sub-directories to a
published tree later (e.g. new runs) is intended, by any user. A path below
or above a **deleted** inbox is allowed.

All rules apply **within one destination** (a named warehouse area, Citadel
architecture decision 28): the same `warehouse_path` in two destinations is
two different directories and never conflicts. The inbox's destination is
the resolved name stored at create (`BARBICAN_DEFAULT_DESTINATION` when the
request names none).

**Rationale**: before, only the exact string was unique. Two open inboxes
could be nested, so whichever published second either failed at commit or
(if it was the inner one) wrote into the other's tree while that inbox was
still open; a user could also block a dataset's publish by claiming a path
inside it first. Allowing nesting under published data is an explicit
product choice; namespaces (per group from a token claim, or admin-managed
prefixes) were considered and not adopted.

**Implementation**: one `find_one` with `$or` of an exact match, `$in` over
the ancestors, and an anchored prefix regex with every ASCII
non-alphanumeric character escaped, all scoped to the destination (they use
the `{destination, warehouse_path}` index).

**Not atomic**: two concurrent creates of nested paths can both pass the
check (a unique index cannot express prefixes). The consequences stay inside
the policy: if the outer one publishes second it fails at commit (non-empty
destination), and if the inner one publishes second its data lands under a
published dataset, which is allowed. Exact duplicates still get `409` from
the unique index.

## Scalability Considerations

### Horizontal Scaling

- **Stateless Design**: Barbican instances can be scaled horizontally
- **Shared MongoDB**: All instances connect to the same database
- **Citadel Communication**: HTTP-based, works across instances
- **JWT Validation**: JWKS cached locally, refreshed periodically

### Performance Optimizations

- **JWKS Caching**: Reduces Keycloak load; `BARBICAN_JWKS_REFRESH_SECS` (default/minimum 60 s)
- **Async Citadel Calls**: Non-blocking HTTP requests
- **MongoDB Indexes**: unique `warehouse_path`; `owner.username` + `created_at` for per-user lists
- **Connection Pooling**: MongoDB and HTTP client connection reuse

### Failure Handling

- **Retry Logic**: Citadel API calls retry transport failures with exponential backoff, and retry once with a fresh service token after a 401
- **Optimistic Locking**: Handles concurrent modifications gracefully
- **Health Endpoints**: `/health` (liveness, always 200) and `/ready` (MongoDB ping: 200 `ready` / 503 `not_ready`)
- **Error Responses**: Structured JSON with appropriate HTTP status codes

---

## Security Architecture

### Authentication Layers

1. **External Clients**: JWT with user roles (read, write, admin)
2. **Citadel Service**: Bearer JWT (client-credentials service account)
   with the Barbican `citadel` role; only Citadel's service account holds it
   (decision 12). `admin` also passes.
3. **Barbican → Citadel**: Bearer JWT from Barbican's own service account
   (`aud` contains `citadel`, role `write`), refreshed before expiry
4. **MongoDB**: Native authentication and TLS
5. **Inter-service**: Mutual TLS (recommended for production)

### Authorization Model

| Endpoint Pattern | Required Role(s) |
|-----------------|------------------|
| `POST /api/v1/inbox` | `write` or `admin` |
| `GET /api/v1/inbox` | `read`, `write`, or `admin` |
| `DELETE /api/v1/inbox/{id}` | `write` or `admin` |
| Internal action endpoints (`*/{start,progress,complete,failure}`) | `citadel` or `admin` (decision 12) |
| `/health`, `/ready` | None (public) |

### Security Measures

- **Algorithm Whitelist**: `BARBICAN_ALLOWED_ALGORITHMS` (default `RS256`); `HS*` and `none` rejected at startup
- **Token Validation**: Expiration, issuer, audience, signature
- **Input Sanitization**: All string inputs validated
- **Path Traversal Prevention**: warehouse-path containment is enforced by
  **Citadel** (the job's destination path + `validate_warehouse_path`),
  not by Barbican (D9/D11)
- **Rate Limiting**: not implemented in Barbican (edge proxy recommended);
  queue saturation is 429 at Citadel (D8)

---

*See also:*
- [API Reference](api-reference.md) - Endpoint documentation
- [Authentication](authentication.md) - JWT and role details
- [Configuration](configuration.md) - Environment variables