# Authentication & Authorization

What is specific to Citadel: the roles each route needs, job-route (callback)
security, and the token Citadel sends to Barbican. Token format, validation,
JWKS caching and error responses are the same in both services and are
described in [common: Authentication](../../../common/src/docs/auth.md).

## Table of Contents

- [Overview](#overview)
- [Role-Based Access Control](#role-based-access-control)
- [Job Route Security](#job-route-security)
- [Outbound: Citadel → Barbican Service Token](#outbound-citadel--barbican-service-token)
- [Hardening Status](#hardening-status)
- [Startup Wiring](#startup-wiring)

---

## Overview

Citadel uses **JSON Web Tokens (JWT)** for authentication and **role-based access control (RBAC)** for authorization. Routes fall into three groups, wired in `citadel::create_app` ([`lib.rs`](../lib.rs)):

| Group | Routes | Credential |
|-------|--------|------------|
| Public | `/health`, `/ready` | none |
| User | `/api/v1/inbox/{id}/{create,publish,delete}`, `/api/v1/job/{job_id}`, `/api/v1/jobs`, `/api/v1/job/{job_id}/cancel` | Bearer JWT with the route's roles (`common::auth_middleware`; set per route group in `create_app`, see [Endpoint Permissions](#role-based-access-control)) |
| Job | `/api/v1/job/callback`, `/api/v1/job/progress` | Bearer JWT with Citadel `admin`, **or** no `Authorization` header + `X-Citadel-Signature` (per-job key) + `timestamp` + `nonce` ([`middleware/job_auth.rs`](../middleware/job_auth.rs)) |

Outbound, Citadel authenticates to Barbican with a **service token** (client-credentials grant) — see [Outbound: Citadel → Barbican](#outbound-citadel--barbican-service-token).

In practice, end users talk to Barbican; Citadel is called by Barbican (with a
service account), by job pods and by operators.

| Topic | Where |
|-------|-------|
| Token claims and how to get a token | [Access Tokens](../../../common/src/docs/auth.md#access-tokens) |
| Validation steps, `401`/`403`/`503` bodies | [Token Validation](../../../common/src/docs/auth.md#token-validation), [Rejections](../../../common/src/docs/auth.md#rejections) |
| Signing keys and Keycloak outages | [JWKS Cache](../../../common/src/docs/auth.md#jwks-cache) |
| `CITADEL_KEYCLOAK_*` and related variables | [Environment Variables](../../../common/src/docs/auth.md#environment-variables) with `{P}` = `CITADEL` |
| Problems with tokens | [Troubleshooting](../../../common/src/docs/auth.md#troubleshooting) |

---

## Role-Based Access Control

### Available Roles

| Role | Description |
|------|-------------|
| `admin` | Full access, including job cancellation |
| `write` | Create, publish, delete inboxes (inbox ops) |
| `read` | Enumerate and read jobs only |
| (no `internal`) | Barbican coordination does **not** use an internal role — see [Job Route Security](#job-route-security) |

### Endpoint Authorization

#### Inbox Endpoints

| Endpoint | Required Roles |
|----------|----------------|
| `POST /api/v1/inbox/{id}/create` | `write`, `admin` |
| `POST /api/v1/inbox/{id}/publish` | `write`, `admin` |
| `POST /api/v1/inbox/{id}/delete` | `write`, `admin` |

#### Job Endpoints

| Endpoint | Required Roles |
|----------|----------------|
| `GET /api/v1/job/{job_id}` | `read`, `write`, `admin` |
| `GET /api/v1/jobs` | `read`, `write`, `admin` |
| `POST /api/v1/job/{job_id}/cancel` | `admin` only |

#### Callback & Health

| Endpoint | Required Roles |
|----------|----------------|
| `POST /api/v1/job/callback` | Bearer JWT with `admin`, **or** (no `Authorization` header) `X-Citadel-Signature` + `timestamp` + `nonce` — see [Job Route Security](#job-route-security) |
| `POST /api/v1/job/progress` | same as the callback |
| `GET /health` | None (public) |
| `GET /ready` | None (public) |

> **Deployment requirement**: Citadel has **no per-user authorization**.
> Any token with Citadel `write` can create, publish or delete *any* inbox,
> and `read` sees every job. Ownership is enforced by Barbican, in front of
> it. Grant Citadel's client roles only to Barbican's service account
> (`write`) and to operators (`read`, `admin`), never to ordinary users.

### Where Roles Are Checked

Only in the router. `create_app` gives each route group its own role set:
`READERS` for the job reads, `WRITERS` for create/publish/delete, `ADMINS` for
cancel. See
[common: Roles per route](../../../common/src/docs/auth.md#roles-per-route-commonauthroles).

---

## Job Route Security

`POST /api/v1/job/callback` and `POST /api/v1/job/progress` are **not** behind the user JWT layer, because `citadel-job` carries no JWT. They accept exactly one of two credentials, decided by the `job_caller_auth` middleware ([`middleware/job_auth.rs`](../middleware/job_auth.rs)), which inserts a `JobCaller` into request extensions; the handlers then call `authenticate_job_caller` ([`handlers/job_callback.rs`](../handlers/job_callback.rs)).

| Request | Outcome |
|---------|---------|
| `Authorization` header not `Bearer <token>` | `401 auth_error` |
| Bearer JWT invalid / expired | `401 auth_error` (JWKS unavailable → `503 service_unavailable`) |
| Valid JWT **without** Citadel `admin` (`resource_access.citadel.roles`) | `403 forbidden` |
| Valid JWT **with** `admin` | `JobCaller::Admin` — signature, `timestamp`, `nonce` **not** required; logged with the JWT `sub` |
| No `Authorization` header | `X-Citadel-Signature` verified with the key of the body's `job_id` (missing/invalid → `401 invalid_callback_signature`) → `JobCaller::Job { job_id }`; then the signature/timestamp/nonce flow below |

- **No fall-through**: a present `Authorization` header is authoritative. An invalid or non-admin token is rejected even if a valid `X-Citadel-Signature` is also sent; the two credentials never combine.
- **Admin replay protection** is the JWT signature + `exp`; no nonce is stored. Use the admin path for manual operator actions (e.g. finishing a stuck job). For error entries the handler uses the request `timestamp` if supplied, else the current time.
- `timestamp` and `nonce` are optional JSON fields (`Option`) in `JobCallbackRequest` / `JobProgressRequest`; only the signature path enforces them (missing → `401 auth_error`).

### Worker (signature) path — flow

Step 1 runs in `job_caller_auth` ([`middleware/job_auth.rs`](../middleware/job_auth.rs)); the rest in `authenticate_job_caller` ([`handlers/job_callback.rs`](../handlers/job_callback.rs)):

1. **Signature validation**: the job's key is derived from the master and the body's `job_id`, and `X-Citadel-Signature` is verified in constant time over method, path and exact body bytes; missing/invalid → `401 invalid_callback_signature`; no master loaded → `503` (see [Job Request Signatures](#job-request-signatures)). The body must then name the signing job (else `403 forbidden`), and carry `timestamp` + `nonce` (else `401 auth_error`)
2. **Timestamp validation**: `now - timestamp` must be `< 300s` and `> -60s` (5-minute window, 1-minute clock skew). `citadel-job` stamps a fresh timestamp and UUID nonce on **every** send attempt (`build_callback_request` / `build_progress_request` in `job_main.rs`), so the window bounds network delay only, not job duration
3. **Nonce validation & storage** (`db::claim_nonce`, one atomic upsert):
   - the nonce is recorded until `timestamp + 300 s` (`nonce_expiry`), the
     moment its timestamp stops being accepted, so it cannot be replayed
     while the timestamp is still valid;
   - a **live** nonce (`expires_at` in the future) → `CallbackNonceReused`:
     the upsert's insert hits the **unique index** on `nonce`;
   - an **expired** nonce still present (TTL cleanup runs about once a
     minute) is refreshed and accepted;
   - dates are BSON dates, so the **TTL index** on `expires_at` removes old
     rows. Both indexes are created at startup; Citadel exits if either
     cannot be created.

This prevents **replay attacks**: a captured callback can only be replayed for a short window and only once per nonce.

### Callback Request

```json
{
  "job_id": "58a3e4c0-...",
  "status": "completed",
  "timestamp": "2024-01-01T00:00:00Z",
  "nonce": "unique-random-string",
  "result": {
    "success": true,
    "files_transferred": 10,
    "total_bytes": 1048576
  }
}
```

### Nonce Storage

```rust
pub struct CallbackNonceDB {
    pub nonce: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>, // request timestamp + 5 minutes
}
```

### Job Request Signatures

`CITADEL_JOB_CALLBACK_SECRET_FILE` holds the **master** secret. It is
**required**: Citadel exits at startup if the file is missing, unreadable or
blank (`secret_reloader::load_required_callback_secret`). The master never
leaves Citadel; each job gets only its own key
([DD-33](../../../DESIGN_GOALS.md#dd-33-each-job-signs-with-its-own-key),
logic in [`jobs/job_key.rs`](../jobs/job_key.rs)):

```text
job_key   = hex(HMAC-SHA256(master, "citadel job key v1\0" || job_id))
signature = "v1=" || hex(HMAC-SHA256(job_key, "v1\n" || METHOD || "\n" || PATH || "\n" || hex(SHA-256(body))))
```

`job_start` derives the key and hands it to the executor, which delivers
it to the job pod (Kubernetes: per-job Secret `citadel-job-{job_id}-key`
mounted at `/etc/citadel/job-key`; mock: a `0600` temp file).
`citadel-job` reads it from `CITADEL_JOB_KEY_FILE` and sends
`X-Citadel-Signature` on every callback and progress report.
`middleware::job_auth` reads the raw body (at most 64 KiB), takes `job_id`
from it, derives that job's key and verifies the signature in constant time:

- Master loaded + valid signature → accepted as `JobCaller::Job { job_id }`;
  the handler then requires the body to name the same job (else
  `403 forbidden`)
- Master loaded + header missing or invalid → rejected with
  `401 invalid_callback_signature` (and `callback_errors_total` incremented)
- No master loaded (only possible for a state built in code) → rejected
  with `503 service_unavailable`; an `admin` JWT still works

A job pod can therefore only report for its own job. Rotating the master
invalidates running jobs' keys; the poller settles those jobs
([DD-16](../../../DESIGN_GOALS.md#dd-16-missed-callbacks-are-settled-from-evidence)).

The secret is **hot-reloaded**: `secret_reloader.rs` watches the file via
the `notify` crate and atomically swaps the in-memory value
(`Arc<RwLock<Option<String>>>`) on change — no service restart needed. It
only ever installs a new non-blank value, so a running Citadel never loses
the secret.
Keys of jobs already running were derived from the old master and stop
verifying after a change.

> **Remaining planned hardening**:
> - K8s NetworkPolicy restricting the callback endpoint to internal pods
>
> The job callback/progress **trust edge**: `citadel-job` talks only to
> Citadel (`/job/callback`, `/job/progress`), never to Barbican. Coordination
> with Barbican is Citadel's outward-only responsibility; no `internal` role or
> cross-service direct trust is used.

---

## Outbound: Citadel → Barbican Service Token

Barbican's internal routes (`/api/v1/inbox/{id}/{create,publish,delete}/{start,progress,complete,failure}`) need a token with `barbican` in `aud` and the **Barbican** client role `citadel`; without the role every call gets `403`.

`main.rs` builds the token source with `common::ServiceTokenSource::from_env("CITADEL", "BARBICAN", &auth_config)` and attaches a `common::ServiceTokenProvider` with `BarbicanClient::with_token_provider` ([`integrations/barbican.rs`](../integrations/barbican.rs)). Variables, startup rules, caching and the Keycloak setup are in [common: Service-to-service tokens](../../../common/src/docs/auth.md#service-to-service-tokens); what the client does on a `401`, a `403` or a missing token is in [Barbican Integration](barbican-integration.md#authentication-to-barbican).

---

## Hardening Status

General recommendations for tokens and keys are in
[common: Operational Recommendations](../../../common/src/docs/auth.md#operational-recommendations).
For the job routes:

- A present `Authorization` header is authoritative: there is no fall-through to the signature path, and only Citadel `admin` JWTs are accepted.
- Per-job keys are derived from a file-based master (`CITADEL_JOB_CALLBACK_SECRET_FILE`, hot-reloaded); every job request is signed and verified in constant time.
- Replay protection: an atomic claim per nonce (unique index on `nonce`) and a 5-minute timestamp window; a TTL index on `expires_at` removes old nonces.
- **Planned**: a K8s NetworkPolicy restricting the callback endpoint to internal pods (deployment-level).

Security-relevant events (JWT validation failures, missing auth headers, callback validation results) are logged with `tracing`.

---

## Startup Wiring

Citadel has no user-auth code of its own; `citadel/src/middleware/auth.rs` re-exports `common::auth_middleware`. `create_app` applies it to the **user** route groups only; the job routes use `middleware::job_auth::job_caller_auth`.

```rust
// main.rs
let auth_config = AuthConfig::from_env_prefixed("CITADEL")?;
let auth_state = build_auth_state(&auth_config, "citadel"); // JwksCache -> JwtValidator -> state
```

---

*See also:*
- [common: Authentication](../../../common/src/docs/auth.md) - Tokens, validation, variables
- [API Reference](api-reference.md) - Endpoint role requirements
- [Architecture](architecture.md) - Security architecture
- [Configuration](configuration.md) - All environment variables
