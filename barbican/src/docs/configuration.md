# Configuration

Complete guide to configuring Barbican via environment variables.

## Table of Contents

- [Overview](#overview)
- [Required Configuration](#required-configuration)
- [HTTP Server](#http-server)
- [MongoDB](#mongodb)
- [Keycloak Authentication](#keycloak-authentication)
- [Citadel Integration](#citadel-integration)
- [Warehouse-path containment](#warehouse-path-containment)
- [Inbox Ownership](#inbox-ownership)
- [Observability](#observability)
- [Example Configurations](#example-configurations)

---

## Overview

Barbican is configured entirely through environment variables, loaded once at
startup by three independent loaders (`barbican/src/main.rs`):

| Loader | Source | Variables |
|--------|--------|-----------|
| `Config::from_env()` | `barbican/src/config.rs` | Service settings: bind address, MongoDB, Citadel client, Prometheus port |
| `AuthConfig::from_env_prefixed("BARBICAN")` | `common/src/auth/config.rs` | Keycloak/JWT settings (`BARBICAN_KEYCLOAK_*`, `BARBICAN_ALLOWED_ALGORITHMS`, ...) |
| `ServiceTokenSource::from_env("BARBICAN", "CITADEL", &auth_config)` | `common/src/auth/service_token.rs` | Bearer token for Barbican → Citadel calls (`BARBICAN_CITADEL_CLIENT_ID`/`_CLIENT_SECRET` or `_SERVICE_TOKEN_FILE`) |

`Config::default()` returns the literal built-in defaults and reads **no**
environment variables; `Config::from_env()` calls
`Config::from_lookup(|name| env::var(name).ok())`, which overlays any set
variables on those defaults (tests call `from_lookup` with a map).

### Configuration Loading

```rust
// barbican/src/main.rs (abridged) — every loader fails fast, before MongoDB.
let config = match Config::from_env() {
    Ok(c) => c,
    Err(e) => {
        error!("Failed to load configuration: {e}");
        std::process::exit(1);
    }
};
let auth_config = match AuthConfig::from_env_prefixed("BARBICAN") {
    Ok(c) => c,
    Err(e) => {
        error!("Failed to load auth configuration: {e}");
        std::process::exit(1);
    }
};
// Option<ServiceTokenSource>; None (nothing configured, non-production)
// logs a warning and sends no Authorization header to Citadel.
let citadel_token = match ServiceTokenSource::from_env("BARBICAN", "CITADEL", &auth_config) {
    Ok(source) => source,
    Err(e) => {
        error!("Invalid Citadel service-token configuration: {e}");
        std::process::exit(1);
    }
};
// ... connect to MongoDB ...
serve(client, config, auth_config, citadel_token).await
```

### Validation Rules

All three loaders validate; any violation is logged and the process exits
with status 1 before MongoDB is contacted.

- `Config::from_env()`: unset variables take their defaults, but a malformed
  `BARBICAN_CITADEL_API_TIMEOUT_SECS` (`u64`), `BARBICAN_CITADEL_API_RETRY_MAX`
  (`u32`) or `BARBICAN_PROMETHEUS_PORT` (`u16`) is an error naming the
  variable (surrounding whitespace is trimmed).
- `AuthConfig::from_env_prefixed`: see
  [Keycloak Authentication](#keycloak-authentication).
- `ServiceTokenSource::from_env`: see
  [Citadel service token](#citadel-service-token).

---

## Required Configuration

Barbican runs in **production mode** unless `CI_TESTING` is set to a
non-empty value ([run mode](../../../common/src/docs/auth.md#run-mode-production-by-default)). In production mode:

- `BARBICAN_KEYCLOAK_URL` **must** be set (it has no default; testing mode
  uses `http://localhost:8080`);
- `BARBICAN_CITADEL_CLIENT_ID` and `BARBICAN_CITADEL_CLIENT_SECRET` **must**
  be set (static-file mode and no token are both rejected).

---

## HTTP Server

Configuration for the Barbican HTTP server.

| Variable | Default | Description |
|----------|---------|-------------|
| `BARBICAN_BIND_ADDRESS` | `127.0.0.1:8080` | Address and port to bind HTTP server |

### Examples

**Development:**
```bash
BARBICAN_BIND_ADDRESS=127.0.0.1:8080
```

**Production (all interfaces):**
```bash
BARBICAN_BIND_ADDRESS=0.0.0.0:8080
```

**Production (specific interface):**
```bash
BARBICAN_BIND_ADDRESS=10.0.1.5:8080
```

---

## MongoDB

Configuration for MongoDB connectivity.

| Variable | Default | Description |
|----------|---------|-------------|
| `BARBICAN_MONGODB_URI` | `mongodb://localhost:27017` | MongoDB connection string |
| `BARBICAN_MONGODB_DATABASE` | `data_warehouse` | Database name |
| `BARBICAN_MONGODB_INBOX_COLLECTION` | `inboxes` | Collection name for inbox metadata. Citadel reads the same collection: set `CITADEL_MONGODB_INBOX_COLLECTION` to the same value |

> The unique index on `{destination, warehouse_path}`
> (`uniq_destination_warehouse_path`, created
> idempotently at startup) lives in this database's `inboxes`
> collection; a duplicate insert surfaces as `409 Conflict`.

### Connection String Formats

**Single Node:**
```bash
BARBICAN_MONGODB_URI=mongodb://localhost:27017
```

**Replica Set:**
```bash
BARBICAN_MONGODB_URI=mongodb://mongo1:27017,mongo2:27017,mongo3:27017/?replicaSet=rs0
```

**With Authentication:**
```bash
BARBICAN_MONGODB_URI=mongodb://barbican:password@localhost:27017/data_warehouse?authSource=admin
```

**With TLS:**
```bash
BARBICAN_MONGODB_URI=mongodb://localhost:27017/data_warehouse?tls=true&tlsCAFile=/etc/ssl/certs/ca.pem
```

### Recommended Settings

**Production:**
```bash
BARBICAN_MONGODB_URI=mongodb://mongo1:27017,mongo2:27017,mongo3:27017/?replicaSet=rs0&readPreference=primaryPreferred
```

---

## Keycloak Authentication

Barbican's `Config` has no auth fields: `common::AuthConfig::from_env_prefixed("BARBICAN")`
reads them. The variables, their defaults, the derived issuer and JWKS URLs and
the startup checks are in
[common: Environment Variables](../../../common/src/docs/auth.md#environment-variables) and
[Validation Rules](../../../common/src/docs/auth.md#validation-rules), with `{P}` = `BARBICAN`. The
default `BARBICAN_KEYCLOAK_CLIENT_ID` is `barbican`.

```bash
BARBICAN_KEYCLOAK_URL=https://auth.example.com   # Keycloak < 17: https://auth.example.com/auth
BARBICAN_KEYCLOAK_REALM=data-warehouse-prod
BARBICAN_KEYCLOAK_CLIENT_ID=barbican-service
BARBICAN_ALLOWED_ALGORITHMS=RS256
BARBICAN_JWKS_REFRESH_SECS=300
BARBICAN_JWKS_MAX_STALE_SECS=86400
BARBICAN_TOKEN_LEEWAY_MS=5000
```

---

## Citadel Integration

Configuration for communication with the Citadel backend service.

| Variable | Default | Description |
|----------|---------|-------------|
| `BARBICAN_CITADEL_API_URL` | `http://citadel:8081` (testing mode only) | Citadel API base URL (its TLS gateway domain). **`https` required outside testing mode** (an on-path attacker could otherwise forge tokens via the JWKS, steal client secrets or replay service tokens). Redirects are not followed |
| `BARBICAN_CITADEL_API_TIMEOUT_SECS` | `30` | **Total** time a trigger may wait for Citadel, retries included (5 s connect timeout per attempt). Keep it above `CITADEL_REQUEST_TIMEOUT_SECS` (25). Running out is a `502` and is not retried; the operation may have started ([timeout budget](../../../common/src/docs/service-integration.md#timeout-budget)) |
| `BARBICAN_REQUEST_TIMEOUT_SECS` | `45` | Request timeout for Barbican's routes; must exceed `BARBICAN_CITADEL_API_TIMEOUT_SECS` (startup error otherwise), since publish/delete wait for Citadel |
| `BARBICAN_CITADEL_API_RETRY_MAX` | `3` | Maximum attempts for a trigger that could not be **delivered** (connection failure). Timeouts are never retried: the trigger is not idempotent |
| `BARBICAN_CITADEL_CLIENT_ID` | *(unset)* | Keycloak client ID for the client-credentials grant (production mode) |
| `BARBICAN_CITADEL_CLIENT_SECRET` | *(unset)* | Its client secret, read from this **environment variable** |
| `BARBICAN_CITADEL_SERVICE_TOKEN_FILE` | *(unset)* | **Development only**: path to a pre-issued JWT, re-read on every refresh |

Malformed numeric values are a startup error naming the variable.

### Citadel service token

Every Barbican → Citadel call carries a service token, configured with
`BARBICAN_CITADEL_CLIENT_ID` and `BARBICAN_CITADEL_CLIENT_SECRET` (production)
or `BARBICAN_CITADEL_SERVICE_TOKEN_FILE` (testing mode only). How the token is
fetched and cached, the startup rules, the Kubernetes Secret example and the
Keycloak setup are in
[common: Service-to-service tokens](../../../common/src/docs/auth.md#service-to-service-tokens), with
`{P}` = `BARBICAN` and `{Q}` = `CITADEL`.

With nothing configured in testing mode, Barbican logs a warning and sends no
`Authorization` header; Citadel rejects those calls.

### Automatic Trigger Configuration

Barbican automatically triggers these Citadel routes:
- Inbox creation (`POST /api/v1/inbox/{id}/create`)
- Inbox publishing (`POST /api/v1/inbox/{id}/publish`)
- Inbox deletion (`POST /api/v1/inbox/{id}/delete`)

### Example Configuration

**Development:**
```bash
BARBICAN_CITADEL_API_URL=http://localhost:8081
BARBICAN_CITADEL_API_TIMEOUT_SECS=60
BARBICAN_CITADEL_API_RETRY_MAX=5
BARBICAN_CITADEL_SERVICE_TOKEN_FILE=./dev/citadel.jwt   # dev-only static token
```

**Production** (`CI_TESTING` unset):
```bash
BARBICAN_CITADEL_API_URL=https://citadel.example.org   # https required outside testing mode
BARBICAN_CITADEL_API_TIMEOUT_SECS=30
BARBICAN_CITADEL_API_RETRY_MAX=3
BARBICAN_CITADEL_CLIENT_ID=barbican
BARBICAN_CITADEL_CLIENT_SECRET=<from a Kubernetes Secret>
```

### Retry Behavior

See [Citadel Integration: Retry Logic](citadel-integration.md#retry-logic).

---

## Warehouse-path containment

Barbican is a metadata-only service and has no file-system configuration; the
physical inbox/protected directories belong to Citadel.

Barbican has **no** `validate_path` helper (there is no such function in the
codebase). Containment of the physical warehouse path is enforced by
**Citadel**: the job's destination path (`CITADEL_PROTECTED_BASE_PATH` in the
job) + `validate_warehouse_path` reject any target outside that destination. Barbican's duplicate-path guard
is the unique `{destination, warehouse_path}` index (see [MongoDB](#mongodb)).

---

## Inbox Ownership

The owner's POSIX ids are read from the user's token
([Inbox Ownership](authentication.md#inbox-ownership)).

| Variable | Default | Description |
|----------|---------|-------------|
| `BARBICAN_UID_CLAIM` | `uidNumber` | Claim with the user's numeric uid; must not be empty |
| `BARBICAN_GID_CLAIM` | `gidNumber` | Claim with the user's numeric primary gid; must not be empty |
| `BARBICAN_DESTINATIONS` | `warehouse` | Comma-separated destination names (`a-z`, `0-9`, `-`, 1–63 characters) an inbox may publish into. Must match Citadel's destinations |
| `BARBICAN_DEFAULT_DESTINATION` | `warehouse` | Destination for a create that names none; must be one of `BARBICAN_DESTINATIONS` |
| `BARBICAN_MAX_UID` | `65533` | Highest uid/gid accepted as an owner (≥ `BARBICAN_MIN_UID`); reserved ids are always refused ([list](authentication.md#inbox-ownership)) |
| `BARBICAN_MIN_UID` | `1000` | Lowest uid/gid accepted as an owner (≥ 1); keeps root and system accounts from owning inbox directories |

## Observability

Configuration for monitoring and metrics.

| Variable | Default | Description |
|----------|---------|-------------|
| `BARBICAN_PROMETHEUS_PORT` | `9091` | Port for Prometheus metrics endpoint |

### Metrics Endpoint

```http
GET /metrics
Host: barbican:9091
```

Served from **Barbican's own registry** via
`common::start_metrics_server_with_router` (bound `0.0.0.0:{prometheus_port}`).
Two Barbican-owned instruments:

- `barbican_inboxes_total{status}` — a **gauge** refreshed on a 30 s
  background interval (`find_many` grouped by status; `set()` semantics, so
  unused status labels report 0 rather than lingering).
- `barbican_api_requests_total{endpoint,method,status}` — a per-request
  counter recorded by middleware, before authentication. `endpoint` is the
  matched route template (e.g. `/api/v1/inbox/{id}/publish/complete`) or
  `unmatched` for any path no route matches; `method` is a standard HTTP
  method or `other`. The raw path is never a label: it would let anyone
  create a new series per request (`GET /x<random>`) and grow memory here
  and in Prometheus without bound.

**Example Metrics:**
```
# HELP barbican_inboxes_total Number of inboxes by status (refreshed periodically)
# TYPE barbican_inboxes_total gauge
barbican_inboxes_total{status="active"} 5
barbican_inboxes_total{status="creating"} 0
barbican_inboxes_total{status="ready"} 45
barbican_inboxes_total{status="publishing"} 8
barbican_inboxes_total{status="published"} 120
barbican_inboxes_total{status="failed"} 3
barbican_inboxes_total{status="deleting"} 2
barbican_inboxes_total{status="deleted"} 89

# HELP barbican_api_requests_total HTTP requests handled by Barbican
# TYPE barbican_api_requests_total counter
barbican_api_requests_total{endpoint="/api/v1/inbox",method="POST",status="202"} 150
barbican_api_requests_total{endpoint="/api/v1/inbox/{id}/publish/complete",method="POST",status="200"} 12
```

### Logging

Log levels are set as described in
[common: Configuration & Logging](../../../common/src/docs/infrastructure.md#configuration--logging):

```bash
RUST_LOG=info,barbican=debug
```

---

## Example Configurations

### Development Environment

```bash
# HTTP Server
BARBICAN_BIND_ADDRESS=127.0.0.1:8080

# MongoDB
BARBICAN_MONGODB_URI=mongodb://localhost:27017
BARBICAN_MONGODB_DATABASE=data_warehouse_dev
BARBICAN_MONGODB_INBOX_COLLECTION=inboxes

# Keycloak
BARBICAN_KEYCLOAK_URL=http://localhost:8080
BARBICAN_KEYCLOAK_REALM=data-warehouse
BARBICAN_KEYCLOAK_CLIENT_ID=barbican-dev
BARBICAN_ALLOWED_ALGORITHMS=RS256
BARBICAN_JWKS_REFRESH_SECS=60
BARBICAN_TOKEN_LEEWAY_MS=5000

# Citadel
BARBICAN_CITADEL_API_URL=http://localhost:8081
BARBICAN_CITADEL_API_TIMEOUT_SECS=60
BARBICAN_CITADEL_API_RETRY_MAX=5
BARBICAN_CITADEL_SERVICE_TOKEN_FILE=./dev/citadel.jwt   # dev-only

# Observability
BARBICAN_PROMETHEUS_PORT=9091

# Logging
RUST_LOG=debug
```

### Production Environment (Kubernetes)

```bash
# HTTP Server
BARBICAN_BIND_ADDRESS=0.0.0.0:8080

# MongoDB
BARBICAN_MONGODB_URI=mongodb://mongo1:27017,mongo2:27017,mongo3:27017/?replicaSet=rs0
BARBICAN_MONGODB_DATABASE=data_warehouse
BARBICAN_MONGODB_INBOX_COLLECTION=inboxes

# Keycloak (required in production mode; CI_TESTING must not be set)
BARBICAN_KEYCLOAK_URL=https://auth.example.com
BARBICAN_KEYCLOAK_REALM=data-warehouse-prod
BARBICAN_KEYCLOAK_CLIENT_ID=barbican-service
BARBICAN_ALLOWED_ALGORITHMS=RS256,RS384,RS512
BARBICAN_JWKS_REFRESH_SECS=300

# Citadel
BARBICAN_CITADEL_API_URL=https://citadel.example.org   # https required outside testing mode
BARBICAN_CITADEL_API_TIMEOUT_SECS=30
BARBICAN_CITADEL_API_RETRY_MAX=3
BARBICAN_CITADEL_CLIENT_ID=barbican
BARBICAN_CITADEL_CLIENT_SECRET=...   # env.valueFrom.secretKeyRef, never a literal

# Observability
BARBICAN_PROMETHEUS_PORT=9091

# Logging
RUST_LOG=info,barbican=warn
```

### Docker Compose Example

```yaml
version: '3.8'

services:
  barbican:
    image: barbican:latest
    environment:
      - BARBICAN_BIND_ADDRESS=0.0.0.0:8080
      - BARBICAN_MONGODB_URI=mongodb://mongo:27017
      - BARBICAN_KEYCLOAK_URL=http://keycloak:8080
      - BARBICAN_KEYCLOAK_REALM=data-warehouse
      - BARBICAN_KEYCLOAK_CLIENT_ID=barbican
      - BARBICAN_CITADEL_API_URL=http://citadel:8081
      - BARBICAN_CITADEL_CLIENT_ID=barbican
      - BARBICAN_CITADEL_CLIENT_SECRET=${BARBICAN_CITADEL_CLIENT_SECRET}
      - BARBICAN_PROMETHEUS_PORT=9091
    ports:
      - "8080:8080"
      - "9091:9091"
    depends_on:
      - mongo
      - keycloak
      - citadel
```

---

## Configuration Validation

Each loader validates its own settings: `Config::from_lookup`
(`barbican/src/config.rs`), `AuthConfig::validate_with`
(`common/src/auth/config.rs`, see [Validation Rules](../../../common/src/docs/auth.md#validation-rules))
and `ServiceTokenSource::from_lookup` (`common/src/auth/service_token.rs`). A
failure is logged and the process exits with status 1 — it is a log line, not
an HTTP response:

```
ERROR Failed to load configuration: Invalid value for BARBICAN_PROMETHEUS_PORT: 70000
```

```
ERROR Invalid Citadel service-token configuration: Invalid configuration value: BARBICAN_CITADEL_CLIENT_ID is set but BARBICAN_CITADEL_CLIENT_SECRET is not
```

```
ERROR Failed to load auth configuration: Invalid configuration value: BARBICAN_ALLOWED_ALGORITHMS: symmetric algorithm 'HS256' not allowed
```

```
ERROR Failed to load auth configuration: Invalid configuration value: BARBICAN_JWKS_REFRESH_SECS must be a non-negative integer, got 'abc'
```

---

## Hot Reloading

**Note:** Barbican does **not** support hot reloading of configuration. Changes to environment variables require a service restart.

### Safe Restart Procedure

1. Deploy new configuration to orchestration system (Kubernetes, etc.)
2. Wait for new pod to become ready
3. Drain connections from old pod
4. Terminate old pod
5. Verify service health

---

*See also:*
- [Architecture](architecture.md) - System design overview
- [Authentication](authentication.md) - JWT and Keycloak details
- [Citadel Integration](citadel-integration.md) - Backend service configuration
