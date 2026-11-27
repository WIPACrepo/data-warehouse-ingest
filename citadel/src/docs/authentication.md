# Authentication & Authorization

Comprehensive guide to JWT authentication, role-based access control, job-route (callback) security, and the outbound Barbican service token in Citadel.

## Table of Contents

- [Overview](#overview)
- [JWT Authentication](#jwt-authentication)
- [Token Validation](#token-validation)
- [JWKS Management](#jwks-management)
- [Role-Based Access Control](#role-based-access-control)
- [Job Route Security](#job-route-security)
- [Outbound: Citadel → Barbican Service Token](#outbound-citadel--barbican-service-token)
- [Security Considerations](#security-considerations)
- [Implementation Details](#implementation-details)

---

## Overview

Citadel uses **JSON Web Tokens (JWT)** for authentication and **role-based access control (RBAC)** for authorization. Routes fall into three groups, wired in `citadel::create_app` ([`lib.rs`](../lib.rs)):

| Group | Routes | Credential |
|-------|--------|------------|
| Public | `/health`, `/ready` | none |
| User | `/api/v1/inbox/{id}/{create,publish,delete}`, `/api/v1/job/{job_id}`, `/api/v1/jobs`, `/api/v1/job/{job_id}/cancel` | Bearer JWT with the route's roles (`common::auth_middleware`; set per route group in `create_app`, see [Endpoint Permissions](#role-based-access-control)) |
| Job | `/api/v1/job/callback`, `/api/v1/job/progress` | Bearer JWT with Citadel `admin`, **or** no `Authorization` header + `X-Citadel-Signature` (per-job key) + `timestamp` + `nonce` ([`middleware/job_auth.rs`](../middleware/job_auth.rs), D11) |

Outbound, Citadel authenticates to Barbican with a **service token** (client-credentials grant) — see [Outbound: Citadel → Barbican](#outbound-citadel--barbican-service-token).

### Authentication Flow

```
┌─────────────┐      ┌─────────────┐      ┌─────────────┐
│   Client    │      │  Keycloak   │      │   Citadel   │
└──────┬──────┘      └──────┬──────┘      └──────┬──────┘
       │                    │                    │
       │  1. Authenticate   │                    │
       │───────────────────>│                    │
       │                    │                    │
       │  2. Return JWT     │                    │
       │<───────────────────│                    │
       │                    │                    │
       │  3. API Request    │                    │
       │  (Bearer JWT)      │                    │
       │────────────────────────────────────────>│
       │                    │                    │
       │                    │  4. Validate JWT   │
       │                    │     (JWKS)         │
       │                    │                    │
       │  5. Response       │                    │
       │<────────────────────────────────────────│
       │                    │                    │
```

In practice, end users talk to Barbican; Citadel is typically called by Barbican (with a service account) and other internal components.

---

## JWT Authentication

### Token Structure

Citadel expects JWT tokens with the following structure:

**Header:**
```json
{
  "alg": "RS256",
  "typ": "JWT",
  "kid": "key-identifier"
}
```

**Payload (Claims):**
```json
{
  "sub": "citadel-service",
  "iss": "http://keycloak:8080/realms/data-warehouse",
  "aud": "citadel",
  "exp": 1640000000,
  "iat": 1639996400,
  "resource_access": {
    "citadel": {
      "roles": ["read", "write"]
    }
  }
}
```

`aud` may be a single string (as above) or a list, e.g.
`["citadel", "account"]`, which Keycloak issues when a token has more than one
audience. It only has to **contain** the client ID. (`Claims.aud` used to be a
`String`, so every list-`aud` token failed with 401.)

**Signature:**
- Signed with Keycloak's private key
- Verified using the JWKS public key

### Claims Structure (from [`auth/jwt_validator.rs`](../../../common/src/auth/jwt_validator.rs))

```rust
pub struct Claims {
    pub sub: String,
    pub iss: String,
    pub aud: Vec<String>, // JSON string or list (one_or_many)
    pub exp: usize,
    pub iat: usize,
    pub resource_access: Option<HashMap<String, ResourceAccess>>,
}

pub struct ResourceAccess {
    pub roles: Vec<String>,
}
```

Roles are read from `resource_access.citadel.roles` via `Claims::get_roles("citadel")`.

### Token Requirements

| Claim | Requirement | Description |
|-------|-------------|-------------|
| `alg` | In `CITADEL_ALLOWED_ALGORITHMS`; `none` rejected | Algorithm whitelist |
| `iss` | Equals `{CITADEL_KEYCLOAK_URL}/realms/{CITADEL_KEYCLOAK_REALM}` | Issuer validation |
| `aud` | Matches `CITADEL_KEYCLOAK_CLIENT_ID` (requires a Keycloak audience mapper on the client) | Audience validation |
| `exp` | Must be in the future (`CITADEL_TOKEN_LEEWAY_MS` leeway applied) | Expiration check |
| `resource_access.citadel.roles` | Contains a role the route accepts, or `admin` | Authorization gate |

---

## Token Validation

### Validation Steps (`validate_jwt`)

Citadel performs the following checks in order:

1. **Header decode**: `jsonwebtoken::decode_header` fails on malformed tokens
2. **Algorithm check**: `format!("{:?}", header.alg)` must not be `"none"` or `"None"`, and must be in `CITADEL_ALLOWED_ALGORITHMS`
3. **Key lookup**: the `kid` must match a key in the JWKS
4. **Key construction**: RSA (`n`, `e`), EC (`x`, `y`, `crv = P-256`), or EdDSA (`x`) keys are supported
5. **Validation object**: `validate_exp = true`, leeway applied, issuer and audience set
6. **Decode**: signature verified; on failure returns `InvalidJwt`

### Algorithm Security

**Critical Security Measures (in code):**

- ✅ **Whitelist Only**: `alg` must be in `CITADEL_ALLOWED_ALGORITHMS` (default `RS256`)
- ✅ **Reject `none`**: `alg: none` / `alg: None` rejected before decoding
- ✅ **No HMAC Fallback**: only asymmetric key types are used (`RSA`, `EC`, `OKP`); the public key is never reused as an HMAC secret
- ✅ **Key ID Validation**: `kid` must be present and found in JWKS

Configuration:
```bash
CITADEL_ALLOWED_ALGORITHMS=RS256
```

### Error Responses

Auth rejections return **JSON bodies** via `common::auth_middleware` (decision D7) — never bare status codes:

**401 Unauthorized** - Missing/invalid token:
```json
{
  "error": "auth_error",
  "message": "Missing or invalid Authorization header"
}
```
JWT validation failures map to the redacted reason:
```json
{
  "error": "auth_error",
  "message": "Invalid token"
}
```

**403 Forbidden** - Insufficient role:
```json
{
  "error": "forbidden",
  "message": "Missing required role for service 'citadel'"
}
```

**503 Service Unavailable** - JWKS unavailable (could not fetch/parse signing keys):
```json
{
  "error": "service_unavailable",
  "message": "JWT verification temporarily unavailable"
}
```

(The message strings are examples of the shape; the serialized `{error, message}` body is produced by `common::AppError::IntoResponse` — see [`common/src/docs/infrastructure.md`](../../../common/src/docs/infrastructure.md).)

---

## JWKS Management

### JWKS Fetching

Citadel fetches the JSON Web Key Set from Keycloak:

```
GET {CITADEL_KEYCLOAK_URL}/realms/{CITADEL_KEYCLOAK_REALM}/protocol/openid-connect/certs
```

Derived by `AuthConfig::jwks_url()` in [`common/src/auth/config.rs`](../../../common/src/auth/config.rs) (D10). `/auth` is **not** hard-coded: for legacy Keycloak (< 17) include it in the base URL, e.g. `CITADEL_KEYCLOAK_URL=https://host/auth`.

### Caching Strategy (`JwksCache`)

See [common: JWKS Cache](../../../common/src/docs/auth.md#jwks-cache). In short: keys are served from memory for `CITADEL_JWKS_REFRESH_SECS` (default 60 s), then refreshed once (concurrent requests share the fetch); an unknown `kid` forces an immediate refresh (at most every 10 s); while Keycloak is unreachable the last good keys are used for up to `CITADEL_JWKS_MAX_STALE_SECS` (default 24 h), with retries backing off up to 60 s; fetches time out after 10 s.

```bash
CITADEL_JWKS_REFRESH_SECS=60
CITADEL_JWKS_MAX_STALE_SECS=86400
```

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
| `POST /api/v1/job/progress` | same as the callback (P4.1) |
| `GET /health` | None (public) |
| `GET /ready` | None (public) |

> **Deployment requirement**: Citadel has **no per-user authorization**.
> Any token with Citadel `write` can create, publish or delete *any* inbox,
> and `read` sees every job. Ownership is enforced by Barbican, in front of
> it. Grant Citadel's client roles only to Barbican's service account
> (`write`) and to operators (`read`, `admin`), never to ordinary users.

### Where Roles Are Checked

Only in the router. `create_app` puts each route group behind
`common::auth_middleware` with its own role set from `common::auth::roles`:
`READERS` (`read`, `write`) for the job reads, `WRITERS` (`write`) for
create/publish/delete, `ADMINS` (only `admin`) for cancel; `admin` passes
everything. Handlers do not check roles (they used to, with `can_read` /
`can_write`, next to a configurable gate that could disagree with them).
The middleware inserts the `Claims` into request extensions; handlers keep
the `Extension<Claims>` extractor so that a route mounted without the auth
layer fails instead of running unauthenticated. See
[common: Roles per route](../../../common/src/docs/auth.md#roles-per-route-commonauthroles).

There is no role configuration; the removed `CITADEL_REQUIRED_ROLES` is a
startup error if set.

---

## Job Route Security

`POST /api/v1/job/callback` and `POST /api/v1/job/progress` are **not** behind the user JWT layer (D11). Before D11 they were, so every `citadel-job` callback (which carries no JWT) was rejected with `401`. They now accept exactly one of two credentials, decided by the `job_caller_auth` middleware ([`middleware/job_auth.rs`](../middleware/job_auth.rs)), which inserts a `JobCaller` into request extensions; the handlers then call `authenticate_job_caller` ([`handlers/job_callback.rs`](../handlers/job_callback.rs)).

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

1. **Signature validation**: the job's key is derived from the master and the body's `job_id`, and `X-Citadel-Signature` is verified in constant time over method, path and exact body bytes; missing/invalid → `401 invalid_callback_signature`; no master loaded → `503` (see [Job Request Signatures](#job-request-signatures-implemented)). The body must then name the signing job (else `403 forbidden`), and carry `timestamp` + `nonce` (else `401 auth_error`)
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
    pub expires_at: DateTime<Utc>, // 5 minutes from created_at
}
```

### Job Request Signatures (implemented)

`CITADEL_JOB_CALLBACK_SECRET_FILE` holds the **master** secret. It is
**required**: Citadel exits at startup if the file is missing, unreadable or
blank (`secret_reloader::load_required_callback_secret`). The master never
leaves Citadel; each job gets only its own key
([architecture decision 25](architecture.md#25-each-job-signs-its-requests-with-its-own-key),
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
([decision 19](architecture.md#19-missed-callbacks-are-settled-from-evidence-through-the-callbacks-path)).

> **Changed:** with no secret, the worker path used to
> let every request through, so anyone who could reach Citadel could complete
> or fail any job (triggering catalog/LTA notifications and Barbican
> transitions) with just a fresh timestamp and nonce. See
> [architecture decision 15](architecture.md#15-the-callback-secret-is-required).

The secret is **hot-reloaded**: `secret_reloader.rs` watches the file via
the `notify` crate and atomically swaps the in-memory value
(`Arc<RwLock<Option<String>>>`) on change — no service restart needed.
Keys of jobs already running were derived from the old master and stop
verifying after a change.

> **Remaining planned hardening**:
> - K8s NetworkPolicy restricting the callback endpoint to internal pods
>
> The job callback/progress **trust edge** (D9): `citadel-job` talks only to
> Citadel (`/job/callback`, `/job/progress`), never to Barbican. Coordination
> with Barbican is Citadel's outward-only responsibility; no `internal` role or
> cross-service direct trust is used.

---

## Outbound: Citadel → Barbican Service Token

Barbican's internal routes (`/api/v1/inbox/{id}/{create,publish,delete}/{start,progress,complete,failure}`) require a valid Bearer JWT whose `aud` includes `barbican` and that holds the **Barbican** client role `citadel` (`resource_access.barbican.roles`). Grant that role to Citadel's service account in Keycloak; without it every call gets `403`. Before D11 Citadel sent **no** `Authorization` header, so every Citadel → Barbican call was rejected with `401`.

`main.rs` builds a `common::ServiceTokenSource::from_env("CITADEL", "BARBICAN", &auth_config)` and attaches a `common::ServiceTokenProvider` via `BarbicanClient::with_token_provider` ([`integrations/barbican.rs`](../integrations/barbican.rs)):

| Mode | Variables | Notes |
|------|-----------|-------|
| Client credentials (production) | `CITADEL_BARBICAN_CLIENT_ID`, `CITADEL_BARBICAN_CLIENT_SECRET` | Keycloak `client_credentials` grant at `{CITADEL_KEYCLOAK_URL}/realms/{CITADEL_KEYCLOAK_REALM}/protocol/openid-connect/token`. The secret is read from the **environment variable** (in Kubernetes inject it from a Secret via `env.valueFrom.secretKeyRef`); rotating it requires a pod restart |
| Static token file (development only) | `CITADEL_BARBICAN_SERVICE_TOKEN_FILE` | Pre-issued token, re-read on every refresh |
| None | — | Outside production: startup warning, requests carry no `Authorization` header (a JWT-protected Barbican rejects them) |

- **Caching**: the token is cached and refreshed before expiry (30 s margin, capped at half the token lifetime); concurrent callers share one fetch.
- **Startup errors**: ID without secret (or vice versa); client credentials and token file both set; in production mode (unless `CI_TESTING` is set), the static-file mode or nothing configured.
- **401 handling**: on a `401` from Barbican the client invalidates the cached token and retries **once** with a fresh one. This inner retry does not count toward `post_action` retries or the circuit breaker. A persistent `401` becomes `502 bad_gateway` naming `CITADEL_BARBICAN_CLIENT_ID/SECRET` and the audience mapper. Failure to obtain a token → `503 service_unavailable`.
- **Keycloak setup**: the `citadel` client needs service accounts enabled and an **audience mapper** adding `barbican` to its access tokens' `aud`.

---

## Security Considerations

### Token Security

- **Short-Lived Tokens**: recommended expiration 5-15 minutes
- **Secure Storage**: tokens in memory, not logs
- **HTTPS Only**: always transmit tokens over TLS in production

### Key Management

- **Key Rotation**: Keycloak should rotate signing keys periodically
- **JWKS Cache**: refresh cache on rotation
- **Algorithm Whitelist**: only asymmetric algorithms; reject `none` and HMAC-with-public-key

### Job Route & Callback Hardening (implemented / remaining)

- Job routes: a present `Authorization` header is authoritative (no fall-through to the signature path); only Citadel `admin` JWTs are accepted (D11)

- Per-job keys derived from a file-based master
  (`CITADEL_JOB_CALLBACK_SECRET_FILE`, hot-reloaded); every job request is
  signed (`X-Citadel-Signature`) and verified in constant time (implemented)
- Replay protection via an atomic per-nonce claim (unique index on `nonce`)
  + 5-minute timestamp window; nonces expire with their timestamp and are
  removed by a **TTL index** on the BSON-date `expires_at` (implemented)
- K8s NetworkPolicy restricting the callback endpoint to internal pods
  (deployment-level, not yet wired)

### Input Validation

- JWT header algorithm checked before decode
- `kid` required and validated against JWKS
- Error responses sanitized (generic messages, full detail server-side)

### Rate Limiting

- **JWKS refresh**: at most 1/minute (enforced in code)
- Other rate limiting is not currently implemented in the API layer

### Audit Logging

Security-relevant events are logged with `tracing` (`info`/`warn`/`error`), including JWT validation failures, auth missing headers, and callback validation results. Structured JSON logging is recommended for production.

---

## Implementation Details

### Auth Middleware (`common/src/auth/middleware.rs`)

`citadel/src/middleware/auth.rs` re-exports `common::auth_middleware`; `create_app` applies it to the **user** route group only (the job routes use `middleware::job_auth::job_caller_auth`). Its state is the `Arc<AuthMiddlewareState>` built at startup:

```rust
// main.rs (D10)
let auth_config = AuthConfig::from_env_prefixed("CITADEL")?;
let auth_state = build_auth_state(&auth_config, "citadel"); // JwksCache -> JwtValidator -> state
```

Per request the middleware:

1. Extracts `Bearer <token>` from `Authorization` (missing → `401 auth_error`)
2. Validates the JWT with `JwtValidator` (JWKS unavailable → `503 service_unavailable`; other failures → `401 auth_error`)
3. Requires `has_role("citadel", r) || is_admin("citadel")` for some `r` in the route group's `required_roles` (else `403 forbidden`)
4. Inserts the `Claims` into request extensions

### JWKS Cache Core (`auth/jwt_validator.rs`)

```rust
impl JwksCache {
    // Returns cached JWKS if fresh; otherwise rate-limits (1/min)
    // then fetches from Keycloak and stores (custom JWKS deserialization).
    pub async fn get_jwks(&self) -> Result<CustomJwks> { ... }

    // Finds the kid, builds DecodingKey (RSA/EC/EdDSA), returns (key, alg).
    pub async fn get_decoding_key(&self, kid: &str) -> Result<(DecodingKey, Algorithm)> { ... }
}
```

---

## Configuration Reference

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `CITADEL_KEYCLOAK_URL` | *(required; testing mode: `http://localhost:8080`)* | Keycloak base URL incl. any path prefix (`/auth` for Keycloak < 17); trailing `/` trimmed; **required** in production mode (the localhost default applies only with `CI_TESTING` set) |
| `CITADEL_KEYCLOAK_REALM` | `data-warehouse` | Keycloak realm name |
| `CITADEL_KEYCLOAK_CLIENT_ID` | `citadel` | Expected `aud` (needs a Keycloak audience mapper) |
| `CITADEL_ALLOWED_ALGORITHMS` | `RS256` | Allowed JWT algorithms, any of `RS256`, `RS384`, `RS512`, `ES256`, `ES384`, `EdDSA`; anything else is a startup error |
| `CITADEL_JWKS_REFRESH_SECS` | `60` | JWKS cache refresh interval (minimum 60) |
| `CITADEL_JWKS_MAX_STALE_SECS` | `86400` | How long the last good JWKS may be used while Keycloak is unreachable (≥ refresh interval) |
| `CITADEL_TOKEN_LEEWAY_MS` | `5000` | `exp`/`nbf` clock-skew leeway (maximum 60000) |
| `CITADEL_JOB_CALLBACK_SECRET_FILE` | `/etc/citadel/secrets/callback-secret` | Path to the master secret from which per-job keys are derived (Citadel only; never mounted into job pods) |
| `CITADEL_BARBICAN_CLIENT_ID` | (none) | Client ID for the Citadel → Barbican service token |
| `CITADEL_BARBICAN_CLIENT_SECRET` | (none) | Client secret (env var; from a Kubernetes Secret) |
| `CITADEL_BARBICAN_SERVICE_TOKEN_FILE` | (none) | Static token file, testing mode only (rejected in production mode) |

Auth variables are parsed by `common::AuthConfig::from_env_prefixed("CITADEL")` (D10); malformed numbers abort startup naming the variable. `CITADEL_KEYCLOAK_CLIENT_SECRET` and the unprefixed `KEYCLOAK_*` names are no longer read. See [Configuration](configuration.md#keycloak-authentication).

### Example Configuration

```bash
# Keycloak / JWT
export CITADEL_KEYCLOAK_URL="http://localhost:8080"
export CITADEL_KEYCLOAK_REALM="data-warehouse"
export CITADEL_KEYCLOAK_CLIENT_ID="citadel"

# JWT validation
export CITADEL_ALLOWED_ALGORITHMS="RS256"
export CITADEL_JWKS_REFRESH_SECS="60"
export CITADEL_TOKEN_LEEWAY_MS="5000"

# Master secret for per-job keys
export CITADEL_JOB_CALLBACK_SECRET_FILE="/etc/citadel/secrets/callback-secret"
```

---

*See also:*
- [API Reference](api-reference.md) - Endpoint role requirements
- [Architecture](architecture.md) - Security architecture
- [Configuration](configuration.md) - All environment variables
