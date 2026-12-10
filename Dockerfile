# Cartwrite server: keeps a Switch library up to date from an ingest folder, with a web UI.
#   podman build -t cartwrite-server .   (or docker build)
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p cartwrite-server

FROM debian:bookworm-slim
COPY --from=build /src/target/release/cartwrite-server /usr/local/bin/cartwrite-server
COPY packaging/docker/entrypoint.sh /entrypoint.sh
ENV PUID=99 \
    PGID=100 \
    UMASK=002 \
    CARTWRITE_CONFIG=/config \
    CARTWRITE_LIBRARY=/library \
    CARTWRITE_INGEST=/ingest \
    CARTWRITE_PORT=8080
EXPOSE 8080
VOLUME ["/config"]
ENTRYPOINT ["/entrypoint.sh"]
