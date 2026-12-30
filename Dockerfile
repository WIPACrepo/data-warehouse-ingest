# Base images are pinned by tag *and* multi-arch index digest: the tag says
# what it is, the digest makes builds reproducible and immune to a re-pushed
# tag. The digest is the image index's, so x86 and ARM machines each get
# their native image. Dependabot (.github/dependabot.yml) opens PRs for new
# digests and versions. To look one up by hand:
#   docker buildx imagetools inspect rust:1.97.1-trixie   (top-level Digest)

# Stage 1: Build
FROM rust:1.100.1-trixie@sha256:d8efef4176c256ac3b3a94cb964ce570e37906df5a818b4e8a0993a886b5932f AS builder
WORKDIR /app
COPY . .

# Set VERSION in the workspace's Cargo.toml files *and* Cargo.lock (with an
# in-repo script, so no unpinned tool is installed), so every install below can use --locked.
ARG VERSION
ENV VERSION=$VERSION
RUN if [ -n "$VERSION" ]; then \
      python3 scripts/set-version.py "$VERSION"; \
    else \
      echo "VERSION not set, keeping the workspace versions"; \
    fi

# automatically find workspace packages with binary targets and put the
# binaries in /usr/local/cargo/bin/ (library- and test-only crates such as
# common and e2e are skipped). --locked: exactly the dependency versions in
# Cargo.lock, never a newer semver-compatible release resolved at build time
# (the image ships a setuid-root binary).
RUN cargo metadata --no-deps --format-version 1 | \
    python3 -c 'import json,sys;[print(p["manifest_path"].rsplit("/",1)[0]) for p in json.load(sys.stdin)["packages"] if any("bin" in t["kind"] for t in p["targets"])]' > .build-objs && \
    echo "BUILDING TARGETS:" && cat .build-objs && \
    cat .build-objs | xargs -I{} cargo install --locked -j 4 --path {}

# citadel-mkinbox is installed setuid root (DESIGN_GOALS F11,
# DD-26): the Citadel service runs unprivileged and uses it only to
# chown a new inbox directory to its user. It reads its settings from the
# root-owned /etc/citadel/mkinbox.conf, never from its caller. Job pods run
# with allowPrivilegeEscalation=false, where the setuid bit has no effect.
RUN chown root:root /usr/local/cargo/bin/citadel-mkinbox && \
    chmod 4755 /usr/local/cargo/bin/citadel-mkinbox

# Stage 2: Runtime (Minimal glibc environment)
FROM gcr.io/distroless/cc-debian13:latest@sha256:d3060f1f46d2e4b2e11b5dfc1244df4402ec9f3e3cc2ecca5eae6bd1ee76890a
# Copy everything from the standard cargo bin directory
COPY --from=builder /usr/local/cargo/bin/ /usr/local/bin/
# Not root by default: the service account's default uid/gid
# (CITADEL_SERVICE_UID/GID). Deployments set runAsUser explicitly; only the
# take-over init container runs as uid 0, and it says so in its spec.
USER 1000:1000
