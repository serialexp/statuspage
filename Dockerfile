# syntax=docker/dockerfile:1

FROM rust:1.99-bookworm AS builder
WORKDIR /src

# Cache dependency builds separately from source changes
COPY Cargo.toml Cargo.lock* ./
RUN mkdir -p src && printf 'fn main() {}\n' > src/main.rs && cargo build --release && rm -rf src

COPY src ./src
RUN touch src/main.rs && cargo build --release --locked 2>/dev/null || cargo build --release

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=builder /src/target/release/statuspage /usr/local/bin/statuspage

ENV STATUSPAGE_LISTEN=0.0.0.0:8090
EXPOSE 8090

ENTRYPOINT ["/usr/local/bin/statuspage"]
