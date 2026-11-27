ARG YTDL_SUB_IMAGE=ghcr.io/jmbannon/ytdl-sub:ubuntu-latest
FROM rust:1.90-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY templates ./templates
COPY scripts ./scripts
RUN cargo build --release --locked

FROM ${YTDL_SUB_IMAGE}
COPY --from=builder /build/target/release/ytdl-sub-web /usr/local/bin/ytdl-sub-web
RUN mkdir -p /work /history && chown 1000:1000 /work /history
WORKDIR /work
ENV HOME=/work \
    YTDL_WEB_BIND=0.0.0.0:8080 \
    YTDL_WEB_HISTORY_DIR=/history
EXPOSE 8080
USER 1000:1000
ENTRYPOINT ["/usr/local/bin/ytdl-sub-web"]
CMD []
