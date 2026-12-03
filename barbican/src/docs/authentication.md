# Authentication & Authorization

Comprehensive guide to JWT authentication, role-based access control, and security in Barbican.

## Table of Contents

- [Overview](#overview)
- [JWT Authentication](#jwt-authentication)
- [Token Validation](#token-validation)
- [JWKS Management](#jwks-management)
- [Role-Based Access Control](#role-based-access-control)
- [Inbox Ownership](#inbox-ownership)
- [Service Accounts](#service-accounts)
- [Security Considerations](#security-considerations)
- [Implementation Details](#implementation-details)

---

## Overview

Barbican uses **JSON Web Tokens (JWT)** for authentication and **role-based access control (RBAC)** for authorization. All API endpoints (except health checks) require valid JWT authentication.

### Authentication Flow

```
┌─────────────┐      ┌─────────────┐      ┌─────────────┐
│   Client    │      │  Keycloak   │      │   Barbican  │
└──────┬──────┘      └──────┬──────┘      └──────┬──────┘
       │                    │                    │
       │  1. Authenticate   │                    │
       │───────────────────>│                    │
       │                    │                    │
       │  2. Return JWT     │                    │
       │<───────────────────│                    │
       │                    │                    │
       │  3. API Request    │                    │
       │  (with JWT)        │                    │
       │────────────────────────────────────────>│
       │                    │                    │
       │                    │  4. Validate JWT   │
       │                    │     & Check Roles  │
       │                    │                    │
       │  5. Response       │                    │
       │<────────────────────────────────────────│
       │                    │                    │
```

---

## JWT Authentication

### Token Structure

Barbican expects JWT tokens with the following structure:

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
  "sub": "user-123",
  "iss": "http://keycloak:8080/realms/data-warehouse",
  "aud": "barbican",
  "exp": 1640000000,
  "iat": 1639996400,
  "preferred_username": "alice",
  "uidNumber": 20123,
  "gidNumber": 20000,
  "resource_access": {
    "barbican": {
      "roles": ["read", "write"]
    }
  }
}
```

`aud` may be a single string (as above) or a list, e.g.
`["barbican", "account"]`, which Keycloak issues when a token has more than one
audience. It only has to **contain** the client ID. (`Claims.aud` used to be a
`String`, so every list-`aud` token failed with 401.)

**Signature:**
- Signed with Keycloak's private RSA key
- Verified using JWKS public key

### Token Requirements

| Claim | Requirement | Description |
|-------|-------------|-------------|
| `alg` | Must be `RS256` | Algorithm whitelist enforced |
| `iss` | Must equal `{BARBICAN_KEYCLOAK_URL}/realms/{BARBICAN_KEYCLOAK_REALM}` | Issuer validation |
| `aud` | Must contain `BARBICAN_KEYCLOAK_CLIENT_ID` (default `barbican`; needs a Keycloak audience mapper) | Audience validation |
| `exp` | Must be in future (leeway `BARBICAN_TOKEN_LEEWAY_MS`, default 5000 ms) | Expiration check |
| `nbf` | Optional; if present, must not be in the future (same leeway) | Not-before check (was not checked) |
| `resource_access.barbican.roles` | Must contain required role | Authorization check |
| `preferred_username` | Required to create an inbox; identifies its owner. **Must not be editable by users** (read-only LDAP federation) | Ownership |
| `uidNumber` / `gidNumber` (names configurable) | Required to create an inbox: integer or numeric string in `BARBICAN_MIN_UID`..=`BARBICAN_MAX_UID`; `nobody`/`nogroup` (65534), 65535 and `(uid_t)-1` (4294967295, which `chown` treats as "unchanged") are always refused (`common::ids`). **Must not be editable by users** | Owner's POSIX ids |

> **Deployment requirement**: ownership is matched on `preferred_username`,
> and the POSIX ids decide who owns the inbox directory. They must come from
> a **read-only** LDAP federation in Keycloak (users cannot change them in the
> account console or in LDAP); otherwise a user could take over another
> user's inboxes or have a directory handed to another uid.

---

## Token Validation

### Validation Steps

Barbican performs the following validation checks in order:

1. **Token Format**: Verify JWT structure (header.payload.signature)
2. **Algorithm Check**: Ensure `alg` is in allowed list (default: `RS256`)
3. **Signature Verification**: Validate signature against JWKS public key
4. **Expiration Check**: Verify token not expired (leeway `BARBICAN_TOKEN_LEEWAY_MS`, default 5 s, max 60 s)
5. **Issuer Validation**: Check `iss` claim matches Keycloak realm
6. **Audience Validation**: Check `aud` claim matches client ID
7. **Role Verification**: Ensure token has required role for endpoint

### Algorithm Security

**Critical Security Measures:**

- ✅ **Whitelist Only**: Only explicitly allowed algorithms accepted
- ✅ **Reject `none`**: Algorithm `none` is explicitly rejected
- ✅ **No HMAC Fallback**: Never fall back to HMAC with public key
- ✅ **Key ID Validation**: `kid` must match a key in JWKS

Configuration:
```bash
BARBICAN_ALLOWED_ALGORITHMS=RS256
```

### Error Responses

Auth rejections return **JSON bodies** via `common::auth_middleware` (decision
D7) — never bare status codes.

**401 Unauthorized** - Missing/invalid token:
```json
{
  "error": "auth_error",
  "message": "Missing or invalid Authorization header"
}
```

**401 Unauthorized** - JWT validation failure (redacted reason):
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
  "message": "Missing required role for service 'barbican'"
}
```

**503 Service Unavailable** - the server cannot verify tokens right now: the
JWKS cannot be fetched or parsed, or the key the token names is published in
a form Barbican cannot use (unsupported key type/curve/algorithm, or an EC
key whose curve does not match its algorithm). A different token would not
help, so this is not a 401 (`AuthError::is_server_side`):
```json
{
  "error": "service_unavailable",
  "message": "JWT verification temporarily unavailable"
}
```

---

## JWKS Management

### JWKS Fetching

Barbican fetches the JSON Web Key Set (JWKS) from Keycloak:

```
GET {BARBICAN_KEYCLOAK_URL}/realms/{BARBICAN_KEYCLOAK_REALM}/protocol/openid-connect/certs
```

`BARBICAN_KEYCLOAK_URL` includes any path prefix; no `/auth/` segment is
added automatically (legacy Keycloak < 17: set it to `https://host/auth`).

Response:
```json
{
  "keys": [
    {
      "kid": "key-1",
      "kty": "RSA",
      "alg": "RS256",
      "use": "sig",
      "x5c": ["MIICqT..."]
    }
  ]
}
```

### Caching Strategy

`common::JwksCache` (see [common: JWKS Cache](../../../common/src/docs/auth.md#jwks-cache)):

- Keys are served from memory for `BARBICAN_JWKS_REFRESH_SECS` (default and minimum 60 s), then refreshed once; concurrent requests share that fetch.
- A token with an unknown `kid` (key rotation) forces a refresh at once, at most once every 10 s.
- If Keycloak is unreachable, the last good keys are used for up to `BARBICAN_JWKS_MAX_STALE_SECS` (default 24 h), with retries backing off up to 60 s; after that, `503`.
- Fetches time out after 10 s (5 s to connect).

Configuration:
```bash
BARBICAN_JWKS_REFRESH_SECS=60
BARBICAN_JWKS_MAX_STALE_SECS=86400
BARBICAN_KEYCLOAK_URL=http://keycloak:8080
BARBICAN_KEYCLOAK_REALM=data-warehouse
```

---

## Role-Based Access Control

### Available Roles

| Role | Description |
|------|-------------|
| `admin` | Full access to all endpoints |
| `write` | Create, publish, delete inboxes |
| `read` | Query inbox metadata only |
| `citadel` | Internal state-transition routes only; granted **only** to Citadel's service account (see below) |

### Endpoint Authorization

#### External Endpoints

| Endpoint | Required Roles |
|----------|----------------|
| `POST /api/v1/inbox` | `write`, `admin` |
| `GET /api/v1/inbox` | `read`, `write`, `admin` |
| `GET /api/v1/inbox/{id}` | `read`, `write`, `admin` |
| `DELETE /api/v1/inbox/{id}` | `write`, `admin` |
| `POST /api/v1/inbox/{id}/publish` | `write`, `admin` |

#### Internal Endpoints (State Transitions)

| Endpoint Pattern | Required Roles |
|------------------|----------------|
| `/api/v1/inbox/{id}/*/start` | `citadel`, `admin` |
| `/api/v1/inbox/{id}/*/progress` | `citadel`, `admin` |
| `/api/v1/inbox/{id}/*/complete` | `citadel`, `admin` |
| `/api/v1/inbox/{id}/*/failure` | `citadel`, `admin` |

`read` and `write` do **not** grant access to these routes, and `citadel`
does not grant access to the external routes. A token holding only Citadel's
own roles (`resource_access.citadel`) does not count: roles are read from
`resource_access.barbican`.

#### Public Endpoints

| Endpoint | Required Roles |
|----------|----------------|
| `GET /health` | None (public) |
| `GET /ready` | None (public) |

### Role Hierarchy

```
admin ⊃ {write, read}
write ⊃ {read}
```

- `admin` can access all endpoints
- `write` can access read endpoints and write operations
- `read` can only query inbox metadata
- `citadel` can only call the internal state-transition endpoints

> **Trust model**: the internal routes share the
> public listener, and Keycloak puts `barbican` in `aud` for every user with
> any Barbican role. They used to accept any valid token (D9), so a `read`
> user could call `publish/complete`. They now require the `citadel` role,
> and Keycloak role assignment is the trust boundary: grant `citadel` to
> Citadel's service account and nothing else. See
> [architecture decision 12](architecture.md#12-dedicated-citadel-role-for-the-internal-routes).

### Where Roles Are Checked

Only in the router. `create_app` puts each route group behind
`common::auth_middleware` with its own role set: reads with
`common::auth::roles::READERS` (`read`, `write`), changes with `WRITERS`
(`write`), the internal routes with `[INTERNAL_ROLE]` (`citadel`). `admin`
always passes. Handlers do not check roles, so a route cannot exist without
a role set chosen in the router. None of this is configurable: the removed
`BARBICAN_REQUIRED_ROLES` is a startup error if set.

Previously one configurable list (`BARBICAN_REQUIRED_ROLES`, default
`read,write`, any role passes) guarded all user routes and no handler checked
for `write`, so a `read`-only user could create, publish and delete inboxes.
See [common: Roles per route](../../../common/src/docs/auth.md#roles-per-route-commonauthroles).

---

## Inbox Ownership

An inbox belongs to the user who created it ([architecture decision 13](architecture.md#13-inbox-ownership-designgoals-f11)).
Roles decide *which routes* a caller may use; ownership decides *which
inboxes*:

| Caller | `GET`/`DELETE /inbox/{id}`, `POST /inbox/{id}/publish` | `GET /inbox` |
|--------|-------------------------------------------------------|--------------|
| Owner | allowed | own inboxes |
| `admin` | allowed for any inbox | all inboxes; `?owner=<username>` filters |
| Other user | `404 inbox_not_found` (same as a missing id) | own inboxes; `?owner=` → `403` |

`POST /inbox` records the caller as owner: `preferred_username` and the
uid/gid claims. Missing or invalid identity → `403 forbidden`, and nothing
is written. The request body cannot choose the owner.

### Keycloak setup

On the Barbican client (or a client scope it uses), add mappers so user
tokens carry:

- `preferred_username` (Keycloak's default `profile` scope already does);
- the user's numeric uid and primary gid, e.g. *User Attribute* mappers for
  the LDAP attributes `uidNumber` and `gidNumber` (claim JSON type `long`
  or `String`; both are accepted, as is a one-element list).

If the claim names differ, set `BARBICAN_UID_CLAIM` / `BARBICAN_GID_CLAIM`.
These ids become the owner of the inbox directory on the storage, so they
must be the user's real POSIX ids there.

---

## Service Accounts

Both directions between Barbican and Citadel use Keycloak service accounts.
Tokens are obtained and refreshed by the shared `common::ServiceTokenProvider`
(`common/src/auth/service_token.rs`; see
[`common/src/docs/auth.md`](../../../common/src/docs/auth.md)).

### Citadel → Barbican

Citadel sends a Bearer token to Barbican's internal
`*/{start,progress,complete,failure}` routes (configured on Citadel's side
with `CITADEL_BARBICAN_CLIENT_ID`/`CITADEL_BARBICAN_CLIENT_SECRET`). Barbican
requires a valid JWT whose `aud` contains `BARBICAN_KEYCLOAK_CLIENT_ID`
(default `barbican`) and that holds the Barbican client role `citadel`.

**Setup (Keycloak):**
1. Enable *Service accounts* (client-credentials) on the client Citadel uses
   (`CITADEL_BARBICAN_CLIENT_ID`).
2. Add an audience mapper so the token's `aud` contains `barbican`.
3. Create a client role `citadel` on the `barbican` client and grant it to
   that service account. Grant it to nothing else: any holder can rewrite
   inbox state.

### Barbican → Citadel

Barbican calls Citadel's role-gated inbox routes (`POST
/api/v1/inbox/{id}/{create,publish,delete}`), so it needs its own service
token:

**Setup (Keycloak):**
1. Enable *Service accounts* (client-credentials) on the `barbican` client.
2. Add an audience mapper so the token's `aud` contains `citadel`.
3. Grant the `barbican` service account Citadel's `write` role (Citadel's
   create/publish/delete routes accept `write` or `admin`).

**Configuration:**
```bash
BARBICAN_CITADEL_CLIENT_ID=barbican
BARBICAN_CITADEL_CLIENT_SECRET=...  # env var; in Kubernetes via env.valueFrom.secretKeyRef
```

- Barbican POSTs `grant_type=client_credentials` to
  `{BARBICAN_KEYCLOAK_URL}/realms/{BARBICAN_KEYCLOAK_REALM}/protocol/openid-connect/token`.
- The token is cached and refreshed 30 s before expiry (margin capped at half
  the lifetime).
- On a 401 from Citadel, Barbican drops the cached token and retries once.
- Rotating the secret requires a pod restart.
- `BARBICAN_CITADEL_SERVICE_TOKEN_FILE` (a pre-issued JWT, re-read on every
  refresh) is a development-only alternative; it is rejected when
  production mode (i.e. unless `CI_TESTING` is set), as is configuring neither mode. Setting both modes, or
  an ID without a secret (or vice versa), is a startup error.

> **Changed:** previously `BARBICAN_CITADEL_SERVICE_TOKEN_FILE` was read once
> at startup, so every Citadel call failed with 401 once that token expired.

See [Configuration → Citadel service token](configuration.md#citadel-service-token).

### External Client Service Accounts

For automated clients:

1. Create service account in Keycloak
2. Assign appropriate roles (`read`, `write`)
3. Use client credentials grant to obtain JWT
4. Include JWT in `Authorization: Bearer` header

### Client Credentials Grant

```http
POST /realms/data-warehouse/protocol/openid-connect/token
Host: keycloak:8080
Content-Type: application/x-www-form-urlencoded

grant_type=client_credentials
&client_id=my-service
&client_secret=service-secret
```

Response:
```json
{
  "access_token": "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9...",
  "expires_in": 300,
  "token_type": "Bearer"
}
```

---

## Security Considerations

### Token Security

- **Short-Lived Tokens**: Recommended expiration: 5-15 minutes
- **Secure Storage**: Store tokens in memory, not logs or disk
- **HTTPS Only**: Always transmit tokens over TLS
- **Token Binding**: Bind tokens to client IP when possible

### Key Management

- **Key Rotation**: Keycloak should rotate signing keys periodically
- **JWKS Cache**: Refresh cache on key rotation (detected via new `kid`)
- **Algorithm Whitelist**: Only allow strong algorithms (RS256, RS384, RS512)
- **Reject Weak Algorithms**: Explicitly reject `none`, `HS256` with public key

### Input Validation

- **Claim Validation**: Validate all required claims present
- **Type Checking**: Ensure claims are correct types (string, array, etc.)
- **Sanitization**: Sanitize string inputs to prevent injection
- **Size Limits**: Limit token size to prevent DoS

### Rate Limiting

- **JWKS Refresh**: unknown-`kid` refreshes at most every 10 s; failed fetches back off up to 60 s
- Edge rate limiting per IP / per service is **not implemented** (see
  [api-reference.md](api-reference.md#rate-limiting)); enforce at an edge
  proxy if needed.

### Audit Logging

All authentication events should be logged:

```json
{
  "timestamp": "2024-01-01T00:00:00Z",
  "event": "token_validated",
  "client_id": "my-service",
  "subject": "user-123",
  "roles": ["read", "write"],
  "endpoint": "POST /api/v1/inbox",
  "source_ip": "10.0.0.5",
  "result": "success"
}
```

---

## Implementation Details

Barbican has no auth code of its own: everything lives in `common::auth`
(see [`common/src/docs/auth.md`](../../../common/src/docs/auth.md)).

### Startup wiring (`barbican/src/main.rs`, `barbican/src/lib.rs`)

```rust
// main.rs — fail fast, before connecting to MongoDB
let auth_config = AuthConfig::from_env_prefixed("BARBICAN")?; // BARBICAN_KEYCLOAK_*, ...
// lib.rs::serve
let auth_state = common::build_auth_state(&auth_config, "barbican");
let citadel_token = citadel_token.map(|s| Arc::new(ServiceTokenProvider::new(s)));
let state = Arc::new(AppState::new(store, config, auth_state, citadel_token));
```

`build_auth_state` returns a state that admits `admin` only; `create_app`
derives one per route group with `AuthMiddlewareState::requiring` (same
validator): `READERS`, `WRITERS`, and `[INTERNAL_ROLE]` for the internal
`*/{start,progress,complete,failure}` routes. `common::is_authorized` fails
closed: `admin` always passes, and an empty list admits `admin` only.

### Claims (`common/src/auth/claims.rs`)

`preferred_username` is a typed field; every other claim not named in the
struct is kept in `Claims.extra` (so deployment-specific claim names can be
read). Role helpers take the service name, which selects
`resource_access.<service>.roles`:

| Method | Meaning |
|--------|---------|
| `get_roles(service)` | roles listed for `service` |
| `posix_identity(uid_claim, gid_claim, ids)` | the caller as an `InboxOwner` (`preferred_username` + numeric ids); `IdentityError` names what is missing or invalid |
| `has_role(service, role)` | `role` is listed |
| `is_admin(service)` | has `admin` |

### JWT validation (`common/src/auth/jwt_validator.rs`)

1. Decode the header; reject algorithms not in `BARBICAN_ALLOWED_ALGORITHMS`.
2. Look up the `kid` in the cached JWKS (`JwksCache`, refreshed every
   `BARBICAN_JWKS_REFRESH_SECS`).
3. Validate signature, `exp`, `iss` (`AuthConfig::issuer()`) and `aud`
   (`BARBICAN_KEYCLOAK_CLIENT_ID`). Leeway is `AuthConfig::leeway_secs()` —
   `BARBICAN_TOKEN_LEEWAY_MS` converted to whole seconds (rounded up), because
   `jsonwebtoken` expects seconds.

### Auth middleware (`common::auth_middleware`)

`auth_middleware(State<Arc<AuthMiddlewareState>>, Request, Next) -> Result<Response, AppError>`:
missing/invalid Bearer, or a token problem (expired, not yet valid, bad
signature, wrong `iss`/`aud`, missing/unknown `kid`, algorithm not allowed)
→ 401 `auth_error`; a server-side problem (JWKS unavailable, unusable key) →
503 `service_unavailable` (`AuthError::is_server_side`); none of the route group's `required_roles` (and not `admin`) → 403
`forbidden`; otherwise `Claims` are inserted into request extensions.

---

## Configuration Reference

### Environment Variables

Auth settings are parsed by the shared
`common::AuthConfig::from_env_prefixed("BARBICAN")`
(`common/src/auth/config.rs`, decision **D10**) — not by Barbican's `Config`.
`barbican/src/main.rs` loads them before connecting to MongoDB and exits with
status 1 on any error; the resulting `AuthConfig` is turned into middleware
state with `common::build_auth_state(&auth_config, "barbican")`.

| Variable | Default | Description |
|----------|---------|-------------|
| `BARBICAN_KEYCLOAK_URL` | `http://localhost:8080` | Keycloak base URL including any path prefix (e.g. `.../auth` for Keycloak < 17); trailing `/` trimmed |
| `BARBICAN_KEYCLOAK_REALM` | `data-warehouse` | Keycloak realm name |
| `BARBICAN_KEYCLOAK_CLIENT_ID` | `barbican` | Expected `aud` (requires an audience mapper on the Keycloak client) |
| ~~`BARBICAN_REQUIRED_ROLES`~~ | — | **Removed**: roles are fixed per route ([Where Roles Are Checked](#where-roles-are-checked)); setting it is a startup error |
| `BARBICAN_ALLOWED_ALGORITHMS` | `RS256` | Allowed JWT algorithms, any of `RS256`, `RS384`, `RS512`, `ES256`, `ES384`, `EdDSA`; anything else is a startup error |
| `BARBICAN_JWKS_REFRESH_SECS` | `60` | JWKS cache refresh interval (minimum 60) |
| `BARBICAN_JWKS_MAX_STALE_SECS` | `86400` | How long the last good JWKS may be used while Keycloak is unreachable (≥ refresh interval) |
| `BARBICAN_TOKEN_LEEWAY_MS` | `5000` | Clock-skew leeway for `exp`/`nbf` (maximum 60000) |
| `CI_TESTING` *(global)* | unset | Any non-empty value selects testing mode: `BARBICAN_KEYCLOAK_URL` may be unset (localhost default) and the Citadel service token may be missing or a static file. Unset = production mode ([details](../../../common/src/docs/auth.md#run-mode-production-by-default)) |
| `BARBICAN_CITADEL_CLIENT_ID` / `BARBICAN_CITADEL_CLIENT_SECRET` | *(unset)* | Barbican → Citadel service-account credentials (read by `ServiceTokenSource::from_env`, not `AuthConfig`); required in production mode |
| `BARBICAN_CITADEL_SERVICE_TOKEN_FILE` | *(unset)* | Development-only static Citadel token, re-read on every refresh |
| `BARBICAN_UID_CLAIM` / `BARBICAN_GID_CLAIM` | `uidNumber` / `gidNumber` | Claims holding the owner's POSIX ids ([Inbox Ownership](#inbox-ownership)); read by Barbican's `Config`; empty is a startup error |
| `BARBICAN_MIN_UID` | `1000` | Lowest uid/gid accepted for an owner; must be ≥ 1 |
| `BARBICAN_MAX_UID` | `65533` | Highest uid/gid accepted; ≥ `BARBICAN_MIN_UID`. Reserved ids are refused regardless |

Malformed numbers are a startup error naming the variable. Derived values:
issuer `{URL}/realms/{realm}`, JWKS `{URL}/realms/{realm}/protocol/openid-connect/certs`.

> **Removed:** `BARBICAN_KEYCLOAK_CLIENT_SECRET` (required at startup but never
> used) and the unprefixed `KEYCLOAK_URL`, `KEYCLOAK_REALM`,
> `KEYCLOAK_CLIENT_ID`, `REQUIRED_ROLES`, `ALLOWED_ALGORITHMS`,
> `JWKS_REFRESH_SECS`, `TOKEN_LEEWAY_MS` (previously what the auth layer
> actually read). See [Configuration](configuration.md#keycloak-authentication).

> `BARBICAN_INTERNAL_ROLES` does not exist; the state-transition endpoints
> require the fixed `citadel` role (or `admin`). See
> [Role-Based Access Control](#role-based-access-control).

### Example Configuration

```bash
# Keycloak
export BARBICAN_KEYCLOAK_URL="https://auth.example.com"
export BARBICAN_KEYCLOAK_REALM="data-warehouse"
export BARBICAN_KEYCLOAK_CLIENT_ID="barbican-service"

# JWT Validation
export BARBICAN_ALLOWED_ALGORITHMS="RS256,RS384"
export BARBICAN_JWKS_REFRESH_SECS="60"
export BARBICAN_TOKEN_LEEWAY_MS="5000"

# Roles

# Citadel Integration (secret injected from a Kubernetes Secret)
export BARBICAN_CITADEL_CLIENT_ID="barbican"
export BARBICAN_CITADEL_CLIENT_SECRET="..."
```

---

*See also:*
- [Architecture](architecture.md) - System design overview
- [API Reference](api-reference.md) - Endpoint documentation
- [Configuration](configuration.md) - Environment variables