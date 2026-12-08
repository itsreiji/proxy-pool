# syntax=docker/dockerfile:1
#
# proxy-pool container image.
#
#   docker build -t proxy-pool .
#   sh crates/ui/build.sh && docker build --build-arg EMBED_UI=true -t proxy-pool .
#
# The binary is the same statically linked musl build the release archives
# carry; the runtime stage only adds a shell, CA certificates and the
# unprivileged user for operations.

FROM rust:1.100-alpine AS build
RUN apk add --no-cache build-base perl
WORKDIR /src
COPY . .
# The UI bundle is optional: EMBED_UI=true requires crates/ui/dist to exist
# (run crates/ui/build.sh first) and fails the compile if it does not.
ARG EMBED_UI=false
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    if [ "$EMBED_UI" = "true" ]; then \
        cargo build --release -p proxy-pool-cli --features embedded-ui; \
    else \
        cargo build --release -p proxy-pool-cli; \
    fi && \
    cp target/release/proxy-pool /usr/local/bin/proxy-pool

FROM alpine:3.22 AS runtime
RUN apk add --no-cache ca-certificates && \
    adduser -D -H -u 10001 -h /var/lib/proxy-pool proxy-pool && \
    mkdir -p /etc/proxy-pool /var/lib/proxy-pool /usr/share/proxy-pool && \
    chown -R proxy-pool:proxy-pool /etc/proxy-pool /var/lib/proxy-pool && \
    chmod 0700 /etc/proxy-pool
COPY --from=build /usr/local/bin/proxy-pool /usr/local/bin/proxy-pool
COPY --from=build /src/packaging/systemd/proxy-pool.service /usr/share/proxy-pool/proxy-pool.service
USER proxy-pool
# The default config path is $XDG_CONFIG_HOME/proxy-pool/config.toml, the
# same file the systemd unit uses.
ENV HOME=/var/lib/proxy-pool XDG_CONFIG_HOME=/etc
EXPOSE 3333 8787
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s \
    CMD wget -q -O /dev/null http://127.0.0.1:8787/healthz || exit 1
ENTRYPOINT ["/usr/local/bin/proxy-pool"]
CMD ["run"]
