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
- [Risks of Allowed External Symlink Roots](#risks-of-allowed-external-symlink-roots)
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
   different `st_dev`, so it is classified external. It is then rejected:
   its canonical path lies under the inbox base, which no allowed root can
   grant (see [Risks of Allowed External Symlink Roots](#risks-of-allowed-external-symlink-roots)).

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

**Closed:** the copy reads only the file the scan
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
- **Content changes:** rewriting an approved file *in place* during the
  copy changes what is published (same inode). After the take-over this is
  only possible through a descriptor opened before it. The checksum verifies the copy against what was read, not against the file's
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

## Risks of Allowed External Symlink Roots

A symlink whose resolved target lies outside the inbox is published only if
the canonical target is under an **allowed root**, under none of the
forbidden areas (the inbox base, `/etc/citadel` and `/run/citadel`), and no
component of its path contains `.citadel-`
(`storage::transfer::ExternalPolicy`, checked by the integrity scan and the
copy; [architecture decision 27](architecture.md#27-external-symlinks-only-into-allowed-roots-job-volumes-from-a-file),
[decision 28](architecture.md#28-destinations-and-a-volume-catalog)).
Roots come from the `link_sources` paths of `CITADEL_KUBE_JOB_VOLUMES_FILE`
(Kubernetes) or `CITADEL_INBOX_EXTERNAL_SYMLINK_ROOTS` (mock executor); with
no roots, every external symlink is refused. Listing a root is a
**security-critical** configuration change:

1. **No owner check** (by decision) — the job reads as the service account,
   not as the inbox owner. Anything under a root that the service account
   can read can be published by **any** user who links to it, whether or
   not that user could read it. Only list roots whose content every inbox
   owner may publish.
2. **Everything under a root is publishable** — external content lands
   under the *inbox-relative* link path in the warehouse; downstream
   consumers (catalog, LTA) see it as ordinary published data. A link to a
   root directory copies its whole subtree (bounded by `max_total_files`
   and the byte budget).
3. **Roots must not overlap the inbox base or Citadel's own paths
   (enforced)** — at startup a root that equals, contains or lies inside
   the inbox base, `/etc/citadel` or `/run/citadel` is an error, as are `/`, relative paths,
   `.`/`..` segments and `,`. At transfer time roots and forbidden areas are
   canonicalized, so a root that is itself a symlink into a forbidden area
   grants nothing there.
4. **An unmounted root grants nothing** — a root that cannot be
   canonicalized when the transfer starts is skipped with a warning, and
   symlinks into it are refused.
5. **Destinations are readable when listed** — a destination, the job's
   own included, is not a forbidden area: a root that covers it makes its
   published data linkable (an operator choice, e.g. a link source
   `/data/sim` over the destination `/data/sim/warehouse`). In-progress
   data is still refused by the **`.citadel-` rule**: any path component
   containing `.citadel-` (another publish's temporary directory or commit
   marker, or this job's own output) is refused, wherever the root points.
6. **Volume sources are not checked** (by decision) — only paths are
   compared. A link-source volume whose underlying storage contains the
   inbox base or a destination (e.g. a `hostPath` of `/data`) exposes other
   users' inboxes, or published and in-progress data, through its mount
   path. Keep link-source storage disjoint from inbox and destination
   storage at the source level.

The rest of the external check still applies (target resolved hop by hop,
validated for `..`/control characters, depth-bounded), and the *source* is
never deleted. On Kubernetes, link-only volumes are mounted **read-only** in
the job's main container only, never in the take-over init container; a
volume that is also the inbox's or the job's own destination's is mounted
once, read-write. Read-only mounts are not recursive: filesystems mounted
below a link-source volume's host path stay writable (`recursiveReadOnly`
needs Kubernetes >= 1.30; `k8s-openapi` targets 1.28).

## Other Edge Cases

- **Empty subdirectories**: created in the warehouse (producer-side
  `create_dir_all` on directory entry), so structure is preserved even
  with zero files.
- **Non-regular file types** (sockets, FIFOs, devices): the take-over
  refuses the publish (`special_file`). With `CITADEL_INBOX_OWNERSHIP=off`
  the transfer skips them with a warning.
- **File replaced between scan and copy**: fails the transfer with
  `SourceChangedDuringTransfer` (see [TOCTOU](#toctou-vulnerabilities)).
- **Warehouse path exists**: atomic commit requires it to be *empty*
  (removed then renamed over) or absent; a non-empty existing warehouse is
  rejected with `InvalidWarehousePath`-class error — existing published
  data is never clobbered.
- **Very deep but valid trees**: bounded by `max_recursion_depth`; the
  collector is iterative-recursive (async recursion), so depth also
  interacts with the task's stack — the default of 25 is well inside
  safe bounds.
- **Hard links inside the inbox**: the take-over refuses the publish
  (`hard_link`). With `CITADEL_INBOX_OWNERSHIP=off` both paths are copied
  as regular files (hard-link identity is not preserved).
- **Symlink to a file that is also a real file's target** (e.g. `a.txt`
  and `link → a.txt`): each is copied independently; the inode reference
  counter treats them as two references to the same inode.
- **Inode reuse**: `(dev, ino)` tracking is per-transfer; an inode recycled
  *during* the transfer (file deleted + recreated) could in theory collide
  with an earlier identity. This would require modification after the
  take-over, which only root can do (accepted risk, see TOCTOU).
