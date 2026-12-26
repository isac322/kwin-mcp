# openSUSE Tumbleweed variant of the kwin-mcp end-to-end test image
# (see docker/e2e.Dockerfile).
#
# Build from the repository root:
#   docker build -f docker/e2e-opensuse.Dockerfile -t kwin-mcp-e2e-opensuse .
# Run:
#   docker run --rm kwin-mcp-e2e-opensuse
#
# The base image is pinned by digest, but Tumbleweed is a rolling release with no
# dated snapshot for every architecture, so packages resolve from the current
# repositories at build time. environment.json records the installed versions of
# KWIN_MCP_SYSTEM_PACKAGES.

ARG TUMBLEWEED_IMAGE=opensuse/tumbleweed:latest@sha256:8f013f32368a73422e03c4d73fff22abaf8b9131ec9b3cbff1d094540ecb7bcd

FROM ghcr.io/astral-sh/uv:0.12.19@sha256:04d046b13e60d6bcec73cbc5e1cad25d680dea90c8573340950a0ac2d1aef424 AS uv-bin

# Keep the Rust image in sync with the `checks` job in .github/workflows/rust.yml. It is Debian
# trixie in every variant, so all of them install the same wheel.
FROM rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS wheel-builder

COPY --from=uv-bin /uv /usr/local/bin/uv
WORKDIR /build
COPY pyproject.toml README.md LICENSE THIRD-PARTY-LICENSES.txt ./
COPY crates/agent-kwin/ ./crates/agent-kwin/
RUN --mount=type=cache,target=/root/.cache/uv \
    --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/crates/agent-kwin/target \
    uv tool run --managed-python maturin@1.17.0 build --release --locked --compatibility pypi --out /build/dist

# CI builds this stage once per architecture and passes the result to every variant with
# --build-context wheel=DIR, which replaces the stage.
FROM scratch AS wheel
COPY --from=wheel-builder /build/dist/ /

FROM ${TUMBLEWEED_IMAGE} AS runtime-base

# The recorder in docker/e2e-environment.py reports the installed version of
# every package named here, so this list is the single source for both.
ENV KWIN_MCP_SYSTEM_PACKAGES="\
        alsa-plugins-pulse \
        alsa-utils \
        at-spi2-core \
        breeze6-cursors \
        ca-certificates \
        dbus-1-daemon \
        dbus-1-tools \
        dconf \
        dejavu-fonts \
        diffutils \
        fuse3 \
        google-noto-coloremoji-fonts \
        google-noto-sans-cjk-fonts \
        gsettings-backend-dconf \
        gstreamer-plugin-pipewire \
        gstreamer-plugins-base \
        gstreamer-utils \
        imlib2-loaders \
        kate \
        kcalc \
        konsole \
        kwin6 \
        kwrite \
        libcap-progs \
        libei1 \
        libkscreen6-plugin \
        Mesa-demo-x \
        Mesa-dri \
        Mesa-libEGL1 \
        Mesa-libGL1 \
        pipewire \
        pipewire-pulseaudio \
        pipewire-tools \
        pulseaudio-utils \
        python313 \
        python313-dbus-python \
        python313-gobject \
        python313-gobject-Gdk \
        python313-numpy \
        python313-Pillow \
        qt6-wayland \
        scrot \
        shadow \
        spectacle \
        typelib-1_0-Atspi-2_0 \
        typelib-1_0-Gtk-3_0 \
        typelib-1_0-GtkLayerShell-0_1 \
        wayland-utils \
        wireplumber \
        wl-clipboard \
        wtype \
        xauth \
        xdg-desktop-portal \
        xdotool \
        xdpyinfo \
        xorg-x11-server-Xvfb \
        xwayland \
        xwininfo"

