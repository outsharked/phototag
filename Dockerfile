# Dockerfile: two images from one build.
#   docker build -t phototag-server .                 (default: last stage)
#   docker build -t phototag-watch --target watch .
FROM rust:1.97-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release -p phototag-server -p phototag-watch

FROM debian:bookworm-slim AS watch
# exiftool reads and writes keywords in the photos; ffmpeg reads video and audio.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libimage-exiftool-perl ffmpeg \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -r -u 1000 phototag \
    && mkdir /data && chown phototag /data
COPY --from=build /build/target/release/phototag-watch /usr/local/bin/phototag-watch
# /data holds the index (a rebuildable cache) and the thumbnail cache.
VOLUME /data
EXPOSE 8081
USER phototag
ENTRYPOINT ["/usr/local/bin/phototag-watch"]
CMD ["--serve", "--config", "/config/phototag-watch.toml"]

FROM debian:bookworm-slim AS server
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -r -u 1000 phototag
COPY --from=build /build/target/release/phototag-server /usr/local/bin/phototag-server
ENV PHOTOTAG_LISTEN_ADDR=0.0.0.0:8080
EXPOSE 8080
USER phototag
ENTRYPOINT ["/usr/local/bin/phototag-server"]
