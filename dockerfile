# Canonical origin of the deployed site. Override for a mirror build, e.g.
#   docker build --build-arg SITE_BASE_URL=https://langyo.github.io .
# The default matches config.toml's base_url so production stays canonical.
ARG SITE_BASE_URL=https://langyo.xyz

# Why not use the zola image directly: getzola's v0.21.0 image was re-published
# as a shellless image (no /bin/sh; the binary moved to /bin/zola), so any
# `RUN` in a stage based on it fails: exec /bin/sh: no such file or directory.
# Copy the (dynamically linked, glibc) binary out of it into a normal base
# instead, so the site build keeps its shell.
FROM ghcr.io/getzola/zola:v0.21.0 AS zola-bin

FROM debian:stable-slim AS zola
COPY --from=zola-bin /bin/zola /usr/local/bin/zola
RUN zola --version

COPY . /home
WORKDIR /home
RUN zola build --base-url "$SITE_BASE_URL"

# The activity panel hydrates /data/github.json at runtime (js/gh-live.js);
# seed it with the build-time snapshot so the container serves current data
# even before the refresher completes its first cycle.
RUN mkdir -p /home/public/data \
 && cp /home/data/github.json /home/public/data/github.json

# Scheduled-data service (see service/): a ~1.4 MB static Rust binary that
# refreshes the GitHub snapshot hourly and supervises static-web-server.
# The fat cargo toolchain lives only in this build stage.
FROM rust:1-alpine AS refresher
WORKDIR /build
COPY service/ ./service/
RUN apk add --no-cache musl-dev \
 && cargo build --release --manifest-path service/Cargo.toml \
 && cp service/target/release/hk-refresher /usr/local/bin/hk-refresher

FROM ghcr.io/static-web-server/static-web-server:2
WORKDIR /
# static-web-server's default cache-control headers pin assets for a year, which
# made Cloudflare serve the previous deploy's CSS/JS forever. Turn that feature
# off: the templates already append a per-build `?v=` to the entry assets.
ENV SERVER_CACHE_CONTROL_HEADERS=false
COPY --from=zola /home/public /public
COPY --from=refresher /usr/local/bin/hk-refresher /usr/local/bin/hk-refresher
# The refresher is PID 1: it supervises the static-web-server child and rewrites
# DATA_FILE every REFRESH_SECS. GH_TOKEN (same PAT scope as GH_STATS_TOKEN) is
# what enables the hourly all-scope refresh; without it the baked snapshot is
# served unchanged and the reason is logged.
ENV REFRESH_SECS=3600 \
    DATA_FILE=/public/data/github.json
ENTRYPOINT ["/usr/local/bin/hk-refresher"]
