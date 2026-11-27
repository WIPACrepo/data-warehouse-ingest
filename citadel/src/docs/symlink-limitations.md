# Symlink Limitations & Edge Cases

Known limitations, edge cases, and attack vectors around symlink handling in
the recursive transfer, and how each is mitigated (or consciously accepted).
See [Recursive Transfer](recursive-transfer.md) for the happy-path design and
[Security Considerations](security-considerations.md) for the full threat model.

## Table of Contents

- [Platform Specificity](#platform-specificity)
- [Bind Mount Detection](#bind-mount-detection)
- [Symlink Chain Resolution](#symlink-chain-resolution)
- [TOCTOU Vulnerabilities](#toctou-vulnerabilities)
- [Symlink Farm Attacks](#symlink-farm-attacks)
- [Risks of `allow_external_symlinks = true`](#risks-of-allow_external_symlinks--true)
- [Other Edge Cases](#other-edge-cases)

---

## Platform Specificity

The implementation is **Linux-only by design**:

- Loop detection and symlink-farm counting rely on `(st_dev, st_ino)` pairs
  via `std::os::unix::fs::MetadataExt` (`dev_ino`).
- External detection's device comparison uses `st_dev` (see
  [Bind Mount Detection](#bind-mount-detection)).
- Taking ownership of the inbox (`storage::ownership`) uses Unix
  ownership and modes through descriptors (`fchownat`, `fchmodat`, `openat`);
  it has no non-Unix equivalent.
- `statvfs` (disk space check) is a Unix call (`nix::sys::statvfs`); on
  non-Unix platforms the check is skipped.

On macOS, `st_ino`/`st_dev` exist but filesystem semantics (e.g.
`st_dev` for bind mounts, `rename` over non-empty targets) differ enough
that behavior is untested and unsupported. On Windows, symlinks, `chmod`,
and the whole ownership model do not apply.

## Bind Mount Detection

A bind mount lets an adversary place a *different* filesystem at a path
*inside* the inbox tree. Path-prefix checks alone are then defeated: the
canonical path still starts with the inbox root, but the contents are not
the inbox's.

Mitigation — **two-layer external check** (both must pass to be "internal"):

1. **Inode/identity layer (primary for loops):** directory recursion
   compares resolved `(dev, ino)` against the active chain, so a bind
   mount *inside* the inbox that loops back to an ancestor is detected.
2. **Canonical path layer (primary for external check):** the resolved
   target must start with the canonical inbox root.
3. **`st_dev` comparison (bind-mount specific):** the resolved target's
   device number must equal the **inbox root's** device number. A bind
   mounted subtree canonicalizes under the inbox path but carries a
   different `st_dev`, so it is classified external and rejected under the
   default `allow_external_symlinks = false`.

Limitation: a bind mount of the *same* filesystem onto itself (same
`st_dev`, different mount point) is indistinguishable from a normal
directory by `(dev, ino)` + `st_dev`. Detecting it would require comparing
`/proc/self/mountinfo` or `statx` mount IDs — considered out of scope for
the controlled-environment threat model (see
[Security Considerations](security-considerations.md)).

## Symlink Chain Resolution

Chains are resolved hop-by-hop with `read_link()` + `symlink_metadata()`
(never a single blind `canonicalize`), which enables per-hop validation and
bounded work. Limits and behaviors:

| Case | Result |
|------|--------|
| Chain longer than `max_symlink_depth` (default 10) | `MaxSymlinkDepthExceeded` |
| A hop's target contains null byte, control char (ASCII 0–31, tab allowed), or a `..` component | `InvalidSymlinkTarget` |
| A hop's target does not exist | `BrokenSymlink` |
| A link re-appears within the same resolution (`a → b → a`) | `SymlinkLoop` (visited-link set) |
| Relative target | resolved against the link's *current* parent at that hop |

A resolved chain's **final** target is canonicalized once more, so the
external check operates on the fully-resolved path.

Note: depth is counted in *hops of this resolution*, independent of
`max_recursion_depth` (which counts directory nesting). A depth-8 chain
inside a depth-24 tree is fine; a depth-12 chain is not, regardless of
nesting.

## TOCTOU Vulnerabilities

Time-of-check-to-time-of-use gaps exist by nature: the scan checks a path,
and a worker later opens it. Submitters write directly on the filesystem and
own their files while the inbox is open. Before the scan, the job takes
ownership of the whole inbox (architecture decision 23), after which the
user cannot change it, except through a file descriptor opened for writing
before the take-over.

**Closed (REVIEW.md rev. 2, B20):** the copy reads only the file the scan
approved. The scan records each file's `(device, inode)`; the worker opens
regular entries with `O_NOFOLLOW` and verifies the opened descriptor with
`fstat` (`open_verified_source`). A file swapped for a symlink, replaced by
another file, reached through a swapped directory, or an approved link
retargeted, all yield a different inode (or `ELOOP`) and fail the transfer
with `SourceChangedDuringTransfer`. Because the check is on the opened
descriptor, there is no window between check and read.

**Also in place:**

- The scan uses only non-following syscalls (`lstat` via
  `symlink_metadata`, `read_link`), so a swapped-in target cannot redirect
  the *check*.
- Each copy is checksum-verified against the on-disk target, and the
  atomic commit means no partial data appears at the warehouse path.
- External symlink sources are never deleted (cleanup is scoped to the
  canonical inbox).

**Not covered:**

- **Hard links:** a file hard-linked into the inbox before the scan is the
  approved inode. Creating such a link needs read access to the file
  (Linux `protected_hardlinks`), so it exposes nothing the submitter could
  not already read.
- **Content changes:** a submitter who rewrites an approved file *in
  place* during the copy changes what is published (same inode). The
  checksum verifies the copy against what was read, not against the file's
  content at scan time. Uploads should stop once a publish starts.
- `flock()` and `inotify` were rejected for locking/monitoring (advisory /
  monitoring only).

## Symlink Farm Attacks

A "farm" is many symlinks pointing at the same inode, used to inflate
copied data or exhaust resources:

- **Per-inode reference limit** (`max_symlink_references`, default 10): the
  resolved target's `(dev, ino)` is counted globally across the whole
  transfer; exceeding the limit yields
  `MaxSymlinkReferencesExceeded` for the extra references (threshold-gated).
- **Total symlink limit** (`max_total_symlinks`, default 1000): bounds the
  number of links the tree may contain at all (structural fail).
- **Total file limit** (`max_total_files`, default 100 000) plus the
  **disk space check** bound the total bytes a farm could force.
- Directory farms (many links to one directory) additionally hit the
  active-chain sharing semantics: each link's recursion re-copies the
  shared directory's contents, so farms amplify I/O — the limits above are
  what keeps that bounded.

## Risks of `allow_external_symlinks = true`

Enabling external symlinks is a **security-critical** configuration change:

1. **Read amplification** — the transfer reads (and copies into the
   warehouse, where Citadel's principals can access it) any file the
   job's user can read, regardless of path.
2. **Information disclosure into the warehouse** — external content lands
   under the *inbox-relative* link path in the protected base; downstream
   consumers (catalog, LTA) see it as ordinary published data.
3. **Data-exfiltration primitive** — a malicious submitter who can create
   links could stage reads of files they are not otherwise entitled to
   publish (bounded by the job user's filesystem ACLs).
4. **External directories are fully recursed** — every file under an
   external directory symlink is copied (and counted against
   `max_total_files`); a link to `/` would copy the entire filesystem if
   limits allowed it.

The external check still applies (target is resolved and validated for
`..`/control characters, depth-bounded), and the *source* is never
deleted. But the *content boundary* of the inbox is gone. **Default is
`false`; keep it `false` unless there is an explicit, reviewed reason.**

## Other Edge Cases

- **Empty subdirectories**: created in the warehouse (producer-side
  `create_dir_all` on directory entry), so structure is preserved even
  with zero files.
- **Non-regular file types** (sockets, FIFOs, devices): skipped with a
  warning; not copied, not errored.
- **File replaced between scan and copy**: copy reads whatever is at the
  path then (link or file); checksum verification is against the copied
  bytes, so consistency of the *unit* (one file) holds.
- **Warehouse path exists**: atomic commit requires it to be *empty*
  (removed then renamed over) or absent; a non-empty existing warehouse is
  rejected with `InvalidWarehousePath`-class error — existing published
  data is never clobbered.
- **Very deep but valid trees**: bounded by `max_recursion_depth`; the
  collector is iterative-recursive (async recursion), so depth also
  interacts with the task's stack — the default of 25 is well inside
  safe bounds.
- **Hard links inside the inbox**: two paths, one inode — both are copied
  as regular files (hard-link identity is not preserved in the warehouse);
  no loop risk (directories cannot be hard-linked on POSIX).
- **Symlink to a file that is also a real file's target** (e.g. `a.txt`
  and `link → a.txt`): each is copied independently; the inode reference
  counter treats them as two references to the same inode.
- **Inode reuse**: `(dev, ino)` tracking is per-transfer; an inode recycled
  *during* the transfer (file deleted + recreated) could in theory collide
  with an earlier identity. This would require modification after the
  take-over, which only root can do (accepted risk, see TOCTOU).
