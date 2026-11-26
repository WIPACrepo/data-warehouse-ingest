# e2e — Barbican + Citadel End-to-End Tests

A **test-only** workspace crate (`publish = false`) that runs Barbican and
Citadel together and drives them over HTTP, the way production does.

## Why a Separate Crate (D-B1.6)

End-to-end tests need both services in one test binary. Putting them in
either service (e.g. Citadel taking `barbican` as a dev-dependency) would
couple the two services' builds. In this crate:

- neither `barbican` nor `citadel` depends on the other, not even for tests;
- only this crate depends on both, and only as **dev-dependencies**;
- versions come from the workspace `Cargo.toml` (`barbican = { path =
  "barbican" }`, `citadel = { path = "citadel" }`).

**Layout exception.** The project convention is that each crate has
`src/tests/`. This crate has no code to unit-test: `src/lib.rs` is an empty
placeholder (Cargo needs a target), and all tests are integration tests in
`tests/`, as the convention requires for tests that need services like
MongoDB.

## What the Tests Cover

`tests/publish_delete.rs` (REVIEW.md rev. 2, B1/B2):

| Test | Checks |
|---|---|
| `test_publish_through_barbican` | Barbican returns 202 with Citadel's `job_id`; the inbox is already `publishing` under that job; completing the job makes it `published` |
| `test_second_publish_is_conflict` | A second publish gets 409; Citadel has exactly one job |
| `test_full_publish_queue_is_429_and_inbox_stays_ready` | Citadel's 429 reaches the user; the inbox stays `ready`; no job row is left |
| `test_delete_through_barbican` | 202 with `job_id`, `deleting`, then `deleted` |
| `test_failed_publish_then_delete` | A failed publish leaves the inbox `failed`; it can then be deleted |

`tests/ownership.rs` (DESIGN_GOALS F11):

| Test | Checks |
|---|---|
| `test_inbox_belongs_to_its_creator` | The owner comes from the token; another user gets 404 on get/publish/delete (no job is created), an empty list, and 403 for `?owner=`; an admin sees, filters by owner and deletes |
| `test_create_needs_an_identity` | A token whose uid is below the minimum cannot create an inbox (403) |

Every test starts by creating an inbox through Barbican and waiting for
Citadel to make it `ready`, so the create path is covered too. Requests are
sent as the user `e2e-user` (uid/gid 5000) unless a test uses
`Harness::barbican_as` with `Harness::token_for`. Citadel runs with
`CITADEL_INBOX_OWNERSHIP=off`: the harness is unprivileged, so the chown
steps are covered by the `citadel` crate's unit and process tests instead.

## How the Harness Works

`tests/support/mod.rs` starts, per test:

- a **mock Keycloak** (`common::test_utils::start_test_keycloak`) that serves
  the JWKS both services validate against;
- **Barbican** (`barbican::create_app`) and **Citadel**
  (`citadel::create_app`) on ephemeral ports, each configured with the other's
  URL;
- a throwaway **MongoDB database** (`e2e_<ObjectId>`), dropped at the end.

Details:

- **Service tokens** are token files (`ServiceTokenSource::StaticFile`)
  signed by the mock Keycloak with the audience and roles each peer requires:
  `aud=citadel` + `write` for Barbican → Citadel, `aud=barbican` + the
  Barbican `citadel` role (`barbican::INTERNAL_ROLE`) for Citadel → Barbican.
- **Jobs do not run.** Citadel uses a `ScriptedExecutor` that only records
  submissions. A test finishes a job by POSTing Citadel's real
  `/api/v1/job/callback` with a Citadel `admin` JWT (the operator path),
  which drives the real completion forwarding to Barbican. This keeps the
  tests independent of the `citadel-job` binary and its filesystem layout,
  which have open issues of their own (REVIEW.md B4, B5, B12).
- **Not started:** Barbican's metrics refresh loop runs, but Citadel's
  job-status poller and both metrics servers do not.

## Running

```bash
# Needs MongoDB; MONGODB_URI defaults to mongodb://localhost:27017
cargo test -p e2e --features integration-tests

# Also run by the workspace integration alias (CI)
cargo test-integration
```

Without `--features integration-tests` the test file compiles to nothing, so
plain `cargo test` skips it.
