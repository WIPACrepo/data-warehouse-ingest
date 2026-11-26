# Stage 1: Build
FROM rust:trixie AS builder
WORKDIR /app
COPY . .

# set VERSION
ARG VERSION
ENV VERSION=$VERSION
RUN if [ -n "$VERSION" ]; then \
      if [ ! -f ~/.cargo/bin/cargo-set-version ]; then cargo install cargo-set-version; fi && \
      cargo set-version ${VERSION#v}; \
      echo "VERSION set to ${VERSION#v}"; \
    else \
      echo "VERSION not set, skipping cargo-set-version"; \
    fi

# automatically find workspace packages with binary targets and put the
# binaries in /usr/local/cargo/bin/ (library- and test-only crates such as
# common and e2e are skipped)
RUN cargo metadata --no-deps --format-version 1 | \
    python3 -c 'import json,sys;[print(p["manifest_path"].rsplit("/",1)[0]) for p in json.load(sys.stdin)["packages"] if any("bin" in t["kind"] for t in p["targets"])]' > .build-objs && \
    echo "BUILDING TARGETS:" && cat .build-objs && \
    cat .build-objs | xargs -I{} cargo install -j 4 --path {}

# citadel-mkinbox is installed setuid root (DESIGN_GOALS F11, Citadel
# decision 24): the Citadel service runs unprivileged and uses it only to
# chown a new inbox directory to its user. It reads its settings from the
# root-owned /etc/citadel/mkinbox.conf, never from its caller. Job pods run
# with allowPrivilegeEscalation=false, where the setuid bit has no effect.
RUN chown root:root /usr/local/cargo/bin/citadel-mkinbox && \
    chmod 4755 /usr/local/cargo/bin/citadel-mkinbox

# Stage 2: Runtime (Minimal glibc environment)
FROM gcr.io/distroless/cc-debian13
# Copy everything from the standard cargo bin directory
COPY --from=builder /usr/local/cargo/bin/ /usr/local/bin/
