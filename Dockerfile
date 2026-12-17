# Ferrite as a headless daemon with the web interface.
#
#   docker build -t ferrite .
#   docker run -d --name ferrite \
#     -p 13005:13005 -p 13003:13003 -p 13003:13003/udp \
#     -v ferrite-config:/config -v /path/to/downloads:/downloads \
#     -e FERRITE_WEB_PASSWORD=change-me ferrite

FROM rust:1.87-slim-bookworm AS build
WORKDIR /src
COPY . .
# Only the headless programs: the GUI crates are not built.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p ferrite-daemon -p ferrite-cli \
 && cp target/release/ferrite-daemon target/release/ferrite-cli /usr/local/bin/

FROM debian:bookworm-slim
# Certificates for HTTPS trackers; an unprivileged user owns the data.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 1000 --create-home ferrite \
 && mkdir -p /config /downloads \
 && chown ferrite:ferrite /config /downloads
COPY --from=build /usr/local/bin/ferrite-daemon /usr/local/bin/ferrite-cli /usr/local/bin/
USER ferrite
ENV FERRITE_STATE_DIR=/config \
    FERRITE_DOWNLOAD_DIR=/downloads \
    FERRITE_WEB_BIND=0.0.0.0 \
    FERRITE_WEB_PORT=13005
VOLUME ["/config", "/downloads"]
# Web interface; BitTorrent peers (TCP) and DHT (UDP).
EXPOSE 13005 13003 13003/udp
STOPSIGNAL SIGTERM
ENTRYPOINT ["ferrite-daemon"]
