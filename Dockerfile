FROM rust:1.100-alpine AS builder
RUN apk add --no-cache build-base
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN cargo build --locked --release --bins

FROM alpine:3.23
ARG INCLUDE_RCLONE=false
RUN apk add --no-cache ca-certificates tzdata \
    && if [ "$INCLUDE_RCLONE" = true ]; then apk add --no-cache rclone; fi
COPY --from=builder /src/target/release/ytm-sync /src/target/release/ytm-authorize /usr/local/bin/
ENV CONFIG_DIR=/config MUSIC_ROOT=/music RUNTIME_DIRECTORY=/run/ytm-sync
ENTRYPOINT ["/usr/local/bin/ytm-sync"]
CMD ["--daemon"]
