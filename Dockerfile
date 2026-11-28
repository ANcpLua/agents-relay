FROM rust:1.100.0-bookworm AS build
WORKDIR /relay
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY schema ./schema
RUN cargo build --locked --release --bin agents-relay

FROM debian:bookworm-slim
COPY --from=build /relay/target/release/agents-relay /usr/local/bin/agents-relay
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/agents-relay"]
