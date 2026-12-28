# Authentication (JWT / Keycloak)

This document covers the `auth` feature of `common`: how Barbican and Citadel load their Keycloak/JWT settings, how the shared middleware state is built, and why it is designed this way (decision **D10**).

## Table of Contents

- [Overview](#overview)
- [Loading Configuration](#loading-configuration)
- [Environment Variables](#environment-variables)
- [Derived URLs: Issuer and JWKS](#derived-urls-issuer-and-jwks)
- [Validation Rules](#validation-rules)
- [Building the Middleware State](#building-the-middleware-state)
- [Role Checks](#role-checks)
- [Service-to-service tokens](#service-to-service-tokens)
- [Design Decision D10](#design-decision-d10)
- [Leeway Units (fixed)](#leeway-units-fixed)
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
- The old unprefixed `AuthConfig::from_env()` (which read `KEYCLOAK_URL`, `KEYCLOAK_REALM`, ...) has been **removed**. Unprefixed variables, and variables carrying another service's prefix, are ignored.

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
| ~~`{P}_REQUIRED_ROLES`~~ | — | **Removed**; setting it is a startup error. Roles are fixed per route: see [Role Checks](#role-checks). |
| `{P}_ALLOWED_ALGORITHMS` | `RS256` | Comma-separated allow-list, any of `RS256`, `RS384`, `RS512`, `ES256`, `ES384`, `EdDSA` (`SUPPORTED_ALGORITHMS`). |
| `{P}_JWKS_REFRESH_SECS` | `60` | JWKS cache refresh interval; minimum `60`. |
| `{P}_JWKS_MAX_STALE_SECS` | `86400` | How long the last good JWKS may be used while Keycloak's JWKS endpoint is unreachable; must be ≥ `{P}_JWKS_REFRESH_SECS`. See [JWKS Cache](#jwks-cache). |
| `{P}_TOKEN_LEEWAY_MS` | `5000` | Clock-skew leeway for `exp`; maximum `60000`. Converted to whole seconds, rounding up; see [Leeway Units](#leeway-units-fixed). |
| `CI_TESTING` (global, unprefixed) | unset | **Testing mode** when set to any non-empty value; otherwise production mode. See [Run Mode](#run-mode-production-by-default). |

List values are split on `,`, trimmed, and empty entries dropped. Numeric values that fail to parse produce a `ConfigError::InvalidValue` naming the full variable, e.g. `CITADEL_JWKS_REFRESH_SECS must be a non-negative integer, got 'abc'`.

`*_KEYCLOAK_CLIENT_SECRET` was removed: validation needs no secret. Credentials for *calling* the peer service are separate, per-peer variables — see [Service-to-service tokens](#service-to-service-tokens).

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

> **Changed:** the mode used to be `PRODUCTION=true` (exact string), which is no longer read. Production checks were off by default and a typo such as `PRODUCTION=TRUE` turned them off silently. The localhost check compared only the exact default URL; it was replaced by requiring the URL in production.

## Validation Rules

`from_lookup` always validates; `validate()` / `validate_with(production, prefix)` can be called on a hand-built config. A config is rejected when:

1. the removed `{P}_REQUIRED_ROLES` is set, to any value (checked in `from_lookup` only — see [Role Checks](#role-checks));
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

**Security trade-off of the stale limit:** while Keycloak is unreachable, a key that was removed from Keycloak (e.g. because it was compromised) stays accepted until the limit. Lower `{P}_JWKS_MAX_STALE_SECS` to shorten that window, at the cost of failing authentication sooner during an outage.

Previously, an unknown `kid` did not trigger a refresh while the cache was fresh (a rotated key was rejected for up to the refresh interval); a failed refresh did not fall back to the stale keys, did not count toward the rate limit, and every request tried again; concurrent requests each fetched; and the HTTP client had no timeout, so a stalled Keycloak hung every authenticated request.

## Building the Middleware State

```rust
pub fn build_auth_state(config: &AuthConfig, service_name: &str) -> Arc<AuthMiddlewareState>;
```

`build_auth_state` replaces the per-service wiring each service used to do by hand: it creates the `JwksCache` (from `jwks_url()`, `jwks_refresh_secs` and `jwks_max_stale_secs`), wraps it in a `JwtValidator`, and returns an `AuthMiddlewareState` for `service_name` that admits **`admin` only**. Routers derive one state per route group with `AuthMiddlewareState::requiring(roles)` and pass it to `axum::middleware::from_fn_with_state(state, common::auth_middleware)`.

```rust
let auth_config = AuthConfig::from_env_prefixed("CITADEL")?;
let auth_state = common::build_auth_state(&auth_config, "citadel");
```

---

## Role Checks

`auth_middleware` validates the Bearer token, then requires that the token's client roles for `service_name` (`resource_access.{service_name}.roles`) contain any of the route group's `required_roles`, or `admin`. Rejections are JSON `AppError` bodies: `401 auth_error` for token problems (expired, not yet valid (`nbf`), bad signature, wrong `iss`/`aud`, missing/unknown `kid`, algorithm not allowed, or not an access token: the `typ` claim must be `Bearer`, which refuses Keycloak ID and refresh tokens signed with the same keys; only JWKS keys without `use` or with `use: sig` verify tokens), `403 forbidden`, or `503 service_unavailable` for server-side problems (JWKS unavailable, or the named key is published in a form that cannot be used: unsupported key type/curve/algorithm, or an EC curve that does not match the key's algorithm). One mapping decides 401 vs 503: `AuthError::is_server_side`, shared with `From<AuthError> for StatusCode` (they used to disagree on key errors).

EC keys: `ES256` needs curve `P-256`, `ES384` needs `P-384`. A JWK without `alg` gets one from its type and curve (`RSA` → `RS256`, `EC` P-256/P-384 → `ES256`/`ES384`, `OKP` → `EdDSA`).

The decision is the public `is_authorized(claims, service, required_roles)`. It **fails closed**: an empty `required_roles` list admits `admin` only. (It used to disable the role gate entirely, so any valid token passed. Barbican used that for its internal routes, which let any Barbican user fabricate inbox state.)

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

**Decision (replaces `{P}_REQUIRED_ROLES`):** the role gate used to be one configurable list per service, "any listed role passes", in front of all user routes, with some handlers adding their own hard-coded `can_read`/`can_write` checks. Barbican's handlers had none, so a `read`-only user could create, publish and delete inboxes. Two mechanisms could also disagree: a renamed role in the list would pass the gate but fail a hard-coded check. Now there is one mechanism, in the router, where a new route cannot be added without choosing its roles. The `Claims::can_read`/`can_write`/`is_internal` helpers were removed (the last checked a role, `internal`, that nothing used). Configurable role *names* were considered and not adopted: nothing needs them, and fixed names keep the router the single source of truth. A leftover `{P}_REQUIRED_ROLES` is a startup error rather than ignored, because whoever set it believed it restricted access.

Handlers keep their `Extension<Claims>` extractor even where they no longer read it: a route mounted without the auth layer then fails (500) instead of serving the request unauthenticated.

### Identity claims

`Claims` keeps `preferred_username` as a field and every other claim not
named in the struct in `Claims.extra` (`#[serde(flatten)]`), so
deployment-specific claims can be read by name.
`Claims::posix_identity(uid_claim, gid_claim, ids)` returns the caller as
a `models::InboxOwner { username, uid, gid }`: ids may be JSON numbers,
numeric strings, or a one-element list of either; missing, non-numeric,
ids outside the `common::ids::IdRange` or reserved (`nobody`, 65535,
`(uid_t)-1`) are an `IdentityError` naming the claim. The same range rule is
applied by the setuid helper and Citadel's take-over step. Barbican uses it for inbox ownership (Barbican authentication,
"Inbox Ownership").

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

  The lock used to be held across the HTTP request, so while Keycloak was slow every outgoing call waited although the cached token was still valid for another 30 s. The cache lock is now held only to read or replace the token.
- **Client credentials**: `POST token_url` with `grant_type=client_credentials`, `client_id`, `client_secret` (10 s HTTP timeout). Refresh is scheduled 30 s before `expires_in` runs out, capped at half the lifetime for short-lived tokens.
- **Static file**: the token's `exp` is decoded **without signature verification**, only to schedule the next re-read (same 30 s / half-lifetime rule); the peer still verifies the token. Without a readable `exp`, the file is re-read every 60 s.
- `invalidate().await` drops the cached token. Both service clients call it after a `401` from the peer and retry once.
- Failures (unreachable Keycloak, non-2xx token response, unreadable file) return `AuthError::TokenRequestFailed`, which maps to `503 Service Unavailable`. Only the HTTP status of a failed token response is logged, never its body or the secret.

### Keycloak requirements

- **Audience mapper**: the peer validates `aud` against its own `{Q}_KEYCLOAK_CLIENT_ID` (`aud` may be a string or a list; it must contain the client ID, and Keycloak often adds `account` too), so the caller's client needs an audience mapper that adds the **peer's client ID** to `aud` (Citadel's token must contain `barbican`; Barbican's must contain `citadel`).
- **Issuer**: the token is issued by the caller's realm (`token_url()`), so both services must use the same Keycloak URL and realm for the peer's `iss` check to pass.
- **Roles**: the `barbican` client's service account needs the Citadel client role `write`. Citadel's service account needs the Barbican client role `citadel`, and nothing else should hold it.

---

## Design Decision D10

**Decision:** one shared auth-config parser in `common`, reading service-owned, prefixed environment variables.

| Aspect | Choice | Rationale |
|--------|--------|-----------|
| Parser | Single `AuthConfig::from_lookup` in `common` | Previously both services validated tokens with `common`'s unprefixed `AuthConfig::from_env()`, while each service's own config *also* parsed `{SERVICE}_KEYCLOAK_*` fields that the validator never used — so the documented variables had no effect. One parser, called with the service prefix, removes the duplicate. |
| Namespace | `{SERVICE}_*` prefix chosen by the service | Barbican and Citadel can run in one environment (or one `.env`) with different realms, clients or roles without collisions; every other service setting is already prefixed. |
| Path prefix | Part of `{P}_KEYCLOAK_URL`, not hard-coded | The old `AuthConfig` always inserted `/auth/` before `/realms/`, which breaks Keycloak 17+ (no `/auth` context path). Making the prefix part of the base URL supports both generations. |
| Testability | `from_lookup` takes a closure | Tests no longer mutate process-global env vars, which raced under parallel `cargo test`. |
| Roles | Not configuration (see [Roles per route](#roles-per-route-commonauthroles)) | Originally `{P}_REQUIRED_ROLES`; replaced because one "any role passes" list cannot tell read from write. |
| Default audience | Lowercased prefix | Matches the Keycloak client names (`barbican`, `citadel`) without extra configuration. |

**Consequences:** deployments must set prefixed variables (see the root [README upgrade notes](../../../README.md#upgrading)); unprefixed `KEYCLOAK_*` variables are silently ignored.

---

## Leeway Units (fixed)

`jsonwebtoken::Validation::leeway` is in **seconds**. `AuthConfig::leeway_secs()` converts `{P}_TOKEN_LEEWAY_MS` to whole seconds, rounding up (5000 ms → 5 s, 1500 ms → 2 s). Before this fix the millisecond value was passed through unconverted, so the 5000 ms default allowed 5000 s (≈ 83 min) of slack on `exp`/`nbf`.

---

## See also

- [README.md](README.md) - Main index
- [infrastructure.md](infrastructure.md) - `AppError` mapping for `auth_error` / `forbidden`
- [testing.md](testing.md) - `test-utils` auth mocks (runtime RSA key, signed test tokens, mock Keycloak)
- [Barbican configuration](../../barbican/src/docs/configuration.md)
- [Citadel configuration](../../citadel/src/docs/configuration.md)
