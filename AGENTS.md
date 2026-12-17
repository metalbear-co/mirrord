# mirrord

mirrord lets developers run local processes in the context of their Kubernetes cloud environment. Crate-specific
architecture and design notes live in crate-level doc comments. Read them before making substantive changes to a crate,
and check `README.md` or `CONTRIBUTING.md` files in relevant directories for directory-specific guides.

## Core Crates

- `mirrord-layer`: loaded via `LD_PRELOAD`/`DYLD_INSERT_LIBRARIES`; intercepts libc calls and sends protocol messages to
  the intproxy.
- `mirrord-intproxy`: local process spawned by the CLI that bridges layers of the same session and 1 agent.
- `mirrord-agent`: in-cluster component running in the target pod's context and network namespace.
- `mirrord-protocol`: shared wire messages (`ClientMessage`, `DaemonMessage`) between layer, intproxy, and agent.
- `mirrord-config`: config types, validation, and user-facing schema docs.
- `mirrord`: CLI that resolves config, connects to the agent/operator, starts the intproxy, and launches the local
  process.

## Commands

Build, lint, format, and test with Bazel rather than Cargo:

```bash
# build all targets
bazel build --keep_going //...

# run clippy
bazel build --config=clippy --keep_going //...

# run rustdoc
bazel build --config=doc //...

# run unit and integration tests
bazel test //...

# lint the entire repo (except clippy)
bazel run //:lint

# format the entire repo
bazel run //:format

# build and run the mirrord CLI
bazel run //mirrord/cli -- $args

# build and load a local agent image into Docker
bazel run //mirrord/agent:image_load --//mirrord/agent:image_tag=$you/agent:dev
```

## Guidelines

- The CLI ships the layer and intproxy inside its binary, but the agent and operator ship independently. Gate new agent
  messages on negotiated protocol versions (`mirrord/protocol/src/lib.rs`) and new operator capabilities on
  `require_feature(NewOperatorFeature::...)` (`mirrord/operator/src/lib.rs`). Older CLIs must keep working against newer
  operators.
- Keep secrets out of every log line, span field, and error message: log headers, queue properties, and env vars by name
  rather than value, never format whole requests, messages, bodies, header maps, or environments (skip them in
  `#[tracing::instrument]` or use `skip_all`), and where values must be logged (such as
  `mirrord/intproxy/src/proxies/incoming.rs`) redact names matching `mirrord_protocol::tcp::is_sensitive_name`.
- Prefer unit tests or `mirrord-layer-tests` integration tests over end-to-end tests (`//tests:e2e`), which need a
  cluster.
- Every PR needs a towncrier fragment in `changelog.d/` (`<github-issue>.<type>.md` or `+<name>.<type>.md`, never
  private tracker IDs), written for users. Never edit `CHANGELOG.md`.
