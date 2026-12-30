# Authentication (JWT / Keycloak)

This document covers the `auth` feature of `common`, which does all JWT work for both services: what a token must contain, how it is checked and refused, how the Keycloak settings are loaded, and how roles and service tokens work. Which roles each route needs is in [Barbican authentication](../../../barbican/src/docs/authentication.md) and [Citadel authentication](../../../citadel/src/docs/authentication.md). The reasons behind the design are in [DD-28](../../../DESIGN_GOALS.md#dd-28-shared-auth-parsing-with-a-prefix-per-service) – [DD-36](../../../DESIGN_GOALS.md#dd-36-keep-the-last-good-signing-keys-during-an-outage).

## Table of Contents

- [Overview](#overview)
- [Access Tokens](#access-tokens)
- [Token Validation](#token-validation)
- [Rejections](#rejections)
- [Loading Configuration](#loading-configuration)
- [Environment Variables](#environment-variables)
- [Derived URLs: Issuer and JWKS](#derived-urls-issuer-and-jwks)
- [Run Mode](#run-mode-production-by-default)
- [Validation Rules](#validation-rules)
- [JWKS Cache](#jwks-cache)
- [Building the Middleware State](#building-the-middleware-state)
- [Role Checks](#role-checks)
- [Service-to-service tokens](#service-to-service-tokens)
- [Operational Recommendations](#operational-recommendations)
- [Troubleshooting](#troubleshooting)
- [See also](#see-also)

---

## Overview

All JWT handling lives in `common/src/auth/` behind the `auth` Cargo feature (which pulls in `jsonwebtoken`, `prometheus` and `once_cell`). Both services enable it via `common = { workspace = true, features = ["auth"] }`.

| Module | Contents |
|--------|----------|
| `config.rs` | `AuthConfig` (parse + validate), `build_auth_state` |
| `jwks_cache.rs` | `JwksCache` — fetches and caches the realm's signing keys |
| `jwt_validator.rs` | `JwtValidator` — signature, `exp`, `iss`, `aud` and algorithm checks |
| `claims.rs` | `Claims` — `resource_access` client-role helpers (`has_role`, `is_admin`); `aud` is a `Vec<String>` that accepts a JSON string or list; `exp` and `iat` accept integers or floats and drop the fractional part (RFC 7519 allows both, and some issuers send floats) |
| `middleware.rs` | `AuthMiddlewareState`, `auth_middleware`, `ClaimsExtractor` |
| `service_token.rs` | `SecretString`, `ServiceTokenSource`, `ServiceTokenProvider` — outgoing service-to-service Bearer tokens (see [below](#service-to-service-tokens)) |
| `metrics.rs` | Auth Prometheus metrics (`AUTH_REGISTRY`, `init_auth_metrics`, ...); re-exported as `common::metrics::*` |
| `error.rs` | `AuthError` (incl. `TokenRequestFailed` → `503`), `ConfigError` |

The main types are re-exported from the crate root (e.g. `common::AuthConfig`, `common::build_auth_state`, `common::ServiceTokenProvider`).

```
Client ──1. authenticate──────────▶ Keycloak
Client ◀─2. access token (JWT)───── Keycloak
Client ──3. request + Bearer JWT──▶ Service ──4. signing keys (JWKS, cached)──▶ Keycloak
                                    Service: 5. validate token, 6. check roles
Client ◀─7. response─────────────── Service
```

---

## Access Tokens

Send the token in the `Authorization: Bearer <token>` header. `{service}` is
the lowercase service name (`barbican` or `citadel`).

Header:

```json
{ "alg": "RS256", "typ": "JWT", "kid": "key-identifier" }
```

Payload (claims):

```json
{
  "typ": "Bearer",
  "sub": "user-123",
  "iss": "https://kc.example.com/realms/data-warehouse",
  "aud": ["barbican", "account"],
  "exp": 1640000000,
  "iat": 1639996400,
  "preferred_username": "alice",
  "resource_access": { "barbican": { "roles": ["read", "write"] } }
}
```

| Claim | Requirement |
|-------|-------------|
| `alg` (header) | In `{P}_ALLOWED_ALGORITHMS`; `none` and `HS*` are always refused |
| `kid` (header) | Names a key in Keycloak's JWKS |
| `typ` | `Bearer`: an access token, not an ID or refresh token |
| `iss` | Equals `{P}_KEYCLOAK_URL/realms/{P}_KEYCLOAK_REALM` |
| `aud` | A string or a list that contains `{P}_KEYCLOAK_CLIENT_ID`; needs an audience mapper in Keycloak |
| `exp` | In the future (leeway `{P}_TOKEN_LEEWAY_MS`) |
| `nbf` | Optional; if present, not in the future (same leeway) |
| `resource_access.{service}.roles` | Contains a role the route accepts, or `admin`. Roles of other clients do not count |

Barbican also needs identity claims to create an inbox
([Inbox Ownership](../../../barbican/src/docs/authentication.md#inbox-ownership)).

An automated client gets its token with the client-credentials grant of its
own Keycloak service account:

```http
POST /realms/data-warehouse/protocol/openid-connect/token
Host: kc.example.com
Content-Type: application/x-www-form-urlencoded

grant_type=client_credentials&client_id=my-service&client_secret=...
```

The response has `access_token` and `expires_in` (seconds).

---

## Token Validation

`JwtValidator::validate` checks, in this order:

1. The header decodes; `alg` is not `none` or `HS*` and is in the allow-list.
2. `kid` is present and is found in the [JWKS cache](#jwks-cache).
3. The key can be used with its algorithm. `ES256` needs curve `P-256`, `ES384` needs `P-384`. A JWK without `alg` gets one from its type and curve (`RSA` → `RS256`, `EC` P-256/P-384 → `ES256`/`ES384`, `OKP` → `EdDSA`). Only keys without `use`, or with `use: sig`, are used.
4. Signature, `exp`, `nbf`, `iss` and `aud`.
5. `typ` is `Bearer`.

`jsonwebtoken` takes the leeway in **seconds**: `AuthConfig::leeway_secs()` converts `{P}_TOKEN_LEEWAY_MS`, rounding up (5000 ms → 5 s, 1500 ms → 2 s).

---

## Rejections

Both services answer with the shared error body
([infrastructure.md](infrastructure.md#error-handling)):

| Status | `error` | `message` | When |
|--------|---------|-----------|------|
| `401` | `auth_error` | `Missing or invalid Authorization header` | No `Bearer` token |
| `401` | `auth_error` | `Token expired`, `Invalid issuer`, `Invalid audience`, `Missing key ID`, `Unknown key ID`, `Algorithm not allowed`, or `Invalid token` | The token failed validation; details are only in the log |
| `403` | `forbidden` | `Missing required role for service '{service}'` | Valid token without an accepted role |
| `503` | `service_unavailable` | Generic, with a log reference | The service cannot check tokens now: the JWKS is unavailable, or the named key is published in a form that cannot be used. A different token would not help |

`AuthError::is_server_side` alone decides between `401` and `503`; `From<&AuthError> for StatusCode` uses the same mapping.

---

## Loading Configuration

```rust
// Production: read the process environment under a service-owned prefix.
let auth_config = common::AuthConfig::from_env_prefixed("BARBICAN")?; // or "CITADEL"

// Tests: same parser, arbitrary lookup — never mutates the process env.
let auth_config = common::AuthConfig::from_lookup("CITADEL", |name| map.get(name).cloned())?;
```

- `AuthConfig::from_env_prefixed(prefix)` is a thin wrapper: `from_lookup(prefix, |n| std::env::var(n).ok())`.
- `AuthConfig::from_lookup(prefix, lookup)` is the testable core. It reads every `{prefix}_*` variable through `lookup`, applies defaults, and runs validation before returning.
- Unprefixed variables (`KEYCLOAK_URL`, ...), and variables carrying another service's prefix, are ignored.

| Service | Prefix | Call site |
|---------|--------|-----------|
| Barbican | `BARBICAN` | `barbican/src/main.rs` |
| Citadel | `CITADEL` | `citadel/src/main.rs` |

---

## Environment Variables

`{P}` is the service prefix (`BARBICAN` or `CITADEL`).

| Variable | Default | Notes |
|----------|---------|-------|
| `{P}_KEYCLOAK_URL` | `http://localhost:8080` (testing mode only) | Keycloak **base URL, including any path prefix** — e.g. `https://kc.example.com/auth` for legacy Keycloak (< 17). A trailing `/` is trimmed. Must use **`https`** outside testing mode (`common::config::check_service_url`): whoever serves the JWKS can forge any token. No override. |
| `{P}_KEYCLOAK_REALM` | `data-warehouse` | Realm name. |
| `{P}_KEYCLOAK_CLIENT_ID` | lowercased prefix (`barbican` / `citadel`) | Expected `aud` claim. Keycloak only puts the client ID into `aud` when an **audience mapper** is configured for the client. |
| `{P}_REQUIRED_ROLES` | *(must be unset)* | Setting it is a startup error. Roles are fixed per route: see [Role Checks](#role-checks). |
| `{P}_ALLOWED_ALGORITHMS` | `RS256` | Comma-separated allow-list, any of `RS256`, `RS384`, `RS512`, `ES256`, `ES384`, `EdDSA` (`SUPPORTED_ALGORITHMS`). |
| `{P}_JWKS_REFRESH_SECS` | `60` | JWKS cache refresh interval; minimum `60`. |
| `{P}_JWKS_MAX_STALE_SECS` | `86400` | How long the last good JWKS may be used while Keycloak's JWKS endpoint is unreachable; must be ≥ `{P}_JWKS_REFRESH_SECS`. See [JWKS Cache](#jwks-cache). |
| `{P}_TOKEN_LEEWAY_MS` | `5000` | Clock-skew leeway for `exp`; maximum `60000`. Converted to whole seconds, rounding up; see [Token Validation](#token-validation). |
| `CI_TESTING` (global, unprefixed) | unset | **Testing mode** when set to any non-empty value; otherwise production mode. See [Run Mode](#run-mode-production-by-default). |

List values are split on `,`, trimmed, and empty entries dropped. Numeric values that fail to parse produce a `ConfigError::InvalidValue` naming the full variable, e.g. `CITADEL_JWKS_REFRESH_SECS must be a non-negative integer, got 'abc'`.

Token validation needs no client secret. Credentials for *calling* the peer service are separate, per-peer variables — see [Service-to-service tokens](#service-to-service-tokens).

---

## Derived URLs: Issuer and JWKS

```text
issuer    = {KEYCLOAK_URL}/realms/{realm}
jwks_url  = {KEYCLOAK_URL}/realms/{realm}/protocol/openid-connect/certs
token_url = {KEYCLOAK_URL}/realms/{realm}/protocol/openid-connect/token   # AuthConfig::token_url()
```

No `/auth/` segment is hard-coded. For Keycloak 17+ (Quarkus) set the bare host; for legacy deployments include the prefix in the URL:

| `{P}_KEYCLOAK_URL` | Issuer (realm `IceCube`) |
|--------------------|--------------------------|
| `https://kc.example.com` | `https://kc.example.com/realms/IceCube` |
| `https://kc.example.com/auth/` | `https://kc.example.com/auth/realms/IceCube` |

The issuer must match the token's `iss` claim exactly, so this value must be the URL Keycloak itself advertises.

---

## Run Mode (production by default)

Services run in **production mode** unless `CI_TESTING` is set to a non-empty value (any value: `1`, `yes`, ...), which selects **testing mode** (`common::config::is_testing_mode`). Each service logs its mode at startup, as a warning in testing mode.

Testing mode relaxes exactly two things a CI runner or developer machine cannot provide:

| | Production mode | Testing mode |
|---|---|---|
| `{P}_KEYCLOAK_URL` | Required | Defaults to `http://localhost:8080` |
| Service tokens (`{P}_{Q}_*`) | Client credentials required | May be missing, or a static token file |

Every other check applies in both modes. CI sets `CI_TESTING=1` (`.github/workflows/ci.yaml`); set it for local development too. Never set it in a deployment.

## Validation Rules

`from_lookup` always validates; `validate()` / `validate_with(production, prefix)` can be called on a hand-built config. A config is rejected when:

1. `{P}_REQUIRED_ROLES` is set, to any value (checked in `from_lookup` only — see [Role Checks](#role-checks));
2. `{P}_KEYCLOAK_URL` is unset or empty in production mode (testing mode defaults it to `http://localhost:8080`), or is not an `http(s)` URL with a host (both modes);
2a. `{P}_KEYCLOAK_REALM` or `{P}_KEYCLOAK_CLIENT_ID` is empty;
3. the algorithm list is empty, contains `none` or any `HS*` algorithm, or names an algorithm other than `RS256`, `RS384`, `RS512`, `ES256`, `ES384`, `EdDSA` (`SUPPORTED_ALGORITHMS`);
4. `jwks_refresh_secs < 60`;
5. `jwks_max_stale_secs < jwks_refresh_secs`;
6. `leeway_ms > 60000`.

Services treat a `ConfigError` as fatal at startup.

---

## JWKS Cache

`JwksCache` (`common/src/auth/jwks_cache.rs`) holds Keycloak's signing keys for `JwtValidator`:

| Situation | Behaviour |
|-----------|-----------|
| Keys younger than `{P}_JWKS_REFRESH_SECS` | Served from memory. |
| Keys older than that | One refresh. Concurrent requests wait for that single fetch instead of fetching themselves. |
| Token with an unknown `kid` (key rotation) | Refresh at once, at most once every 10 s (`UNKNOWN_KID_REFRESH_INTERVAL_SECS`) counted between such forced refreshes, so made-up `kid`s cannot flood Keycloak. Such a refresh never waits for a fetch already running: it fails at once (`503`), so a slow Keycloak cannot hold a flood of connections open. Still unknown afterwards → `401`. |
| Fetch fails | The last good keys keep being used for up to `{P}_JWKS_MAX_STALE_SECS` (default 24 h) after they were fetched (metric `auth_jwks_stale_served_total`). Further attempts back off: 1 s, 2 s, 4 s … up to 60 s, reset on success (`auth_jwks_refresh_rate_limited_total`). |
| No keys, or keys older than the stale limit | `503 service_unavailable` (`JwksNotAvailable`). |
| Keycloak stalls | Fetches time out: 5 s to connect, 10 s in total. |

While Keycloak is unreachable, a key that was removed from Keycloak (e.g. because it was compromised) stays accepted until the limit. Lower `{P}_JWKS_MAX_STALE_SECS` to shorten that window, at the cost of failing authentication sooner during an outage ([DD-36](../../../DESIGN_GOALS.md#dd-36-keep-the-last-good-signing-keys-during-an-outage)).

## Building the Middleware State

```rust
pub fn build_auth_state(config: &AuthConfig, service_name: &str) -> Arc<AuthMiddlewareState>;
```

`build_auth_state` does the wiring both services need: it creates the `JwksCache` (from `jwks_url()`, `jwks_refresh_secs` and `jwks_max_stale_secs`), wraps it in a `JwtValidator`, and returns an `AuthMiddlewareState` for `service_name` that admits **`admin` only**. Routers derive one state per route group with `AuthMiddlewareState::requiring(roles)` and pass it to `axum::middleware::from_fn_with_state(state, common::auth_middleware)`.

```rust
let auth_config = AuthConfig::from_env_prefixed("CITADEL")?;
let auth_state = common::build_auth_state(&auth_config, "citadel");
```

---

## Role Checks

`auth_middleware` [validates](#token-validation) the Bearer token, then requires that the token's client roles for `service_name` (`resource_access.{service_name}.roles`) contain any of the route group's `required_roles`, or `admin`. It then inserts the `Claims` into the request extensions. Failures are listed in [Rejections](#rejections).

The check is the public `is_authorized(claims, service, required_roles)`. It **fails closed**: an empty `required_roles` list admits `admin` only.

### Roles per route (`common::auth::roles`)

Each router states, per route group, which roles it accepts; handlers do not check roles. The names are fixed:

| Set | Roles | Used for |
|-----|-------|----------|
| `roles::READERS` | `read`, `write` | read routes (`GET`) |
| `roles::WRITERS` | `write` | routes that change something (create, publish, delete) |
| `roles::ADMINS` | none (only `admin`) | operator routes (Citadel's cancel) |
| service-specific | e.g. `["citadel"]` | Barbican's internal Citadel-callback routes |

`admin` passes every route of its service. So `write` implies `read`, and `read` grants no change.

```rust
let auth = |roles: &[&str]| {
    axum::middleware::from_fn_with_state(state.auth_state.requiring(roles), common::auth_middleware)
};
let read_routes = Router::new().route("/api/v1/inbox", get(list)).layer(auth(roles::READERS));
let write_routes = Router::new().route("/api/v1/inbox", post(create)).layer(auth(roles::WRITERS));
```

Routers with the same path and different methods merge (`axum` merges the method routers), so one path can have a read and a write method with different roles.

Role names are not configurable. Setting `{P}_REQUIRED_ROLES` is a startup error ([DD-29](../../../DESIGN_GOALS.md#dd-29-roles-are-fixed-per-route-in-the-router)).

Handlers keep their `Extension<Claims>` extractor even where they do not read it: a route mounted without the auth layer then fails (500) instead of serving the request unauthenticated.

### Identity claims

`Claims` keeps `preferred_username` as a field and every other claim not
named in the struct in `Claims.extra` (`#[serde(flatten)]`), so
deployment-specific claims can be read by name.
`Claims::posix_identity(uid_claim, gid_claim, ids)` returns the caller as
a `models::InboxOwner { username, uid, gid }`: ids may be JSON numbers,
numeric strings, or a one-element list of either; missing, non-numeric,
ids outside the `common::ids::IdRange` or reserved (`nobody`, 65535,
`(uid_t)-1`) are an `IdentityError` naming the claim. The same range rule is
applied by the setuid helper and Citadel's take-over step. Barbican uses it for
[inbox ownership](../../../barbican/src/docs/authentication.md#inbox-ownership).

---

## Service-to-service tokens

Barbican and Citadel call each other with a Bearer JWT that the peer's `auth_middleware` validates:

| Caller → peer | `from_env(prefix, peer, ..)` | Peer routes |
|---------------|------------------------------|-------------|
| Citadel → Barbican | `("CITADEL", "BARBICAN")` | Barbican internal `*/{start,progress,complete,failure}` routes (Barbican role `citadel`) |
| Barbican → Citadel | `("BARBICAN", "CITADEL")` | Citadel `/api/v1/inbox/{id}/{create,publish,delete}` (Citadel role `write`) |

Implemented in `common/src/auth/service_token.rs`.

### Configuration (`ServiceTokenSource`)

`ServiceTokenSource::from_env(prefix, peer, &auth_config)` (or `from_lookup(prefix, peer, &auth_config, lookup)` for tests) reads, with `{P}` = caller prefix and `{Q}` = peer:

| Variable | Mode | Notes |
|----------|------|-------|
| `{P}_{Q}_CLIENT_ID` | `ClientCredentials` | Keycloak client of the **caller** (e.g. `citadel`). |
| `{P}_{Q}_CLIENT_SECRET` | `ClientCredentials` | Read from an **environment variable**; in Kubernetes inject it from a Secret via `env.valueFrom.secretKeyRef`. Held as `SecretString`, whose `Debug`/`Display` print `[REDACTED]`. |
| `{P}_{Q}_SERVICE_TOKEN_FILE` | `StaticFile(path)` | **Development only**: a pre-issued token, re-read from disk on every refresh. |

The token URL is `AuthConfig::token_url()` of the caller's own auth config. Empty values count as unset. Rules:

| Configured | Result |
|------------|--------|
| ID + secret | `Some(ClientCredentials { token_url, client_id, client_secret })` |
| Token file | `Some(StaticFile(path))`; **error** in production mode |
| ID without secret, or secret without ID | error |
| Credentials **and** token file | error |
| Nothing | `None` (no `Authorization` header is sent); **error** in production mode |

Errors are `ConfigError::InvalidValue` naming the variables; services treat them as fatal at startup.

Kubernetes example (Citadel calling Barbican):

```yaml
env:
  - name: CITADEL_BARBICAN_CLIENT_ID
    value: citadel
  - name: CITADEL_BARBICAN_CLIENT_SECRET
    valueFrom:
      secretKeyRef:
        name: citadel-keycloak-client   # Secret holding the client secret
        key: client-secret
```

### Fetching and caching (`ServiceTokenProvider`)

- `ServiceTokenProvider::new(source)`; `source()` returns the configuration.
- `bearer().await` returns a valid token:
  - before the refresh point: the cached token;
  - between the refresh point and expiry: the cached token **at once**, while one caller (the one that takes the refresh lock without waiting) fetches a new one; if that fetch fails the still-valid token is used and the next call tries again;
  - no token, or expired: callers wait for **one** shared fetch.

  The cache lock is held only to read or replace the token, never across the HTTP request, so a slow Keycloak does not delay calls while the cached token is valid.
- **Client credentials**: `POST token_url` with `grant_type=client_credentials`, `client_id`, `client_secret` (10 s HTTP timeout). Refresh is scheduled 30 s before `expires_in` runs out, capped at half the lifetime for short-lived tokens.
- **Static file**: the token's `exp` is decoded **without signature verification**, only to schedule the next re-read (same 30 s / half-lifetime rule); the peer still verifies the token. Without a readable `exp`, the file is re-read every 60 s.
- `invalidate().await` drops the cached token. Both service clients call it after a `401` from the peer and retry once.
- Failures (unreachable Keycloak, non-2xx token response, unreadable file) return `AuthError::TokenRequestFailed`, which maps to `503 Service Unavailable`. Only the HTTP status of a failed token response is logged, never its body or the secret.

### Keycloak requirements

- **Audience mapper**: the peer validates `aud` against its own `{Q}_KEYCLOAK_CLIENT_ID` (`aud` may be a string or a list; it must contain the client ID, and Keycloak often adds `account` too), so the caller's client needs an audience mapper that adds the **peer's client ID** to `aud` (Citadel's token must contain `barbican`; Barbican's must contain `citadel`).
- **Issuer**: the token is issued by the caller's realm (`token_url()`), so both services must use the same Keycloak URL and realm for the peer's `iss` check to pass.
- **Service accounts**: enable *Service accounts* (client credentials) on the caller's client.
- **Roles**: the `barbican` client's service account needs the Citadel client role `write`. Citadel's service account needs the Barbican client role `citadel`, and nothing else should hold it: any holder can rewrite inbox state ([DD-30](../../../DESIGN_GOALS.md#dd-30-a-dedicated-role-for-barbicans-internal-routes)).
- **Secret rotation**: the secret is read once at startup, so a new secret needs a pod restart.

---

## Operational Recommendations

- Keep access tokens short-lived (5–15 minutes) and send them only over TLS.
- Keep tokens in memory; do not write them to logs or disk.
- Rotate Keycloak's signing keys periodically. A new `kid` is picked up at once ([JWKS Cache](#jwks-cache)).
- Neither service limits request rates per client or IP; do that at an edge proxy.

---

## Troubleshooting

| Symptom | Check |
|---------|-------|
| `401` `Invalid issuer` | `iss` equals `{P}_KEYCLOAK_URL/realms/{P}_KEYCLOAK_REALM`; Keycloak < 17 needs `/auth` in the URL |
| `401` `Invalid audience` | The client has an audience mapper that adds `{P}_KEYCLOAK_CLIENT_ID` |
| `401` `Token expired` | The token's lifetime, and clock skew above `{P}_TOKEN_LEEWAY_MS` |
| `401` `Invalid token` | The token is an access token (`typ: Bearer`) from the configured realm |
| `403` | The role is a **client** role of this service, not a realm role |
| `503` on every request | The [JWKS URL](#derived-urls-issuer-and-jwks) is reachable from the service |
| Settings have no effect | The variables have the service prefix; unprefixed `KEYCLOAK_*` names are ignored |

---

## See also

- [README.md](README.md) - Main index
- [infrastructure.md](infrastructure.md) - `AppError` mapping for `auth_error` / `forbidden`
- [testing.md](testing.md) - `test-utils` auth mocks (runtime RSA key, signed test tokens, mock Keycloak)
- [Barbican configuration](../../../barbican/src/docs/configuration.md)
- [Citadel configuration](../../../citadel/src/docs/configuration.md)