RUN zypper --non-interactive install --no-recommends $KWIN_MCP_SYSTEM_PACKAGES \
    && zypper clean --all \
    && setcap -r /usr/bin/kwin_wayland \
    && groupadd --gid 1000 tester \
    && useradd --create-home --uid 1000 --gid 1000 --shell /bin/sh tester \
    && install -d -m 1777 -o root -g root /tmp/.X11-unix \
    && install -d -m 0755 -o tester -g tester /app \
    && install -d -m 0755 -o tester -g tester /artifacts \
    && install -d -m 0700 -o tester -g tester /tmp/xdg-runtime

FROM runtime-base AS venv-builder

COPY --from=uv-bin /uv /usr/local/bin/uv
RUN zypper --non-interactive install --no-recommends \
        cairo-devel \
        dbus-1-devel \
        gcc \
        gobject-introspection-devel \
        pkgconf-pkg-config \
        python313-devel \
    && zypper clean --all

COPY pyproject.toml /tmp/pyproject.toml
COPY --from=wheel / /tmp/wheels/
RUN --mount=type=cache,target=/root/.cache/uv \
    python3 -m venv --system-site-packages /opt/kwin-mcp-venv \
    && uv pip install \
        --python /opt/kwin-mcp-venv/bin/python \
        /tmp/wheels/kwin_mcp-*.whl \
    && uv pip install \
        --python /opt/kwin-mcp-venv/bin/python \
        --group /tmp/pyproject.toml:dev

FROM runtime-base AS runtime
ARG TUMBLEWEED_IMAGE

LABEL org.opencontainers.image.title="kwin-mcp E2E (openSUSE Tumbleweed)" \
      org.opencontainers.image.description="Virtual KWin environment for kwin-mcp end-to-end tests on openSUSE Tumbleweed" \
      org.opencontainers.image.source="https://github.com/isac322/agent-kwin" \
      org.opencontainers.image.base.name="opensuse/tumbleweed:latest" \
      org.opencontainers.image.base.digest="sha256:8f013f32368a73422e03c4d73fff22abaf8b9131ec9b3cbff1d094540ecb7bcd"

ENV PATH="/opt/kwin-mcp-venv/bin:${PATH}" \
    HOME=/home/tester \
    XDG_RUNTIME_DIR=/tmp/xdg-runtime \
    KWIN_MCP_ARTIFACT_DIR=/artifacts \
    KWIN_MCP_BASE_IMAGE="${TUMBLEWEED_IMAGE}" \
    KWIN_MCP_BASE_SNAPSHOT="Tumbleweed repositories at image build time" \
    PYTHONUNBUFFERED=1 \
    LIBGL_ALWAYS_SOFTWARE=1

COPY --from=venv-builder /opt/kwin-mcp-venv/ /opt/kwin-mcp-venv/
COPY --chown=1000:1000 pyproject.toml /app/pyproject.toml
COPY --chown=1000:1000 tests/ /app/tests/
COPY --chown=1000:1000 README.md CHANGELOG.md CONTRIBUTING.md ROADMAP.md /app/
# Read-only references for the docs checks; the program itself is the installed wheel.
COPY --chown=1000:1000 crates/agent-kwin/ /app/crates/agent-kwin/
COPY --chown=1000:1000 docker/README.md /app/docker/README.md
COPY --chown=1000:1000 scripts/ /app/scripts/
COPY --chown=1000:1000 integrations/ /app/integrations/
COPY --chown=1000:1000 .claude-plugin/ /app/.claude-plugin/
COPY --chown=1000:1000 .github/workflows/ /app/.github/workflows/
COPY --chmod=0755 --chown=1000:1000 \
    docker/e2e-entrypoint.sh \
    docker/e2e-environment.py \
    docker/kwin-mcp-smoke.py \
    /app/docker/

WORKDIR /app
USER tester
ENTRYPOINT ["/app/docker/e2e-entrypoint.sh"]
CMD ["/opt/kwin-mcp-venv/bin/python", "-m", "pytest", "tests/e2e", "-v"]
