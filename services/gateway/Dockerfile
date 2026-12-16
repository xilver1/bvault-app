# syntax=docker/dockerfile:1
#
# Build context MUST be the workspace root (shared crates live outside this dir):
#   docker build -f services/gateway/Dockerfile -t <repo>/gateway:<sha> .
#
# Rust is pinned: a floating `rust:1` broke the build the day a new compiler shipped.
# cargo-chef still floats; pin it with --version if it ever does the same.

# --- chef: shared toolchain + cargo-chef ------------------------------------
FROM public.ecr.aws/docker/library/rust:1.97.1-slim-bookworm AS chef
RUN cargo install cargo-chef --locked
WORKDIR /app

# --- planner: capture the dependency recipe (no compilation) ----------------
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# --- builder: cook deps (cached), then build just this binary ----------------
FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
# `-p` scopes the cook to the gateway's dependency subtree only. The gateway
# uses bvault-core without its features, so this compiles no audio code and
# no OpenSSL. Cached until Cargo.toml / Cargo.lock change.
RUN cargo chef cook --release -p bvault-gateway --recipe-path recipe.json
COPY . .
RUN cargo build --release -p bvault-gateway

# --- runtime: distroless, nonroot, no shell ---------------------------------
FROM gcr.io/distroless/cc-debian12:nonroot AS runtime
COPY --from=builder /app/target/release/gateway /usr/local/bin/gateway
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/gateway"]