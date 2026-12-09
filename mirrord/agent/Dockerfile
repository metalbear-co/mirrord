FROM --platform=$BUILDPLATFORM ghcr.io/metalbear-co/ci-agent-build:a15f775caaf65c1d08224d51dc51500f826a7405 AS builder
ARG TARGETARCH
WORKDIR /app

COPY ./mirrord/agent/platform.sh /app/
RUN ./platform.sh

# this takes around 1 minute since libgit2 is slow https://github.com/rust-lang/cargo/issues/9167
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true

# Install mold linker for faster linking
RUN apt-get update && apt-get install -y mold && rm -rf /var/lib/apt/lists/*

# Use mold linker for faster linking
ENV RUSTFLAGS="-C link-arg=-fuse-ld=mold"



# Copy order is important here, since we want the cache to be invalidated as less as possible
# so we start with the most static files, then the most dynamic ones
COPY .cargo /app/.cargo
COPY mirrord/macros /app/mirrord/macros
COPY mirrord/nightly-polyfill /app/mirrord/nightly-polyfill
COPY mirrord/tls-util /app/mirrord/tls-util
COPY mirrord/test-macros /app/mirrord/test-macros
COPY mirrord/jaq /app/mirrord/jaq
COPY mirrord/protocol /app/mirrord/protocol
COPY mirrord/protocol-io /app/mirrord/protocol-io
COPY mirrord/remote-layer-protocol /app/mirrord/remote-layer-protocol
COPY mirrord/cluster-auth /app/mirrord/cluster-auth
COPY mirrord/sessions-manager/client /app/mirrord/sessions-manager/client
COPY mirrord/sessions-manager/protocol /app/mirrord/sessions-manager/protocol
COPY mirrord/operator-websocket /app/mirrord/operator-websocket
COPY mirrord/agent /app/mirrord/agent
COPY Cargo.toml Cargo.lock CHANGELOG.md README.md LICENSE rust-toolchain.toml /app/

# workspace files requires all members to exist while most of those aren't really needed
# so we remove from the workspace. `default-members` goes first: it names crates not copied here,
# and its `members` substring would otherwise make the members rewrite match it too.
RUN sed -i '/^default-members = \[/,/^\]/d' /app/Cargo.toml && \
    sed -i '/members = \[/,/\]/c\members = [\n    "mirrord/agent",\n    "mirrord/agent/env",\n    "mirrord/agent/iptables",\n    "mirrord/cluster-auth",\n    "mirrord/jaq",\n    "mirrord/macros",\n    "mirrord/nightly-polyfill",\n    "mirrord/operator-websocket",\n    "mirrord/protocol",\n    "mirrord/protocol-io",\n    "mirrord/remote-layer-protocol",\n    "mirrord/sessions-manager/client",\n    "mirrord/sessions-manager/protocol",\n    "mirrord/test-macros",\n    "mirrord/tls-util",\n]' /app/Cargo.toml


# Build final binary against BuildKit cache mounts. The target directory is one of them, so cargo's
# own fingerprints skip every registry and git dependency unchanged since the last build on this
# builder. The workspace crates are touched first: cargo judges a path crate fresh by its files'
# mtimes, and the copied sources carry the checkout's mtimes, which are not reliably newer than
# the rlibs a previous build of another revision left in the cached target directory. Without the
# touch, an agent built from a new revision has linked against stale `mirrord-tls-util` and
# `mirrord-agent-env` rlibs and failed with unresolved imports.
#
# The `.2.34` suffix links against glibc 2.34 instead of zig's older default. From 2.34 on, glibc
# has `librt` (`timer_create`, used by the jq sandbox) in `libc.so.6`, and the runtime image below
# ships no `librt.so.1`. Its own glibc is newer, so it runs the binary either way.
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=cargo-registry-agent-$TARGETARCH,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,id=cargo-git-agent-$TARGETARCH,sharing=locked \
    --mount=type=cache,target=/app/target,id=target-agent-$TARGETARCH,sharing=locked \
    find /app/mirrord /app/Cargo.toml /app/Cargo.lock -type f -exec touch {} + && \
    cargo zigbuild --manifest-path /app/mirrord/agent/Cargo.toml --target $(cat /.platform).2.34 --release && \
    # Copy binary out of cached target directory
    cp /app/target/$(cat /.platform)/release/mirrord-agent /mirrord-agent

FROM ghcr.io/metalbear-co/ci-agent-runtime:a15f775caaf65c1d08224d51dc51500f826a7405
COPY --from=builder /mirrord-agent /

CMD ["./mirrord-agent"]
