# Base images are pinned by tag *and* multi-arch index digest: the tag says
# what it is, the digest makes builds reproducible and immune to a re-pushed
# tag. The digest is the image index's, so x86 and ARM machines each get
# their native image. Dependabot (.github/dependabot.yml) opens PRs for new
# digests and versions. To look one up by hand:
#   docker buildx imagetools inspect rust:1.97.1-trixie   (top-level Digest)

# Stage 1: Build
FROM rust:1.97.1-trixie@sha256:b1b3c9c0d921d7fa0a6d1f9ec7e4eab87f8c8ec97644c3d791450f131dec813f AS builder
WORKDIR /app
COPY . .

# Set VERSION in the workspace's Cargo.toml files *and* Cargo.lock (an
# in-repo script instead of installing the unpinned `cargo set-version`
# tool), so every install below can use --locked.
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

# citadel-mkinbox is installed setuid root (DESIGN_GOALS F11, Citadel
# decision 24): the Citadel service runs unprivileged and uses it only to
# chown a new inbox directory to its user. It reads its settings from the
# root-owned /etc/citadel/mkinbox.conf, never from its caller. Job pods run
# with allowPrivilegeEscalation=false, where the setuid bit has no effect.
RUN chown root:root /usr/local/cargo/bin/citadel-mkinbox && \
    chmod 4755 /usr/local/cargo/bin/citadel-mkinbox

# Stage 2: Runtime (Minimal glibc environment)
FROM gcr.io/distroless/cc-debian13:latest@sha256:e8343d4a7da8bb210df0c3ea29de38bbadbba6c773bed0cd8bde506fca3a5c44
# Copy everything from the standard cargo bin directory
COPY --from=builder /usr/local/cargo/bin/ /usr/local/bin/
# Not root by default: the service account's default uid/gid
# (CITADEL_SERVICE_UID/GID). Deployments set runAsUser explicitly; only the
# take-over init container runs as uid 0, and it says so in its spec.
USER 1000:1000
