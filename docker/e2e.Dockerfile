# Reproducible KWin Wayland environment for kwin-mcp end-to-end tests.
#
# Build from the repository root:
#   docker build -f docker/e2e.Dockerfile -t kwin-mcp-e2e .
# Run:
#   docker run --rm kwin-mcp-e2e

ARG DEBIAN_SNAPSHOT=20260926T000000Z

FROM ghcr.io/astral-sh/uv:0.12.19@sha256:04d046b13e60d6bcec73cbc5e1cad25d680dea90c8573340950a0ac2d1aef424 AS uv-bin

FROM debian:trixie-slim@sha256:a99cfc517144bc59b1978475ec53b46ecabec7e43635402ee5b77cc54cd1b20a AS debian-snapshot

ARG DEBIAN_SNAPSHOT
RUN printf '%s\n' \
        'Types: deb' \
        "URIs: http://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/" \
        'Suites: trixie trixie-updates' \
        'Components: main' \
        'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg' \
        '' \
        'Types: deb' \
        "URIs: http://snapshot.debian.org/archive/debian-security/${DEBIAN_SNAPSHOT}/" \
        'Suites: trixie-security' \
        'Components: main' \
        'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg' \
        > /etc/apt/sources.list.d/debian.sources \
    && printf '%s\n' \
        'Acquire::Check-Valid-Until "false";' \
        'Acquire::Retries "5";' \
        'Acquire::http::Timeout "120";' \
        'Acquire::http::Pipeline-Depth "0";' \
        > /etc/apt/apt.conf.d/99debian-snapshot

# Keep the Rust image in sync with the `checks` job in .github/workflows/rust.yml. It is Debian
# trixie in every variant, so all of them install the same wheel.
FROM rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS wheel-builder

COPY --from=uv-bin /uv /usr/local/bin/uv
WORKDIR /build
COPY pyproject.toml README.md LICENSE THIRD-PARTY-LICENSES.txt ./
COPY crates/agent-kwin/ ./crates/agent-kwin/
COPY packaging/ ./packaging/
RUN --mount=type=cache,target=/root/.cache/uv \
    --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/crates/agent-kwin/target \
    for package in . packaging/agent-kwin; do \
        (cd "$package" && uv tool run --managed-python maturin@1.17.0 build \
            --release --locked --compatibility pypi --out /build/dist) || exit 1; \
    done

# CI builds this stage once per architecture and passes the result to every variant with
# --build-context wheel=DIR, which replaces the stage.
FROM scratch AS wheel
COPY --from=wheel-builder /build/dist/ /

FROM debian-snapshot AS runtime-base

# The recorder in docker/e2e-environment.py reports the installed version of
# every package named here, so this list is the single source for both.
ENV KWIN_MCP_SYSTEM_PACKAGES="\
        alsa-utils \
        at-spi2-core \
        breeze-cursor-theme \
        ca-certificates \
        dbus \
        dconf-gsettings-backend \
        fonts-dejavu-core \
        fonts-noto-cjk \
        fonts-noto-color-emoji \
        fonts-noto-core \
        fuse3 \
        gir1.2-atspi-2.0 \
        gir1.2-gtk-3.0 \
        gir1.2-gtklayershell-0.1 \
        gstreamer1.0-pipewire \
        gstreamer1.0-plugins-base \
        gstreamer1.0-tools \
        kate \
        kcalc \
        kde-spectacle \
        konsole \
        kwin-common \
        kwin-wayland \
        kwrite \
        libcap2-bin \
        libegl-mesa0 \
        libei1 \
        libgirepository-2.0-0 \
        libgl1-mesa-dri \
        libglx-mesa0 \
        libkscreen-bin \
        mesa-utils \
        pipewire \
        pipewire-alsa \
        pipewire-bin \
        pipewire-pulse \
        pulseaudio-utils \
        python3 \
        python3-dbus \
        python3-gi \
        python3-numpy \
        python3-pil \
        python3-venv \
        qt6-wayland \
        scrot \
        wayland-utils \
        wireplumber \
        wl-clipboard \
        wtype \
        x11-utils \
        xauth \
        xdg-desktop-portal \
        xdotool \
        xvfb \
        xwayland"

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        $KWIN_MCP_SYSTEM_PACKAGES \
    && rm -rf /var/lib/apt/lists/* \
    && setcap -r /usr/bin/kwin_wayland \
    && groupadd --gid 1000 tester \
    && useradd --create-home --uid 1000 --gid 1000 --shell /bin/sh tester \
    && install -d -m 1777 -o root -g root /tmp/.X11-unix \
    && install -d -m 0755 -o tester -g tester /app \
    && install -d -m 0755 -o tester -g tester /artifacts \
    && install -d -m 0700 -o tester -g tester /tmp/xdg-runtime

FROM runtime-base AS venv-builder

COPY --from=uv-bin /uv /usr/local/bin/uv
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        build-essential \
        libdbus-1-dev \
        libcairo2-dev \
        libgirepository-2.0-dev \
        pkg-config \
        python3-dev \
    && rm -rf /var/lib/apt/lists/*

# CI lints and type-checks in this image, so the tools have the versions of uv.lock.
COPY pyproject.toml uv.lock /tmp/lock/
COPY --from=wheel / /tmp/wheels/
RUN --mount=type=cache,target=/root/.cache/uv \
    python3 -m venv --system-site-packages /opt/kwin-mcp-venv \
    && uv pip install \
        --python /opt/kwin-mcp-venv/bin/python \
        /tmp/wheels/kwin_mcp-*.whl \
    && uv export --project /tmp/lock --frozen --only-group dev --no-hashes \
        --output-file /tmp/dev-requirements.txt \
    && uv pip install \
        --python /opt/kwin-mcp-venv/bin/python \
        --requirements /tmp/dev-requirements.txt

FROM runtime-base AS runtime
ARG DEBIAN_SNAPSHOT

LABEL org.opencontainers.image.title="kwin-mcp E2E" \
      org.opencontainers.image.description="Reproducible virtual KWin environment for kwin-mcp end-to-end tests" \
      org.opencontainers.image.source="https://github.com/isac322/agent-kwin" \
      org.opencontainers.image.base.name="debian:trixie-slim" \
      org.opencontainers.image.base.digest="sha256:a99cfc517144bc59b1978475ec53b46ecabec7e43635402ee5b77cc54cd1b20a" \
      io.github.isac322.kwin-mcp.debian-snapshot="${DEBIAN_SNAPSHOT}"

ENV PATH="/opt/kwin-mcp-venv/bin:${PATH}" \
    HOME=/home/tester \
    XDG_RUNTIME_DIR=/tmp/xdg-runtime \
    KWIN_MCP_ARTIFACT_DIR=/artifacts \
    KWIN_MCP_BASE_IMAGE="debian:trixie-slim@sha256:a99cfc517144bc59b1978475ec53b46ecabec7e43635402ee5b77cc54cd1b20a" \
    KWIN_MCP_BASE_SNAPSHOT="debian-snapshot:${DEBIAN_SNAPSHOT}" \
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
