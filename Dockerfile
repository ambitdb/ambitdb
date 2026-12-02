# syntax=docker/dockerfile:1
#
# AmbitDB in a container.
#
#   docker run --rm -v "$PWD/data:/data" -p 127.0.0.1:7744:7744 ghcr.io/ambitdb/ambitdb \
#     serve /data/company.ambit --rules /data/rules.toml --listen 0.0.0.0:7744 --insecure
#
# Inside a container the server listens on 0.0.0.0, which it allows only with users and TLS
# (--users, --tls-cert, --tls-key) or with --insecure. --insecure is safe above because -p
# publishes the port on 127.0.0.1 only. See docs/DEPLOY.md and docs/SERVER.md.

# The same compiler as rust-toolchain.toml.
FROM rust:1.97-slim-trixie AS build
WORKDIR /src

# Dependencies first, in their own layer, so changing AmbitDB's code does not rebuild them.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs && touch src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
RUN touch src/main.rs src/lib.rs && cargo build --release --locked --bin ambitdb

# Distroless: the C runtime and nothing else (no shell, no package manager), as a non-root user.
FROM gcr.io/distroless/cc-debian13:nonroot

LABEL org.opencontainers.image.title="AmbitDB" \
      org.opencontainers.image.description="Who can reach what: today, or on any day in the past." \
      org.opencontainers.image.source="https://github.com/ambitdb/ambitdb" \
      org.opencontainers.image.licenses="Apache-2.0"

COPY --from=build /src/target/release/ambitdb /usr/local/bin/ambitdb
WORKDIR /data
EXPOSE 7744
ENTRYPOINT ["ambitdb"]
CMD ["--help"]
