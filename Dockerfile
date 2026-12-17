# borg-cube: the daemon, borg 1.4 and the tools it runs. See PLAN.md
# "Container" and README.md for how to run it.
#
#   podman build --format docker -t borg-cube .

ARG ALPINE=3.24

# 1. The static binary. Alpine's gcc targets musl, which the bundled SQLite
#    needs.
FROM docker.io/library/rust:1.100-alpine3.24 AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# The git commit and, on a tag push, the tag; shown by `msg version` and
# the web UI (CI sets them). Without VERSION, Cargo.toml's version is used.
ARG GIT_SHA=
ARG VERSION=
RUN BORG_CUBE_GIT_SHA="$GIT_SHA" BORG_CUBE_VERSION="$VERSION" \
    cargo build --release --locked \
 && cp target/release/borg-cube /borg-cube

# 2. The image.
FROM docker.io/library/alpine:${ALPINE}
RUN apk add --no-cache borgbackup openssh-client tini tzdata \
 && mkdir -p /etc/borg-cube /var/lib/borg-cube /srv/borg /run/borg-cube
COPY --from=build /borg-cube /usr/local/bin/borg-cube

LABEL org.opencontainers.image.title="borg-cube" \
      org.opencontainers.image.description="Pull-style borg backups: borg runs on the client, repos and keys stay on the server" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.source="https://github.com/svirpridon/borg-cube"

ENV TZ=UTC
EXPOSE 8484
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=60s --timeout=10s --start-period=60s --retries=3 \
  CMD ["borg-cube", "msg", "health"]
ENTRYPOINT ["/sbin/tini", "--", "borg-cube"]
CMD ["daemon"]
