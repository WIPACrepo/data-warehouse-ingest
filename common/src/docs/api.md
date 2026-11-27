# API Wire Types (`common::api`)

The JSON bodies exchanged between Barbican and Citadel, defined once and used
by both services (decision **D-B1.5**).

## Table of Contents

- [Why This Module Exists](#why-this-module-exists)
- [The Rule](#the-rule)
- [Type Reference](#type-reference)
- [Contract Tests](#contract-tests)
- [Changing a Wire Type](#changing-a-wire-type)

---

## Why This Module Exists

Barbican and Citadel are deployed separately and talk over HTTP. Each used to
define its own copy of every request and response body, and the copies
drifted:

- Barbican expected Citadel's trigger response to be `{job_id, message}`.
  Citadel actually sent `{inbox_id, inbox_path, status}` (create) or
  `{job_id, inbox_id, status, job_type}` (publish/delete). Every successful
  trigger therefore failed to parse, and Barbican marked healthy inboxes
  `failed`.
- A unit-test stub returned the shape Barbican expected, not the one Citadel
  sent, so the tests passed.

With one shared definition, a mismatch like this is a compile error.

## The Rule

> **Anything that crosses the Barbican ↔ Citadel boundary is defined in
> `common::api`.**

- Senders build these types; receivers decode them (`Json<T>`).
- The module needs only `serde`, so it has **no feature gate**
  (`cargo check -p common --no-default-features` covers it).
- Field attributes such as `#[serde(default)]` are part of the contract.
- Service-internal bodies (e.g. Barbican's user-facing
  `PublishInboxResponse`, Citadel's job callback from `citadel-job`) stay in
  their service; they do not cross between the two services.

## Type Reference

### Barbican → Citadel (operation triggers)

| Endpoint (on Citadel) | Request | Success response |
|---|---|---|
| `POST /api/v1/inbox/{id}/create` | `CreateInboxRequest { destination, warehouse_path }` (Citadel refuses an unknown `destination` with 400) | 201 `CreateStartedResponse { inbox_id, inbox_path, status }` |
| `POST /api/v1/inbox/{id}/publish` | `{}` | 202 `JobStartedResponse { job_id, inbox_id, status, job_type, message }` |
| `POST /api/v1/inbox/{id}/delete` | `{}` | 202 `JobStartedResponse` |

`JobStartedResponse.message` is `#[serde(default)]`, so a Citadel that
predates the field still parses.

### Citadel → Barbican (state-transition actions)

Every action returns `200` with the updated `InboxDB`
([models.md](models.md)).

| Endpoint (on Barbican) | Request |
|---|---|
| `create/start`, `publish/start`, `delete/start` | `StartRequest { job_id }` |
| `create/progress`, `publish/progress` | `TransferProgressRequest { job_id, phase, total_files, processed_files, total_bytes, transferred_bytes }` |
| `delete/progress` | `DeleteProgressRequest { job_id, phase, total_files, processed_files, total_bytes, deleted_bytes }` |
| `create/complete` | `CreateCompleteRequest { job_id, inbox_path }` |
| `publish/complete` | `PublishCompleteRequest { job_id, files_transferred, total_bytes, protected_path }` |
| `delete/complete` | `DeleteCompleteRequest { job_id }` |
| `create/failure` | `CreateFailureRequest { job_id, error_code, error_message, total_bytes, transferred_bytes }` |
| `publish/failure` | `PublishFailureRequest { job_id, error_code, error_message, files_transferred, total_bytes }` |
| `delete/failure` | `DeleteFailureRequest { job_id, error_code, error_message, total_bytes, deleted_bytes }` |

Counters on progress and failure requests default to `0` when missing.
`PublishCompleteRequest.protected_path` is accepted but not used by Barbican.

**Why some types are shared and others are not.** Progress for create and
publish has exactly the same shape, so one type serves both. The three
failure types differ in their optional counters, so each keeps its own type;
merging them into one superset type would make every endpoint accept fields
that mean nothing to it.

### Both directions: errors

| Type | Shape |
|---|---|
| `ErrorBody` | `{ "error": "<snake_case_code>", "message": "<detail>" }` |

`AppError::into_response` ([infrastructure.md](infrastructure.md)) emits this
body for every error in both services. Each service's client decodes it to
keep the peer's message, e.g. Barbican passes Citadel's "publish queue is
saturated" text through to the user.

## Contract Tests

`common/src/tests/api_tests.rs` decodes a **literal JSON fixture** of each
type and re-encodes it, so the JSON format itself is pinned. It also checks:

- missing counters default to `0`;
- `JobStartedResponse` without `message` still parses;
- the old, wrong `{job_id, message}` shape is **rejected** (regression test).

## Changing a Wire Type

The two services may be deployed at different times, so:

1. **Adding a field:** make it `#[serde(default)]` (or `Option`) so the
   older peer's messages still parse.
2. **Removing or renaming a field:** first stop *reading* it in the
   receiver, deploy, then stop *sending* it.
3. Update the fixture in `api_tests.rs` and the tables above.
