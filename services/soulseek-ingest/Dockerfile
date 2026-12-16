# soulseek-ingest image.
#
# Build from the workspace root:
#   docker build -f services/soulseek-ingest/Dockerfile -t <repo>/soulseek-ingest:<sha> .

# --- chef -------------------------------------------------------------------
FROM public.ecr.aws/docker/library/rust:1.97.1-slim-bookworm AS chef
RUN cargo install cargo-chef --locked
WORKDIR /app

# --- planner ----------------------------------------------------------------
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# --- builder ----------------------------------------------------------------
FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release -p bvault-soulseek-ingest --recipe-path recipe.json
COPY . .
RUN cargo build --release -p bvault-soulseek-ingest

# --- runtime: distroless, nonroot, no shell ---------------------------------
FROM gcr.io/distroless/cc-debian12:nonroot AS runtime
COPY --from=builder /app/target/release/soulseek-ingest /usr/local/bin/soulseek-ingest
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/soulseek-ingest"]
