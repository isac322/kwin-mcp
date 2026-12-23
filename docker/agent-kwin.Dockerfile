# Runs the E2E suite and the parity checks against the agent-kwin binary (crates/agent-kwin).
#
# Adds the release binary and the converted test suite to a locally built E2E image, so both
# implementations run against the same KWin, AT-SPI2 and applications.
#
# Build from the repository root:
#   docker build -f docker/e2e.Dockerfile -t kwin-mcp-e2e .
#   docker build -f docker/agent-kwin.Dockerfile --build-arg E2E_IMAGE=kwin-mcp-e2e -t agent-kwin-e2e .
# Run:
#   docker run --rm agent-kwin-e2e
#
# CI builds the binary once per architecture (--target agent-kwin-builder) and passes it to each
# distribution with --build-context agent-kwin-builder=DIR, which replaces the stage of that name.
ARG E2E_IMAGE=kwin-mcp-e2e

# Keep this image in sync with the `checks` job in .github/workflows/rust.yml.
# It is Debian trixie, so the binary needs no newer glibc than any E2E image has.
FROM rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS agent-kwin-builder-base
WORKDIR /build
COPY crates/agent-kwin/Cargo.toml crates/agent-kwin/Cargo.lock ./
COPY crates/agent-kwin/src/ ./src/
# The target directory is a cache mount, so the binary has to leave it here.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked \
    && install -D -m 0755 target/release/agent-kwin /out/agent-kwin

FROM scratch AS agent-kwin-builder
COPY --from=agent-kwin-builder-base /out/agent-kwin /agent-kwin

FROM ${E2E_IMAGE}
LABEL org.opencontainers.image.title="agent-kwin E2E" \
      org.opencontainers.image.description="End-to-end tests of agent-kwin"
COPY --from=agent-kwin-builder --chmod=0755 /agent-kwin /opt/agent-kwin/agent-kwin
# The repository layout, because prepare.py finds tests/ and Cargo.toml relative to itself.
COPY --chown=1000:1000 crates/agent-kwin/Cargo.toml /app/crates/agent-kwin/Cargo.toml
COPY --chown=1000:1000 crates/agent-kwin/src/ /app/crates/agent-kwin/src/
COPY --chown=1000:1000 crates/agent-kwin/parity/ /app/crates/agent-kwin/parity/
USER root
RUN install -d -o 1000 -g 1000 /opt/parity
USER tester
RUN /opt/kwin-mcp-venv/bin/python /app/crates/agent-kwin/parity/prepare.py /opt/parity
CMD ["/app/crates/agent-kwin/parity/run-e2e.sh", "-m", "not slow"]
