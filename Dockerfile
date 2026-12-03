FROM rust:1.96-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --locked --release

FROM debian:bookworm-slim
COPY --from=build /build/target/release/homehub /usr/local/bin/homehub
ENTRYPOINT ["/usr/local/bin/homehub", "addon", "serve-supervisor-options"]
