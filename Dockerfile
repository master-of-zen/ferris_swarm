FROM rust:1.95-alpine3.23 AS builder
RUN apk add --no-cache build-base cmake musl-dev pkgconf perl
WORKDIR /src
COPY Cargo.toml Cargo.lock config.toml ./
COPY crates ./crates
RUN cargo build --release --bin ferris-swarm --locked

FROM alpine:3.23
RUN apk add --no-cache ffmpeg ca-certificates libgcc \
    && adduser -D -h /data swarm
WORKDIR /app
COPY --from=builder /src/target/release/ferris-swarm /usr/local/bin/ferris-swarm
COPY config.toml /app/config.toml
ENV HOME=/data
USER swarm
EXPOSE 8443/tcp
ENTRYPOINT ["ferris-swarm"]
CMD ["worker", "--config", "/app/config.toml"]
