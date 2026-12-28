# Stage 1: Build the tiny Rust CDP server binary (Debian Trixie glibc to match headless-shell)
FROM rust:1.100-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS rust-builder

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY src/ ./src/

RUN cargo build --release --locked

# Stage 2: Install minimal Lighthouse runner dependencies for on-demand POST /v1/reports
FROM oven/bun:1.5.0-debian@sha256:5093ee12bc622d7a9bff71ead39a6f248e68d4161646ed6a208daa9464464709 AS bun-base

WORKDIR /app

COPY package.json bun.lock ./
COPY audit/clean-modules.ts ./audit/clean-modules.ts

RUN bun install --frozen-lockfile --production && \
    bun run ./audit/clean-modules.ts && \
    rm -rf ~/.bun/install/cache /tmp/*

# Stage 3: Minimal runtime image based on chromedp/headless-shell
FROM chromedp/headless-shell:160.0.8195.19@sha256:d37e2e4618c3c2616e71c17a22df2689c5c22ce526972fb759b60d009251832b AS final

# install Debian security updates, fonts, and the patched Brotli decoder
RUN apt-get update && \
    apt-get upgrade -y --no-install-recommends && \
    apt-get install -y --no-install-recommends \
      tini \
      ca-certificates \
      fonts-liberation \
      fonts-noto-color-emoji \
      fonts-wqy-zenhei \
      libbrotli1 && \
    # CVE-2026-111497: refuse to build on a Brotli decoder older than the Debian fix
    dpkg --compare-versions "$(dpkg-query -W -f='${Version}' libbrotli1)" ge 1.1.0-2+deb13u1 && \
    apt-get clean && \
    rm -rf /var/lib/apt/lists/* /tmp/* /var/tmp/* /var/cache/apt/archives/*

# Copy Rust server binary
COPY --from=rust-builder /build/target/release/appwrite-browser /usr/local/bin/appwrite-browser

# Copy bun + Lighthouse runner for ephemeral POST /v1/reports subprocesses
COPY --from=bun-base /usr/local/bin/bun /usr/local/bin/bun

# Add chrome user
RUN groupadd -r chrome && useradd -r -g chrome chrome

ENV PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 \
    PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH=/headless-shell/headless-shell \
    AUDIT_SCRIPT=/app/audit/run.ts \
    MALLOC_ARENA_MAX=2 \
    NODE_ENV=production

WORKDIR /app

COPY --chown=chrome:chrome audit/ ./audit/
COPY --chown=chrome:chrome package.json ./
COPY --chown=chrome:chrome --from=bun-base /app/node_modules ./node_modules

# for e2e tests and `reports` endpoint!
RUN install -d -o chrome -g chrome lighthouse

USER chrome

ENTRYPOINT ["tini", "--"]
CMD ["/usr/local/bin/appwrite-browser"]
