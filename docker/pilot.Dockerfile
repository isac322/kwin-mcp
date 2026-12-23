# Runs the E2E suite and the parity checks against the kwin-pilot binary (crates/kwin-pilot).
#
# Adds the release binary and the converted test suite to a locally built E2E image, so both
# implementations run against the same KWin, AT-SPI2 and applications.
#
# Build from the repository root:
#   docker build -f docker/e2e.Dockerfile -t kwin-mcp-e2e .
#   docker build -f docker/pilot.Dockerfile --build-arg E2E_IMAGE=kwin-mcp-e2e -t kwin-pilot-e2e .
# Run:
#   docker run --rm kwin-pilot-e2e
#
# CI builds the binary once per architecture (--target pilot-builder) and passes it to each
# distribution with --build-context pilot-builder=DIR, which replaces the stage of that name.
ARG E2E_IMAGE=kwin-mcp-e2e

# Keep this image in sync with the `checks` job in .github/workflows/rust.yml.
# It is Debian trixie, so the binary needs no newer glibc than any E2E image has.
FROM rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS pilot-builder-base
WORKDIR /build
COPY crates/kwin-pilot/Cargo.toml crates/kwin-pilot/Cargo.lock ./
COPY crates/kwin-pilot/src/ ./src/
# The target directory is a cache mount, so the binary has to leave it here.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked \
    && install -D -m 0755 target/release/kwin-pilot /out/kwin-pilot

FROM scratch AS pilot-builder
COPY --from=pilot-builder-base /out/kwin-pilot /kwin-pilot

FROM ${E2E_IMAGE}
LABEL org.opencontainers.image.title="kwin-pilot E2E" \
      org.opencontainers.image.description="End-to-end tests of kwin-pilot"
COPY --from=pilot-builder --chmod=0755 /kwin-pilot /opt/pilot/kwin-pilot
# The repository layout, because prepare.py finds tests/ and Cargo.toml relative to itself.
COPY --chown=1000:1000 crates/kwin-pilot/Cargo.toml /app/crates/kwin-pilot/Cargo.toml
COPY --chown=1000:1000 crates/kwin-pilot/src/ /app/crates/kwin-pilot/src/
COPY --chown=1000:1000 crates/kwin-pilot/parity/ /app/crates/kwin-pilot/parity/
USER root
RUN install -d -o 1000 -g 1000 /opt/parity
USER tester
RUN /opt/kwin-mcp-venv/bin/python /app/crates/kwin-pilot/parity/prepare.py /opt/parity
CMD ["/app/crates/kwin-pilot/parity/run-e2e.sh", "-m", "not slow"]
