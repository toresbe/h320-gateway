# Packages a gateway binary built on the host (`cargo build --release`),
# for quick iteration. Needs a host glibc no newer than Debian trixie's.
FROM debian:trixie-slim
COPY target/release/h320-gateway /usr/local/bin/h320-gateway
ENTRYPOINT ["h320-gateway"]
