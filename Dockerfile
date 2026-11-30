# borg-cube: the daemon, borg 1.4 (and optionally borg 2) and the tools it
# runs. See PLAN.md "Container" and README.md for how to run it.
#
#   podman build -t borg-cube .                     # with borg 2
#   podman build --build-arg WITH_BORG2=0 -t borg-cube .   # borg 1 only

ARG ALPINE=3.24

# 1. The static binary. Alpine's gcc targets musl, which the bundled SQLite
#    needs.
FROM docker.io/library/rust:1.100-alpine3.24 AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# The git commit, so the CLI and the daemon can tell builds apart (CI sets it).
ARG GIT_SHA=
RUN BORG_CUBE_GIT_SHA="$GIT_SHA" cargo build --release --locked \
 && cp target/release/borg-cube /borg-cube

# 2. borg 2 in a venv on the same Python as the final image (the official
#    standalone binaries are built for glibc). Pinned beta. On Python 3.14
#    it uses the stdlib's compression.zstd, which Alpine ships in
#    python3-extra.
FROM docker.io/library/alpine:${ALPINE} AS borg2
ARG WITH_BORG2=1
ARG BORG2_VERSION=2.0.0b25
RUN if [ "$WITH_BORG2" = 1 ]; then \
      apk add --no-cache python3 python3-extra gcc musl-dev python3-dev openssl-dev lz4-dev zstd-dev \
        xxhash-dev acl-dev libffi-dev pkgconf linux-headers \
      && python3 -m venv /opt/borg2 \
      && /opt/borg2/bin/pip install --no-cache-dir "borgbackup==${BORG2_VERSION}" \
      && /opt/borg2/bin/borg --version; \
    else mkdir -p /opt/borg2; fi

# 3. The image.
FROM docker.io/library/alpine:${ALPINE}
RUN apk add --no-cache borgbackup openssh-client tini tzdata \
      python3 python3-extra openssl lz4-libs zstd-libs xxhash acl-libs libffi
COPY --from=borg2 /opt/borg2 /opt/borg2
RUN if [ -x /opt/borg2/bin/borg ]; then ln -s /opt/borg2/bin/borg /usr/local/bin/borg2; fi \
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
