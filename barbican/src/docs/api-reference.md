# API Reference

Complete documentation for all Barbican HTTP API endpoints.

## Table of Contents

- [Overview](#overview)
- [Authentication](#authentication)
- [External API Endpoints](#external-api-endpoints)
  - [Create Inbox](#create-inbox)
  - [Get Inbox](#get-inbox)
  - [List Inboxes](#list-inboxes)
  - [Delete Inbox](#delete-inbox)
  - [Publish Inbox](#publish-inbox)
- [Internal API Endpoints](#internal-api-endpoints)
  - [Create Operation](#create-operation)
  - [Publish Operation](#publish-operation)
  - [Delete Operation](#delete-operation)
- [Health Endpoints](#health-endpoints)
- [Error Responses](#error-responses)

---

## Overview

Barbican provides a RESTful HTTP API for managing inbox metadata and coordinating data ingestion operations. The API is divided into:

- **External Endpoints**: Client-facing operations for inbox management
- **Internal Endpoints**: Action-based callbacks from Citadel
- **Health Endpoints**: Service health and readiness probes

All endpoints return JSON responses with appropriate HTTP status codes.

### Base URL

```
http://<barbican-host>:8080
```

### API Version

All endpoints are versioned under `/api/v1/`.

---

## Authentication

### JWT Token Requirements

Most endpoints require JWT authentication via the `Authorization` header:

```http
Authorization: Bearer <jwt_token>
```

### Token Validation

Barbican validates JWT tokens with the following checks:

1. **Signature**: Verified against Keycloak JWKS
2. **Expiration**: Token must not be expired (leeway `BARBICAN_TOKEN_LEEWAY_MS`, default 5000 ms)
3. **Issuer**: Must equal `{BARBICAN_KEYCLOAK_URL}/realms/{BARBICAN_KEYCLOAK_REALM}`
4. **Audience**: `aud` must contain `BARBICAN_KEYCLOAK_CLIENT_ID` (default `barbican`)
5. **Roles**: Must contain required role for the endpoint

### JWKS Caching

- JWKS fetched from Keycloak and cached
- Refresh interval: `BARBICAN_JWKS_REFRESH_SECS` (default and minimum 60 seconds)
- Immediate refresh on unknown key ID (at most every 10 s)
- While Keycloak is unreachable, the last good keys are used for up to `BARBICAN_JWKS_MAX_STALE_SECS` (default 24 h); after that, authenticated requests get `503`

---

## External API Endpoints

### Create Inbox

Creates a new inbox metadata record and automatically triggers Citadel to create the physical directory.

**Request:**
```http
POST /api/v1/inbox
Authorization: Bearer <jwt_token>
Content-Type: application/json
```

**Required Role:** `write` or `admin`

**Owner:** the caller becomes the inbox's owner: the token's
`preferred_username` and its uid/gid claims ([Inbox Ownership](authentication.md#inbox-ownership)).
A token without them gets `403 forbidden`; the body cannot set an owner.

**Request Body:**
```json
{
  "name": "example-inbox",
  "size": 1048576,
  "destination": "sim",
  "warehouse_path": "/data/warehouse/example",
  "lifetime": 86400,
  "archive_enabled": true,
  "archive_sites": ["site-a", "site-b"]
}
```

**Response (202 Accepted):**
```json
{
  "inbox_id": "507f1f77bcf86cd799439011",
  "status": "active",
  "message": "Inbox creation initiated"
}
```

The record is inserted in the `active` state and the Citadel `create` trigger
fires asynchronously (fire-and-forget). A `warehouse_path` that conflicts
with another inbox is rejected with `400 validation_error` (table below); the
unique index on `{destination, warehouse_path}` turns a concurrent exact duplicate into a
`409 Conflict`.

| Another inbox's path is ... | it is open (any status but `published`/`deleted`) | `published` | `deleted` |
|---|---|---|---|
| the same path | 400 | 400 | 400 (a path is never reused) |
| above the new path | 400 | allowed: the new data lands inside that dataset | allowed |
| below the new path | 400 | 400 (the new publish could never commit) | allowed |

Paths are first come, first served: there are no per-user or per-group
namespaces. The message names a conflicting path only when it is above the
requested one. See [architecture decision 14](architecture.md#14-warehouse-path-nesting).

**`destination`** (optional) names the warehouse area to publish into, one
of `BARBICAN_DESTINATIONS`; absent means `BARBICAN_DEFAULT_DESTINATION`. The
resolved name is stored on the inbox (changing the default never moves
existing inboxes). An unknown name is `400 validation_error`. Path
uniqueness and nesting (table above) apply **within one destination**: the
same `warehouse_path` in two destinations is fine.

**`size`** is the inbox's declared size in bytes. It is a limit: a publish
may write at most `size` plus a tolerance (Citadel's
`CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT`, default 10 %), and never
more than Citadel's per-publish cap; otherwise the inbox becomes `failed`
with `declared_size_exceeded` or `max_total_bytes_exceeded`. `0` means "not
declared" (only the cap applies).

**`warehouse_path`** is where the data is published **inside** the warehouse:
Citadel writes it to `{destination path}/{warehouse_path}` (the inbox's
`destination`), and the
same value is sent to catalog and LTA. Rules (`common::warehouse`):

- only plain path segments; empty, `/`, any `.` or `..` segment, and any
  segment containing `.citadel-` (reserved for Citadel's transfer
  bookkeeping) are rejected with `400 validation_error`;
- each segment is at most 255 bytes, has no control character and does not
  start or end with whitespace; the whole path is at most 4096 bytes;
- it is stored in one canonical spelling: a leading `/`, no trailing or
  repeated `/` (`exp//run1/` → `/exp/run1`), segments in Unicode NFC (so
  `é` typed as one or as two code points is the same path). The duplicate check and the
  unique index compare canonical values, so two spellings of one directory
  collide.

---

### Get Inbox

Retrieves detailed information about a specific inbox.

**Request:**
```http
GET /api/v1/inbox/{id}
Authorization: Bearer <jwt_token>
```

**Required Role:** `read`, `write`, or `admin`

**Ownership:** only the inbox's owner or an `admin`; anyone else gets `404 inbox_not_found` ([Inbox Ownership](authentication.md#inbox-ownership)).

**Response (200 OK):**
```json
{
  "inbox_id": "507f1f77bcf86cd799439011",
  "name": "example-inbox",
  "size": 1048576,
  "status": "ready",
  "warehouse_path": "/data/warehouse/example",
  "owner": { "username": "alice", "uid": 20123, "gid": 20000 },
  "inbox_path": "/data/inboxes/507f1f77bcf86cd799439011",
  "created_at": "2024-01-01T00:00:00Z",
  "updated_at": "2024-01-01T00:00:00Z"
}
```

---

### List Inboxes

Retrieves a list of all inboxes with optional filtering.

**Request:**
```http
GET /api/v1/inbox
Authorization: Bearer <jwt_token>
```

**Required Role:** `read`, `write`, or `admin`

**Visibility:** non-admins see only their own inboxes; `admin` sees all.

**Query Parameters:**
- `status` - Filter by status (optional)
- `owner` - Only inboxes owned by this username (optional, **`admin` only**; anyone else gets `403 forbidden`)
- `limit` - Maximum results (default: 100). Must be at least 1 (`limit=0` → `400 validation_error`; MongoDB would treat 0 as "no limit"). Values above 1000 are clamped to 1000
- `offset` - Pagination offset (default: 0); at most `9223372036854775807`, otherwise `400 validation_error`

**Response (200 OK) — pagination envelope:**
```json
{
  "inboxes": [ ... ],
  "total": 50,
  "limit": 100,
  "offset": 0,
  "has_more": false
}
```

`total` is the count matching the same `status` (and owner) filter (`count_documents`);
`has_more = offset + len(inboxes) < total`. `offset` replaces the previously
documented `skip` parameter (P1.4). `limit=0` used to remove the 1000 cap and
a huge `offset` overflowed.

---

### Delete Inbox

Requests deletion of an inbox. Barbican asks Citadel to start a delete job
and waits until it has started; the cleanup itself runs in the background.

**Request:**
```http
DELETE /api/v1/inbox/{id}
Authorization: Bearer <jwt_token>
```

**Required Role:** `write` or `admin`

**Ownership:** only the inbox's owner or an `admin`; anyone else gets `404 inbox_not_found` ([Inbox Ownership](authentication.md#inbox-ownership)).

Allowed from `ready` or `failed`.

**Response (202 Accepted):** the delete job is submitted and the inbox is
already `deleting` (Citadel moved it through `delete/start`).
```json
{
  "inbox_id": "507f1f77bcf86cd799439011",
  "job_id": "3f2b8c1e-5d7a-4e8b-9c0d-1a2b3c4d5e6f",
  "status": "deleting",
  "message": "Inbox deletion started"
}
```

`job_id` is Citadel's job id; it equals the inbox's `current_job_id`.

**Errors.** The request waits for Citadel to start the job (D-B1.2). On
any error the inbox is **unchanged**:

| Status | `error` | When |
|---|---|---|
| 404 | `inbox_not_found` | Unknown inbox (Barbican or Citadel), or the caller is neither owner nor `admin` |
| 409 | `inbox_not_deletable` / `conflict` | Not `ready`/`failed` (Barbican's check), or another job already owns the inbox (Citadel) |
| 422 | `invalid_state_transition` | Citadel's `delete/start` found the inbox in a state it cannot leave (e.g. changed since Barbican's check) |
| 429 | `too_many_requests` | Citadel's delete queue is full; retry later |
| 502 | `bad_gateway` | Citadel unreachable, refused Barbican's service account, or did not answer. A "did not answer" message means the job **may** have started: check the inbox before retrying |
| 503 | `service_unavailable` | No Citadel client configured, or Citadel unavailable |

---

### Publish Inbox

Starts the transfer of inbox contents to the protected warehouse. Barbican
asks Citadel to start a publish job and waits until it has started; the
transfer itself runs in the background.

**Request:**
```http
POST /api/v1/inbox/{id}/publish
Authorization: Bearer <jwt_token>
```

**Required Role:** `write` or `admin`

**Ownership:** only the inbox's owner or an `admin`; anyone else gets `404 inbox_not_found` ([Inbox Ownership](authentication.md#inbox-ownership)).

**No request body** — the publish operation takes no payload (the request
must simply be `POST`ed; `Content-Type` is not required).

**Response (202 Accepted):** the publish job is submitted and the inbox is
already `publishing` (Citadel moved it through `publish/start`).
```json
{
  "inbox_id": "507f1f77bcf86cd799439011",
  "job_id": "3f2b8c1e-5d7a-4e8b-9c0d-1a2b3c4d5e6f",
  "status": "publishing",
  "message": "Inbox publish started"
}
```

`job_id` is Citadel's job id; it equals the inbox's `current_job_id`.
Completion is reported later through the inbox's `status` (`published` or
`failed`).

**Errors.** The request waits for Citadel to start the job (D-B1.2). On
any error the inbox is **unchanged**:

| Status | `error` | When |
|---|---|---|
| 404 | `inbox_not_found` | Unknown inbox (Barbican or Citadel), or the caller is neither owner nor `admin` |
| 409 | `inbox_already_publishing` / `conflict` | Already `publishing` (Barbican's check), or another job already owns the inbox (Citadel) |
| 422 | `invalid_state_transition` | Wrong state (checked by Barbican, then authoritatively by Citadel's `publish/start`) |
| 429 | `too_many_requests` | Citadel's publish queue is full; retry later |
| 502 | `bad_gateway` | Citadel unreachable, refused Barbican's service account, or did not answer. A "did not answer" message means the job **may** have started: check the inbox before retrying |
| 503 | `service_unavailable` | No Citadel client configured, or Citadel unavailable |
| 400 | `invalid_publish_parameters` | The inbox has no `warehouse_path` |

---

## Internal API Endpoints

Internal endpoints follow the action pattern: `{operation}/{action}` where
action is one of `start`, `progress`, `complete`, `failure`. They are invoked
**only by Citadel** (through `Citadel`'s `BarbicanClient`) as part of the
coordination model — Barbican's external routes never call them.

**Authentication:** a valid Bearer JWT whose `aud` contains `barbican` and
that holds the Barbican client role **`citadel`** (or `admin`). Only Citadel's
service account is granted `citadel`. Any other token, including `read` or
`write` users, gets `403 forbidden`. Citadel sends a client-credentials
service token (`CITADEL_BARBICAN_CLIENT_ID`/`_CLIENT_SECRET`) on every call.
See [Authentication](authentication.md#internal-endpoints-state-transitions).

All actions validate the expected prior state and use optimistic locking
(`{_id, version}`), so a stale/duplicate call returns `409 Conflict`.

### Create Operation

#### Start Create
```http
POST /api/v1/inbox/{id}/create/start
```

Transition: `Active` → `Creating`

Request Body:
```json
{ "job_id": "uuid-string" }
```

#### Create Progress
```http
POST /api/v1/inbox/{id}/create/progress
```

Transition: `Creating` → `Creating` (progress field updated)

Progress counters (`total_files`, `processed_files`, `total_bytes`,
`transferred_bytes`, `deleted_bytes`, on all three `*/progress` endpoints) are
stored as signed 64-bit integers: a value above `9223372036854775807` is
`400 validation_error` and nothing is stored. Such a body used to crash the
handler.

Request Body:
```json
{
  "job_id": "uuid-string",
  "phase": "preparing",
  "total_files": 100,
  "processed_files": 10,
  "total_bytes": 1048576,
  "transferred_bytes": 104857
}
```

#### Create Complete
```http
POST /api/v1/inbox/{id}/create/complete
```

Transition: `Creating` → `Ready`

Request Body:
```json
{
  "job_id": "uuid-string",
  "inbox_path": "/data/inboxes/507f1f77bcf86cd799439011"
}
```

#### Create Failure
```http
POST /api/v1/inbox/{id}/create/failure
```

Transition: `Creating` → `Failed`

Request Body:
```json
{
  "job_id": "uuid-string",
  "error_code": "storage_error",
  "error_message": "<Citadel error text>",
  "total_bytes": 0,
  "transferred_bytes": 0
}
```

`error_code` is free-form. Citadel sends `storage_error` (directory creation
failed) or `barbican_error` (`create/complete` was rejected or unanswered, or
a `*/start` failed ambiguously); for publish/delete it sends
`executor_error` (job submission failed), `barbican_error`, or
`publish_failed`/`delete_failed` (job failed). See
[Citadel Integration](citadel-integration.md#error-codes-sent-by-citadel).

---

### Publish Operation

#### Start Publish
```http
POST /api/v1/inbox/{id}/publish/start
```

Transition: `Ready` → `Publishing`

Request Body:
```json
{ "job_id": "uuid-string" }
```

Called by Citadel. **Idempotent** for the same `job_id` (D-B1.4): if the
inbox is already `publishing` with `current_job_id` equal to the request's
`job_id`, the response is `200` with the inbox unchanged. If it is
`publishing` under another job (or none), the response is `409 conflict`.

#### Publish Progress
```http
POST /api/v1/inbox/{id}/publish/progress
```

Transition: `Publishing` → `Publishing` (progress field updated)

Request Body:
```json
{
  "job_id": "uuid-string",
  "phase": "transferring",
  "total_files": 100,
  "processed_files": 42,
  "total_bytes": 1048576,
  "transferred_bytes": 524288
}
```

#### Publish Complete
```http
POST /api/v1/inbox/{id}/publish/complete
```

Transition: `Publishing` → `Published`

Request Body:
```json
{
  "job_id": "uuid-string",
  "files_transferred": 420,
  "total_bytes": 1048576,
  "protected_path": "/data/protected/507f1f77bcf86cd799439011"
}
```

> `protected_path` is **accepted but unused** (D11): Barbican neither
> validates nor stores it — it exists only for shape-compat with Citadel's
> `BarbicanClient`. The final warehouse path is Citadel's
> decision (the inbox's destination path + `warehouse_path`).

#### Publish Failure
```http
POST /api/v1/inbox/{id}/publish/failure
```

Transition: `Publishing` → `Failed`

Request Body:
```json
{
  "job_id": "uuid-string",
  "error_code": "publish_failed",
  "error_message": "Publish job reported failure",
  "files_transferred": 10,
  "total_bytes": 1048576
}
```

---

### Delete Operation

#### Start Delete
```http
POST /api/v1/inbox/{id}/delete/start
```

Transition: `Ready`/`Failed` → `Deleting`

Request Body:
```json
{ "job_id": "uuid-string" }
```

Called by Citadel. **Idempotent** for the same `job_id` (D-B1.4): if the
inbox is already `deleting` with `current_job_id` equal to the request's
`job_id`, the response is `200` with the inbox unchanged. If it is
`deleting` under another job (or none), the response is `409 conflict`.

#### Delete Progress
```http
POST /api/v1/inbox/{id}/delete/progress
```

Transition: `Deleting` → `Deleting` (progress field updated)

Request Body:
```json
{
  "job_id": "uuid-string",
  "phase": "deleting",
  "total_bytes": 1048576,
  "deleted_bytes": 524288
}
```

Optional `total_files`/`processed_files` (default 0) are also accepted.
Stored as the inbox's `progress` (`InboxProgress`) with `transferred_bytes`
set to 0.
Citadel's `/jobs/{id}/progress` forwarder maps the worker's generic
bytes-processed counter (`transferred_bytes`) to `deleted_bytes`. The
`citadel-job` worker's delete path does **not** currently report progress,
so in practice this endpoint is not called yet.

#### Delete Complete
```http
POST /api/v1/inbox/{id}/delete/complete
```

Transition: `Deleting` → `Deleted`

Request Body:
```json
{ "job_id": "uuid-string" }
```

#### Delete Failure
```http
POST /api/v1/inbox/{id}/delete/failure
```

Transition: `Deleting` → `Failed`

Request Body:
```json
{
  "job_id": "uuid-string",
  "error_code": "delete_failed",
  "error_message": "Delete job reported failure",
  "total_bytes": 0,
  "deleted_bytes": 0
}
```

---

## Health Endpoints

Both are public (no `Authorization` header).

### Health
```http
GET /health
```

Liveness only — always `200 OK` while the process is serving:
```json
{ "status": "healthy" }
```

### Ready
```http
GET /ready
```

Readiness — pings MongoDB (`InboxStore::ping()`, a `{ping: 1}` command
against the `admin` database).

`200 OK`:
```json
{ "status": "ready", "mongodb": "connected" }
```

`503 Service Unavailable` (ping failed; logged at `warn`):
```json
{ "status": "not_ready", "mongodb": "disconnected" }
```

---

## Error Responses

All errors follow a consistent JSON format:

```json
{
  "error": "conflict",
  "message": "Inbox state was modified concurrently"
}
```

`error` is a lowercase snake_case code; `message` is human-readable. There is
no `details` field. The body is produced by `common::AppError::IntoResponse`
(see [common infrastructure](../../../common/src/docs/infrastructure.md)).

### HTTP Status Codes

| Code | Meaning | `error` code |
|------|---------|--------------|
| 400 | Bad Request | `invalid_json`, `validation_error`, `invalid_publish_parameters` |
| 401 | Unauthorized | `auth_error`, `invalid_callback_signature` |
| 403 | Forbidden | `forbidden` |
| 404 | Not Found | `inbox_not_found` |
| 409 | Conflict | `conflict` (optimistic lock / duplicate warehouse path) |
| 422 | Unprocessable Entity | `invalid_state_transition` |
| 429 | Too Many Requests | `too_many_requests` (queue saturation at Citadel, passed through) |
| 500 | Internal Server Error | `internal_error`, `database_error`, etc. |
| 502 | Bad Gateway | `bad_gateway` (Citadel unreachable, misconfigured, or did not answer) |
| 503 | Service Unavailable | `service_unavailable` (MongoDB down, JWKS unavailable, no Citadel client, Citadel unavailable) |

### Example Error Responses

**401 Unauthorized** (missing/invalid token, emitted by `common::auth_middleware`):
```json
{
  "error": "auth_error",
  "message": "Missing or invalid Authorization header"
}
```

**403 Forbidden:**
```json
{
  "error": "forbidden",
  "message": "Missing required role for service 'barbican'"
}
```

**409 Conflict:**
```json
{
  "error": "conflict",
  "message": "Inbox state was modified concurrently"
}
```

**422 Unprocessable Entity:**
```json
{
  "error": "invalid_state_transition",
  "message": "Cannot publish inbox in state 'creating', expected 'ready'"
}
```

**429 Too Many Requests:**
```json
{
  "error": "too_many_requests",
  "message": "Queue rate limit reached; try again later"
}
```

**503 Service Unavailable:**
```json
{
  "error": "service_unavailable",
  "message": "JWT verification temporarily unavailable"
}
```

---

## Rate Limiting

- **Queue saturation (Citadel, enforced)**: publish/delete submissions beyond
  `CITADEL_QUEUE_PUBLISH_RATE_LIMIT` / `CITADEL_QUEUE_DELETE_RATE_LIMIT`
  return `429 Too Many Requests` (`too_many_requests`) from the Citadel
  handlers. Barbican's `publish`/`delete` pass the 429 (and Citadel's message)
  through, and the inbox stays as it was.
- **Edge rate limiting (NOT implemented)**: no per-IP/per-client throttling
  (`tower-governor` is not wired) and no `X-RateLimit-*` headers are emitted.
  If an edge proxy is used, enforce limits there.

---

## Pagination

List endpoints support pagination with query parameters:

```http
GET /api/v1/inbox?limit=50&offset=100
```

Response includes pagination metadata:
```json
{
  "inboxes": [...],
  "total": 250,
  "limit": 50,
  "offset": 100,
  "has_more": true
}
```

---

*See also:*
- [Architecture](architecture.md) - System design overview
- [Authentication](authentication.md) - JWT and role details
- [State Machine](state-machine.md) - Inbox lifecycle