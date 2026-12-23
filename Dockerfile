# syntax=docker/dockerfile:1

FROM rust:1.99-trixie AS builder
WORKDIR /src

# Cache dependency compilation separately from source changes
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && printf 'fn main() {}\n' > src/main.rs && cargo build --release --locked && rm -rf src

COPY src ./src
RUN touch src/main.rs && cargo build --release --locked

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -r -u 10001 -s /usr/sbin/nologin statuspage \
    && mkdir -p /var/lib/statuspage \
    && chown statuspage:statuspage /var/lib/statuspage

COPY --from=builder /src/target/release/statuspage /usr/local/bin/statuspage

USER statuspage
ENV STATUSPAGE_LISTEN=0.0.0.0:8090
EXPOSE 8090

ENTRYPOINT ["/usr/local/bin/statuspage"]
