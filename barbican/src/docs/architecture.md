# Barbican Architecture

This document describes the system architecture, component relationships, and module structure of the Barbican service. The reasons behind the design are in [Design Decisions](../../../DESIGN_GOALS.md#8-design-decisions).

## Table of Contents

- [System Overview](#system-overview)
- [High-Level Architecture](#high-level-architecture)
- [Component Flow](#component-flow)
- [Module Structure](#module-structure)
- [Data Flow](#data-flow)
- [Scalability Considerations](#scalability-considerations)
- [Security Architecture](#security-architecture)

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
| Citadel → Barbican | Internal | HTTP/REST | Bearer JWT from Keycloak client-credentials (`CITADEL_BARBICAN_CLIENT_ID`/`_SECRET`); `aud` must contain `barbican`, Barbican role `citadel` (or `admin`) — [DD-30](../../../DESIGN_GOALS.md#dd-30-a-dedicated-role-for-barbicans-internal-routes) |
| Barbican → MongoDB | Internal | MongoDB Wire | Native auth |
| Citadel → MongoDB | Internal | MongoDB Wire | Native auth |

---

## Module Structure

```
barbican/src/
├── main.rs                  # Application entry point, server startup, metrics server
├── lib.rs                   # Library exports, router configuration, AppState
├── config.rs                # Service env config (no auth fields; auth = common::AuthConfig)
├── db.rs                    # ensure_inbox_indexes (unique warehouse_path)
├── metrics.rs               # BarbicanMetrics (inboxes_total gauge, api_requests counter)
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
│   ├── trigger.rs           # Synchronous publish/delete trigger, detached
│   ├── health.rs            # GET /health
│   ├── ready.rs             # GET /ready (pings MongoDB via InboxStore::ping)
│   └── transition/          # Internal action endpoints (called only by Citadel)
│       ├── mod.rs           # apply_versioned_update, check_start_replay, apply_trigger_failure (create)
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
    ├── metrics_tests.rs     # Barbican metrics tests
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
  Validate current state (+ job_id; */start is idempotent)
    ↓
  Versioned update: set state, version + 1, timestamps  (409 on conflict)
    ↓
  200 + updated inbox

Client → Barbican  (POST /inbox/{id}/publish, DELETE /inbox/{id})
    ↓
  Read-only fast checks (no write)
    ↓
  Trigger Citadel and wait (spawned task)
    │        └─ Citadel calls back publish/start or delete/start (above)
    ↓
  202 + job_id, or Citadel's error passed through (inbox unchanged)
```

Create (`POST /inbox`) inserts the inbox as `active`, triggers Citadel
without waiting, and returns 202.

---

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
   ([DD-30](../../../DESIGN_GOALS.md#dd-30-a-dedicated-role-for-barbicans-internal-routes)). `admin` also passes.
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
| Internal action endpoints (`*/{start,progress,complete,failure}`) | `citadel` or `admin` ([DD-30](../../../DESIGN_GOALS.md#dd-30-a-dedicated-role-for-barbicans-internal-routes)) |
| `/health`, `/ready` | None (public) |

### Security Measures

- **Algorithm Whitelist**: `BARBICAN_ALLOWED_ALGORITHMS` (default `RS256`); `HS*` and `none` rejected at startup
- **Token Validation**: Expiration, issuer, audience, signature
- **Input Sanitization**: All string inputs validated
- **Path Traversal Prevention**: warehouse-path containment is enforced by
  **Citadel** (the job's destination path + `validate_warehouse_path`),
  not by Barbican
- **Rate Limiting**: not implemented in Barbican (edge proxy recommended);
  queue saturation is 429 at Citadel

---

*See also:*
- [API Reference](api-reference.md) - Endpoint documentation
- [Authentication](authentication.md) - JWT and role details
- [Configuration](configuration.md) - Environment variables