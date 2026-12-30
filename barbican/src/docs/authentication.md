# Authentication & Authorization

What is specific to Barbican: the roles each route needs, inbox ownership, and
its service accounts. Token format, validation, JWKS caching and error
responses are the same in both services and are described in
[common: Authentication](../../../common/src/docs/auth.md).

## Table of Contents

- [Overview](#overview)
- [Role-Based Access Control](#role-based-access-control)
- [Inbox Ownership](#inbox-ownership)
- [Service Accounts](#service-accounts)
- [Startup Wiring](#startup-wiring)

---

## Overview

All routes except `/health` and `/ready` need a Keycloak access token
(`Authorization: Bearer <token>`) with `barbican` in `aud`.

| Topic | Where |
|-------|-------|
| Token claims and how to get a token | [Access Tokens](../../../common/src/docs/auth.md#access-tokens) |
| Validation steps, `401`/`403`/`503` bodies | [Token Validation](../../../common/src/docs/auth.md#token-validation), [Rejections](../../../common/src/docs/auth.md#rejections) |
| Signing keys and Keycloak outages | [JWKS Cache](../../../common/src/docs/auth.md#jwks-cache) |
| `BARBICAN_KEYCLOAK_*` and related variables | [Environment Variables](../../../common/src/docs/auth.md#environment-variables) with `{P}` = `BARBICAN` |
| Problems with tokens | [Troubleshooting](../../../common/src/docs/auth.md#troubleshooting) |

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

> **Trust model**: the internal routes share the
> public listener, and Keycloak puts `barbican` in `aud` for every user with
> any Barbican role. These routes therefore require the `citadel` role,
> and Keycloak role assignment is the trust boundary: grant `citadel` to
> Citadel's service account and nothing else. See
> [DD-30](../../../DESIGN_GOALS.md#dd-30-a-dedicated-role-for-barbicans-internal-routes).

### Where Roles Are Checked

Only in the router. `create_app` gives each route group its own role set:
`READERS` for reads, `WRITERS` for changes, `[INTERNAL_ROLE]` (`citadel`) for
the internal routes. See
[common: Roles per route](../../../common/src/docs/auth.md#roles-per-route-commonauthroles).

---

## Inbox Ownership

An inbox belongs to the user who created it ([DD-24](../../../DESIGN_GOALS.md#dd-24-an-inbox-belongs-to-the-user-who-created-it)).
Roles decide *which routes* a caller may use; ownership decides *which
inboxes*:

| Caller | `GET`/`DELETE /inbox/{id}`, `POST /inbox/{id}/publish` | `GET /inbox` |
|--------|-------------------------------------------------------|--------------|
| Owner | allowed | own inboxes |
| `admin` | allowed for any inbox | all inboxes; `?owner=<username>` filters |
| Other user | `404 inbox_not_found` (same as a missing id) | own inboxes; `?owner=` → `403` |

`POST /inbox` records the caller as owner, from these claims:

| Claim | Requirement |
|-------|-------------|
| `preferred_username` | Required; identifies the owner |
| `uidNumber` / `gidNumber` (names configurable) | Required: integer or numeric string in `BARBICAN_MIN_UID`..=`BARBICAN_MAX_UID`. Reserved ids are always refused: `nobody`/`nogroup` (65534), 65535 and `(uid_t)-1` (4294967295, which `chown` treats as "unchanged") (`common::ids`) |

Missing or invalid identity → `403 forbidden`, and nothing is written. The
request body cannot choose the owner. The variables are in
[Configuration](configuration.md#inbox-ownership).

> **Deployment requirement**: ownership is matched on `preferred_username`,
> and the POSIX ids decide who owns the inbox directory. They must come from
> a **read-only** LDAP federation in Keycloak (users cannot change them in the
> account console or in LDAP); otherwise a user could take over another
> user's inboxes or have a directory handed to another uid.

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

| Direction | Keycloak client | Needs |
|-----------|-----------------|-------|
| Citadel → Barbican (`*/{start,progress,complete,failure}`) | Citadel's (`CITADEL_BARBICAN_CLIENT_ID`) | `barbican` in `aud`; Barbican client role `citadel`, granted to nothing else |
| Barbican → Citadel (`POST /api/v1/inbox/{id}/{create,publish,delete}`) | Barbican's (`BARBICAN_CITADEL_CLIENT_ID`) | `citadel` in `aud`; Citadel client role `write` |

Variables, startup rules, caching and the Keycloak setup of both accounts are
in [common: Service-to-service tokens](../../../common/src/docs/auth.md#service-to-service-tokens).

---

## Startup Wiring

Barbican has no auth code of its own.

```rust
// main.rs — fail fast, before connecting to MongoDB
let auth_config = AuthConfig::from_env_prefixed("BARBICAN")?; // BARBICAN_KEYCLOAK_*, ...
// lib.rs::serve
let auth_state = common::build_auth_state(&auth_config, "barbican");
let citadel_token = citadel_token.map(|s| Arc::new(ServiceTokenProvider::new(s)));
let state = Arc::new(AppState::new(store, config, auth_state, citadel_token));
```

`create_app` derives one state per route group with
`AuthMiddlewareState::requiring`.

---

*See also:*
- [common: Authentication](../../../common/src/docs/auth.md) - Tokens, validation, variables
- [API Reference](api-reference.md) - Endpoint documentation
- [Configuration](configuration.md) - Environment variables
