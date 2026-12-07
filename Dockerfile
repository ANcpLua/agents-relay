FROM rust:1.100.0-bookworm AS build
WORKDIR /relay
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY schema ./schema
# deployment/build holds the commit the upload was made from, written by the deploy command
# (RUNBOOK section 2, step 4); /health answers it, or "unknown" when the file is missing.
COPY deployment ./deployment
RUN RELAY_BUILD="$(cat deployment/build 2>/dev/null || echo unknown)" \
    cargo build --locked --release --bin agents-relay

FROM debian:bookworm-slim
COPY --from=build /relay/target/release/agents-relay /usr/local/bin/agents-relay
COPY deployment/relay-start /usr/local/bin/relay-start
# The mail store lives on Railway's volume at /data, which Railway mounts as root. The image
# starts as root only for relay-start, which hands /data to user 65532 and then runs the relay
# as 65532.
RUN install -d -m 0700 -o 65532 -g 65532 /data \
    && chmod 0755 /usr/local/bin/relay-start \
    && command -v setpriv
ENTRYPOINT ["/usr/local/bin/relay-start"]
CMD ["/usr/local/bin/agents-relay"]
