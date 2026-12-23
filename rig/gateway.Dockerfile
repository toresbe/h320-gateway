# Builds the gateway. Build context is the repository root.
FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY . .
# The echo test needs no transcoder, so no FFmpeg either.
RUN cargo build --release -p gateway --no-default-features --bin h320-gateway

FROM debian:trixie-slim
COPY --from=build /src/target/release/h320-gateway /usr/local/bin/h320-gateway
ENTRYPOINT ["h320-gateway"]
