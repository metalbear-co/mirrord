# Overridable so local builds can compile in the same image as the CI runner.
ARG BUILDER_IMAGE=ghcr.io/metalbear-co/ci-agent-build:a15f775caaf65c1d08224d51dc51500f826a7405
FROM ${BUILDER_IMAGE} AS builder
# The CI runner image installs a single toolchain without making it the default, leaving the choice
# to its checkout's rust-toolchain.toml, which this build context does not have.
RUN rustup default >/dev/null 2>&1 \
    || rustup default "$(rustup toolchain list | head -n1 | cut -d' ' -f1)"
WORKDIR /app

COPY Cargo.toml Cargo.toml
COPY backend/Cargo.toml backend/Cargo.toml
COPY backend/src backend/src
RUN cargo build -p capabilities-rust-backend

FROM debian:trixie-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app

RUN --mount=type=bind,from=builder,source=/app/target,target=/builder-target,ro \
    cp "/builder-target/debug/capabilities-rust-backend" /app/capabilities-rust-backend

ENTRYPOINT ["/app/capabilities-rust-backend"]
