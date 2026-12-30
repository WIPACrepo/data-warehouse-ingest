# Recursive Transfer with Symlink Handling

This document describes how `citadel-job` transfers an inbox's directory tree
into the protected warehouse: recursive traversal, symlink safety, the
producer/consumer pipeline, the atomic transfer pattern, error collection,
and cleanup semantics.

The implementation lives in [`storage/transfer.rs`](../storage/transfer.rs).
See [Symlink Limitations](symlink-limitations.md) for edge cases and
[Security Considerations](security-considerations.md) for the threat model.

## Table of Contents

- [Overview](#overview)
- [Symlink Handling](#symlink-handling)
- [Loop Detection Algorithm](#loop-detection-algorithm)
- [Symlink Chain Resolution (TOCTOU Mitigation)](#symlink-chain-resolution-toctou-mitigation)
- [External Symlink Validation](#external-symlink-validation)
- [Transfer Pipeline](#transfer-pipeline)
- [Producer-Consumer Diagram](#producer-consumer-diagram)
- [Atomic Transfer Pattern](#atomic-transfer-pattern)
- [Error Collection & Cancellation](#error-collection--cancellation)
- [Checksum Verification](#checksum-verification)
- [Cleanup Behavior](#cleanup-behavior)
- [Resource Limits](#resource-limits)
  - [Byte Budget](#byte-budget)
- [Pre-Transfer Integrity Scan](#pre-transfer-integrity-scan)
- [Configuration Examples](#configuration-examples)
- [Test Examples](#test-examples)

---

## Overview

The transfer engine walks the inbox tree **recursively**, preserving the
directory structure under the warehouse path. For each file at
`inbox/subdir1/subdir2/file.txt`, the target is
`warehouse/subdir1/subdir2/file.txt`.

Public entry points:

```rust
pub async fn transfer_files(
    inbox_path: &Path,
    warehouse_path: &Path,
    config: &CitadelConfig,      // inbox settings via `config.inbox`
    parallelism: usize,
    chunk_size_mb: usize,
    audit_context: AuditContext, // optional inbox_id / job_id for audit events
) -> Result<TransferResult, TransferError>;

pub async fn transfer_files_with_metrics(
    /* same as above */ ...,
    metrics: Option<Arc<CitadelMetrics>>,
) -> Result<TransferResult, TransferError>;
```

High-level flow:

```
START
  │
  ▼
Validate warehouse path            // must stay inside CITADEL_PROTECTED_BASE_PATH (the job's destination path)
  │
  ▼
(already done by the init container: inbox taken over by the service
 account, dirs 0700 / files 0600 — storage::ownership)
  │
  ▼
Resolve inbox root                 // canonical path + (dev, ino) identity
  │
  ▼
Pre-transfer integrity scan?       // optional read-only fail-fast security walk
  │  (sums sizes for the byte budget and disk-space check)
  ▼
Byte budget (early)                // scan total ≤ min(cap, declared + tolerance)
  │
  ▼
Disk space check (10% buffer)      // statvfs on the warehouse filesystem
  │
  ▼
Prepare target base                // atomic: {name}.citadel-transfer-{ms}-{rand} temp dir
  │                                 // non-atomic: the warehouse path itself
  ▼
Produce tree walk ──bounded channel──▶ Copy workers (semaphore = parallelism)
 (inline producer, backpressure)        (chunked copy + SHA-512, verify, rename)
  │
  ▼
All copies done, no fatal errors?
  ├─ no  ──► ROLLBACK (delete temp dir / remove manifest files), inbox untouched
  │          return TransferError::TransferFailed { errors, audit_events }
  └─ yes ──► COMMIT: rename temp dir → warehouse (or keep in place)
             delete sources + remove inbox, return TransferResult
```

The producer (tree walk) runs **inline** in the transfer task, in a
`tokio::select!` loop, not in a spawned task. The bounded channel provides
backpressure: the producer blocks when `parallelism * 2` items are buffered.

---

## Symlink Handling

Three cases:

| Entry | Behavior |
|-------|----------|
| Symlink → **file** | Transferred as a **regular file** at the link's path. Content is read *through* the link; the warehouse file is a plain copy (not a link). |
| Symlink → **directory** | **Followed and recursed** into, preserving the link's path in the warehouse (contents appear under both the real directory and the link path, as in the example below). |
| **Loop / cycle** | Detected and reported as `TransferError::SymlinkLoop`; the transfer fails (see [Loop Detection Algorithm](#loop-detection-algorithm)). |

Additional cases:

- **Broken symlink** (target missing): `TransferError::BrokenSymlink` — counts
  toward the error threshold.
- **Invalid target** (null byte, control char, `..` component):
  `TransferError::InvalidSymlinkTarget`.
- **Chain too long**: `TransferError::MaxSymlinkDepthExceeded` when the link
  chain exceeds `max_symlink_depth`.
- **External target**: rejected (`ExternalSymlinkNotAllowed`) unless the
  canonical target is under an allowed root and outside Citadel's areas
  (see [External Symlink Validation](#external-symlink-validation)); then
  followed (the **symlink itself** is
  transferred at its inbox-relative position; the external source file is
  **never deleted** — cleanup is scoped to the inbox).

```
inbox/                 →  warehouse/
├── a/
│   └── data.txt
├── link_a → a         ──►  link_a/data.txt  (copied content, same as a/data.txt)
└── ext  → /elsewhere/f  ──►  ext            (regular file with f's content;
                                            /elsewhere/f survives)
```

---

## Loop Detection Algorithm

Loop detection tracks the **active recursion chain** — the set of directory
identities on the current path from the inbox root to the directory being
entered — using `(st_dev, st_ino)` pairs (Linux-specific, via
`std::os::unix::fs::MetadataExt`).

```
active_chain: HashSet<(dev, ino)>   // directories on the current path

collect(dir):
    id = (dev, ino) of canonical(dir)
    if id in active_chain ──► SymlinkLoop(dir)        # cycle on this path
    active_chain.insert(id)
    for entry in dir: ... collect(subdirs and dir symlinks)
    active_chain.remove(id)
```

Key properties:

- **Insert on entry, remove on exit** — only ancestors are considered, so
  *sharing* a directory via two sibling symlinks is **not** a false loop
  (each sibling recursion re-enters the shared dir with a clean chain).
- **The inbox root is not pre-seeded.** The top-level `collect(inbox_root)`
  inserts it on entry; a symlink that points back at the root (e.g.
  `inbox/sub/root → inbox`) therefore *is* caught — and normal transfers do
  not self-trigger.
- Because the identity is the *resolved* `(dev, ino)`, hard-linked
  directories are impossible on POSIX, and a directory reached through any
  number of symlinks is recognized the moment its inode reappears on the
  chain.

**Two loop classes are caught by two mechanisms:**

1. **Directory loops** (a dir, or symlink-to-dir, reachable from itself
   through the tree): active-chain detection above.
2. **Chain cycles** (e.g. `link_a → link_b → link_a`, where every step is a
   *symlink* with distinct link inodes): caught during
   [`resolve_symlink_chain`](#symlink-chain-resolution-toctou-mitigation)
   with a per-resolution visited-link set, so the error is
   `SymlinkLoop`, not a depth-limit false positive.

---

## Symlink Chain Resolution (TOCTOU Mitigation)

`resolve_symlink_chain(link_path, max_depth)` resolves a symlink manually:

```
current = link_path;  visited = {};  depth = 0
loop:
    depth >= max_depth ──► MaxSymlinkDepthExceeded
    target = read_link(current)         # does NOT follow the link
    validate_symlink_target(target)     # no nulls / control chars / ".."
    resolved = target (absolute) or current.parent() / target
    meta = symlink_metadata(resolved)   # lstat: does NOT follow
    if meta is a symlink:
        id = (dev, ino) of the LINK itself
        id in visited ──► SymlinkLoop           # pure chain cycle
        visited.insert(id); current = resolved; continue
    else:
        canonical = canonicalize(resolved)   # final resolution
        return (canonical, meta, depth)
```

What the manual walk provides:

- `read_link()` inspects each hop **without following it**, so the walker
  can apply validation (forbidden characters, traversal) and depth bounds
  at every hop.
- The visited set distinguishes *cycles* (`SymlinkLoop`) from *merely long*
  chains (`MaxSymlinkDepthExceeded`), and bounds the work per link.
- Rust's `symlink_metadata`/`read_link` are the non-following
  (`lstat`-based) operations used by the scan. The copy opens regular
  entries with `O_NOFOLLOW` and checks the opened file's `(dev, ino)`
  against the scan's (`open_verified_source`).

**TOCTOU note:** the scan records the `(dev, ino)` of every file it
approves (for an approved symlink, its resolved target), and the copy
worker verifies the file it actually opened against it (`O_NOFOLLOW` for
regular entries, then `fstat`). A file swapped after the scan, through any
path component, fails the transfer with `SourceChangedDuringTransfer`
instead of being copied. See
[Symlink Limitations → TOCTOU](symlink-limitations.md#toctou-vulnerabilities).

---

## External Symlink Validation

A resolved symlink target is "external" if **either** layer trips
(defense in depth):

1. **Canonical path prefix** — `canonical(target)` does not start with
   `canonical(inbox_root)`.
2. **Device comparison** — the target's `st_dev` differs from the inbox
   root's `st_dev`. This catches **bind-mounted subtrees inside the inbox**
   whose paths canonicalize under the inbox root but whose contents come
   from another filesystem.

An external symlink is allowed only if its canonical target is under an
**allowed root**, under none of the forbidden areas (the inbox base,
`/etc/citadel` and `/run/citadel`), and no component of its path contains
`.citadel-` (another publish's temporary directory or commit marker, or this
job's own output) (`ExternalPolicy`, used by the integrity scan and the
collector; [DD-22](../../../DESIGN_GOALS.md#dd-22-external-symlinks-only-into-allowed-roots),
[DD-23](../../../DESIGN_GOALS.md#dd-23-named-destinations-and-a-volume-catalog)).
Destinations, the job's own included, are readable only when a root covers
them. Roots are the `link_sources` paths
of `CITADEL_KUBE_JOB_VOLUMES_FILE` (Kubernetes) or
`CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS` (mock executor); they are
canonicalized when the transfer starts, and a root that is not mounted is
skipped. There is no owner check: see
[Risks of Allowed External Symlink Roots](symlink-limitations.md#risks-of-allowed-external-symlink-roots).

- Not allowed (every external symlink when no roots are set): rejected with
  `ExternalSymlinkNotAllowed` (audit event `ExternalSymlinkRejected`),
  counted toward the error threshold, and the remaining tree is still
  walked.
- Allowed: followed for reading. The warehouse path is computed from the
  **symlink's position in the inbox** (structure preserved), and cleanup **never deletes** the
  external source — only the inbox (and the link entries inside it) is
  removed.

---

## Transfer Pipeline

### Producer

The `Collector` walks the tree asynchronously:

- Checks the cancellation token on entry and between directory entries.
- Enforces `max_recursion_depth` (directory nesting), `max_path_length`
  (warehouse target path, in bytes), `max_total_files`, and
  `max_total_symlinks`.
- For each regular file or file-symlink: increments counters, validates
  path length, and sends `(source, target)` over the bounded channel.
- For each directory (real or symlink-to-dir): runs loop detection and
  **pre-creates the warehouse directory** (`create_dir_all`, idempotent),
  then recurses. Pre-creation means *empty subdirectories exist in the
  warehouse* and workers never race to create parents.
- Errors are funneled through `emit_error` (see below); structural errors
  (loops, depth/count limits) are returned directly, aborting the walk.

### Consumers

Copy workers are spawned per file pair and bounded by a
`Semaphore(parallelism)` held for the duration of the copy:

1. Open the source (following symlinks, as intended).
2. Stream in `chunk_size_mb` chunks **directly to the final target**
   (truncate + write + flush), computing SHA-512 over the stream. There is
   no per-file temp name.
3. Re-read the target file from disk and compare checksums
   (verifies the on-disk state, not just the in-memory digest); on mismatch
   the partial target is removed before the error is returned.
4. Report `FileInfo` (source, target, size, checksum).

On failure a worker records the error in the shared `TransferContext`
so the producer observes the cancellation promptly.
The commit/rollback step (atomic rename of the temp directory, or manifest
rollback) cleans up any partial file — see [Atomic Transfer
Pattern](#atomic-transfer-pattern).

### Producer-Consumer Diagram

```
                    bounded mpsc channel (capacity = parallelism × 2)
                    ───────────── backpressure: sender blocks ─────────────
Collector (inline) ──(source, target) pairs──────────────► select! driver
  │  walks tree, creates warehouse dirs,                          │
  │  validates symlinks, enforces limits                          │ dispatches
  │  errors → emit_error ───────────────────────────────────────► │ copy tasks
  │                                                               ▼
  └──────────── Err(error) items (sub-threshold) ─────────► JoinSet
                                                             │ Semaphore(parallelism)
                                                             ▼
                                                 copy → verify → rename
                                                             │
                                                             ▼
                                                   collected results / errors
```

The driver loop (`tokio::select!`) awaits the producer future and channel
items together; when the producer finishes, any buffered items are drained
before in-flight copies are joined.

---

## Atomic Transfer Pattern

With `atomic_transfer = true` (default):

```
0. RESUME    (rerun of an interrupted job)
                - remove stale {warehouse}.citadel-transfer-* temp dirs
                - commit marker + warehouse present → the previous run
                  committed. The marker holds the committing inbox's id:
                  if it is this inbox, remove the inbox and the marker,
                  report the committed files, done (no second copy); if it
                  is another inbox's, fail and touch nothing (an operator
                  must check the destination and remove the marker)
                - commit marker only → remove it, continue normally
1. TEMP      {warehouse}.citadel-transfer-{epoch_ms}-{random}   created next
            to the warehouse (same filesystem ⇒ rename is atomic)
2. TRANSFER  all files copied + verified into the temp tree
3. COMMIT    (success only)
                - if the warehouse path exists it must be EMPTY (it is
                  removed) — a non-empty warehouse is rejected, never clobbered
                - write the commit marker {warehouse}.citadel-commit
                  (content: the inbox id)
                - rename(temp → warehouse)
                - a failed commit removes the temp dir and marker
4. CLEANUP   remove the inbox, then the commit marker. Never fails the
            transfer (the data is already published): anything that
            cannot be removed is reported (see below)
5. ROLLBACK  (any failure before the commit)
                - remove_dir_all(temp)  ⇒ no partial data ever appears at
                  the warehouse path
                - audit event AtomicRollbackTriggered
                - metric citadel_transfer_atomic_rollbacks_total
```

`.citadel-` is reserved: `warehouse_path` segments may not contain it
(`common::warehouse`), so these sibling names always belong to the
destination they sit next to. The take-over makes every inbox directory
`0700` and service-owned before the transfer, so a rerun can always clean
up. Only the atomic mode is rerun-safe, which is why the Kubernetes executor
requires `CITADEL_INBOX_ATOMIC_TRANSFER=true`.

Because consumers only write inside the temp tree until commit, observers of
the warehouse path see either the old state or the fully new state — never a
half-transfer. In non-atomic mode (`atomic_transfer = false`), files go
straight to the warehouse and rollback on failure removes exactly the files
recorded in the manifest.

> **Per-file writes**: both modes write each file **directly to its
> final path** (truncate + write + flush) — there is no per-file temp name and
> no per-file rename, so two `{source,target}` pairs can never race on a
> shared temp name. A checksum mismatch removes the partial file before the
> worker reports the error. In atomic mode the "direct write" lands inside
> the temp transfer directory (step 2 above) and is committed by the
> directory rename; a failed run either removes the temp tree (atomic) or
> rolls back the manifest (non-atomic), so a partial file is never committed
> to the published warehouse. A partial file can exist at its
> final name only inside the in-flight temp/warehouse tree.

---

## Error Collection & Cancellation

All errors flow through a single counting point, `TransferContext`:

```rust
TransferContext { cancel_token: CancellationToken, error_count: AtomicU32, max_errors }
```

- `record_error()` increments the counter; when the **Nth** error arrives
  (N = `max_errors_before_fail`, minimum 1) the cancellation token fires.
  Semantics are exact: with N = 2, errors 1..1 are collected and processing
  continues; error 2 cancels.
- Collector errors go through `emit_error`, which:
  - returns `None` for **sub-threshold** errors — the error is forwarded on
    the channel (reported in the final result) and the walk **continues**;
  - returns `Some(err)` when this error **reached the threshold** — the
    walk aborts immediately with that specific error.
- Worker (copy) failures also `record_error()` at their origin.
- `Cancelled` items are *mechanism*, never *cause*: they are filtered out of
  the reported error list.

**Success criterion:** `success = producer_ok && !cancelled &&
collected_errors.is_empty()`. That is:

- A transfer **succeeds** only when the tree was fully walked **without any
  error**. A threshold above 1 only lets the run continue to collect more
  diagnostics (e.g. every broken symlink with `max_errors_before_fail = 5`);
  the transfer still fails with all of them and commits nothing, so
  a dataset is never published with files silently missing.
- A transfer **fails** on any collected error, when the threshold is
  reached, or when the producer
  aborts structurally (symlink loop, recursion/depth/count limits, closed
  channel) — those always fail even though they may not have reached the
  error count.

Every failure from `transfer_files` is returned as
`TransferError::TransferFailed { errors, audit_events }` — the wrapper
carries the full distinct-error list **and** the security audit trail, so
callers (`citadel-job`, `StorageManager`) can log each error and forward
audit events even when the transfer never completed.

---

## Checksum Verification

Per file, **after** the copy:

1. SHA-512 is computed over the byte stream *during* the copy.
2. The on-disk target file is then read back and hashed independently.
3. The two digests must match.

This verifies the actual on-disk state (detecting write-side corruption)
rather than trusting the in-memory digest. A mismatch removes the partial
target file and fails the worker (counted toward the threshold).

---

## Cleanup Behavior

| Outcome | Warehouse | Inbox |
|---------|-----------|-------|
| Success (atomic) | temp dir renamed into place | deleted entirely (`remove_dir_all`) |
| Success (non-atomic) | files committed in place | deleted entirely |
| Failure (atomic) | temp dir deleted — **no partial data** | **untouched** |
| Failure (non-atomic) | manifest files removed — no partial data | **untouched** |

Source deletion is scoped: `cleanup_source` only removes paths *inside* the
canonical inbox (external symlink sources are explicitly skipped), then
removes the inbox directory wholesale. On any failure, sources are never
touched.

Cleanup runs **after** the commit and never fails the transfer. An inbox that is already gone counts as cleaned
up. If entries cannot be removed (permissions, files still being written),
the result has `partial_cleanup_completed = false` and an
`InboxCleanupIncomplete` entry in `errors`, the metric
`citadel_transfer_errors_total{type="inbox_cleanup_incomplete"}` is
incremented, `citadel-job` reports `cleanup_complete: false`, and Citadel
records `inbox_cleanup_incomplete` on the (still `completed`) job. A
`published` inbox cannot be deleted through the API, so leftovers must be
removed by an operator.

---

## Resource Limits

| Config | Default | Exceeded → |
|--------|---------|------------|
| `max_recursion_depth` | 25 | `MaxRecursionDepthExceeded` (structural fail) |
| `max_path_length` | 4096 bytes | `PathTooLong` per entry (threshold-gated) |
| `max_total_files` | 100 000 | `MaxTotalFilesExceeded` (structural fail) |
| `max_total_symlinks` | 1 000 | `MaxTotalSymlinksExceeded` (structural fail) |
| `max_symlink_depth` | 10 | `MaxSymlinkDepthExceeded` per link (threshold-gated) |
| `max_symlink_references` | 10 | `MaxSymlinkReferencesExceeded` per link (threshold-gated) — symlink-farm defense: the same resolved inode referenced through more than N links |
| `max_errors_before_fail` | 1 | — (threshold for the above) |
| disk space (statvfs, +10% buffer) | — | `InsufficientDiskSpace` (pre-transfer, structural) |
| byte budget (`max_total_bytes`, declared size + tolerance) | cap required in production | `ByteLimitExceeded` — after the scan, and per chunk in the copy loop on bytes actually written (aborts the transfer; [DD-21](../../../DESIGN_GOALS.md#dd-21-a-byte-budget-per-publish)) |

---

### Byte Budget

One publish may write at most the smaller of (`storage::transfer::ByteBudget`):

- the global cap `CITADEL_INBOX_MAX_TOTAL_BYTES`;
- the inbox's declared size (`InboxDB.size`, stored on the job and passed as
  `INBOX_DECLARED_BYTES`) plus `CITADEL_INBOX_DECLARED_SIZE_TOLERANCE_PERCENT`.
  A declared size of `0` means "not declared": only the cap applies.

It is checked after the integrity scan against the scan's total (nothing has
been copied yet), and in the copy loop, per chunk, against the bytes all
workers have written (`TransferCounters::reserve_bytes`). Exceeding it aborts
the transfer; nothing is committed. The inbox's failure code is
`max_total_bytes_exceeded` (cap) or `declared_size_exceeded` (declared size).

The disk-space check uses the scan's total, which counts a directory reached
through several symlinks once, so a copy can still run out of space. Choose a
cap well below the warehouse's free space.

---

## Pre-Transfer Integrity Scan

With `pre_transfer_integrity_scan = true` (default), a **read-only** walk of
the whole tree runs before any data is copied:

- resolves every symlink chain (same validation as the collector),
- rejects external symlinks outside the allowed roots, loops, invalid
  targets, and count-limit violations,
- **fails fast** with `InboxIntegrityFailed` on a broken symlink or any
  violation — nothing is copied, no temp dir is created, the inbox is
  untouched,
- sums file sizes, which feeds the pre-transfer **byte budget** and **disk
  space** checks. The sum is a lower bound: a directory reached through
  several symlinks is counted once but copied each time, so the copy loop
  enforces the byte budget again on the bytes it writes.

The reasons for the scan and the other transfer choices are in
[DD-18](../../../DESIGN_GOALS.md#dd-18-copy-verify-commit-then-delete), [DD-19](../../../DESIGN_GOALS.md#dd-19-recursive-transfer-that-treats-inboxes-as-untrusted) and [DD-20](../../../DESIGN_GOALS.md#dd-20-copy-only-the-file-the-scan-approved).

---

## Configuration Examples

```bash
# Development (permissive)
CITADEL_TRANSFER_PARALLELISM=2
CITADEL_TRANSFER_CHUNK_SIZE_MB=8
CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS=/some/path   # mock executor; links may point under it
CITADEL_INBOX_MAX_RECURSION_DEPTH=50
CITADEL_INBOX_MAX_TOTAL_FILES=1000000
CITADEL_INBOX_PRE_TRANSFER_INTEGRITY_SCAN=false   # faster small experiments

# Production (high-security): roots, if any, come from the link_sources of
# CITADEL_KUBE_JOB_VOLUMES_FILE
CITADEL_INBOX_MAX_RECURSION_DEPTH=10
CITADEL_INBOX_MAX_TOTAL_FILES=50000
CITADEL_INBOX_ATOMIC_TRANSFER=true
CITADEL_INBOX_PRE_TRANSFER_INTEGRITY_SCAN=true
```

`InboxConfig` is nested in `CitadelConfig` (`config.inbox`) and loaded from
the `CITADEL_INBOX_*` environment variables in `CitadelConfig::from_env()`.
Limit values of `0` mean "unlimited" (`None`). The executor forwards these
to job containers via `CitadelConfig::inbox_env_vars()`.

---

## Test Examples

The test suite in [`tests/mod.rs`](../tests/mod.rs) (`recursive_transfer_tests`)
covers all of the above. Representative fixtures:

```rust
// External symlink (sibling tempdir)
let external = tempfile::TempDir::new().unwrap();
fs::write(external.path().join("external_file.txt"), "external content").unwrap();
let inbox = fixture.inbox_base.join("inbox");
fs::create_dir_all(&inbox).unwrap();
std::os::unix::fs::symlink(
    external.path().join("external_file.txt"),
    inbox.join("link_to_external"),
).unwrap();
// external_symlink_roots = []                → ExternalSymlinkNotAllowed
// external_symlink_roots = [external.path()]  → succeeds; external source SURVIVES

// Symlink loop (dir link back to ancestor)
fs::create_dir_all(inbox.join("sub")).unwrap();
std::os::unix::fs::symlink(fs::canonicalize(&inbox).unwrap(), inbox.join("sub/loop")).unwrap();
// → SymlinkLoop in TransferFailed.errors; inbox untouched; no temp dirs left

// Chain cycle (a → b → a)
std::os::unix::fs::symlink(inbox.join("link_b"), inbox.join("link_a")).unwrap();
std::os::unix::fs::symlink(inbox.join("link_a"), inbox.join("link_b")).unwrap();
// → SymlinkLoop (not MaxSymlinkDepthExceeded) via the visited-link set
```

Notes when writing transfer tests:

- `transfer_files` does not lock the inbox (the job takes ownership of
  it first, see `storage::ownership`); tests that change the inbox during a
  transfer test the source checks, not a lock.
- Do not pre-create the warehouse dir for atomic tests (or keep it empty);
  a non-empty existing warehouse path is rejected.
- `Path::exists()` follows symlinks — use `fs::symlink_metadata` to check
  that a *broken* symlink is still present.
- `max_errors_before_fail = N` stops on the Nth error; fewer than N errors
  still fail the transfer, with all of them in `TransferFailed.errors`.
