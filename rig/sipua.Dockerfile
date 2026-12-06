# Builds the `sipua` test tool. Build context is the repository root.
FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p sip --bin sipua

FROM debian:trixie-slim
COPY --from=build /src/target/release/sipua /usr/local/bin/sipua
ENTRYPOINT ["sipua"]
