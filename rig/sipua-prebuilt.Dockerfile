# Packages a sipua binary built on the host (`cargo build --release`),
# for quick iteration. Needs a host glibc no newer than Debian trixie's.
FROM debian:trixie-slim
COPY target/release/sipua /usr/local/bin/sipua
ENTRYPOINT ["sipua"]
