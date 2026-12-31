# `mirrord-mcp`

## Overview

`mirrord-mcp` is the MCP server behind `mirrord mcp`, which exposes mirrord to AI agents over stdio.

Tools are registered in the `tools` module and must be answered offline, from what is compiled into the binary. Usage
is reported through `mirrord-analytics`. Each tool call is reported with the tool's name, so a new tool needs no
telemetry code.

The docs, guides and skills it answers from are `docs/docs`, `guides/guides` and `skills/skills` at the repository
root, which `:corpus` in `BUILD.bazel` packs into the binary, so a build serves those of the checkout it is built from.
Change them there. `docs/BUILD.bazel`, `guides/BUILD.bazel` and `skills/BUILD.bazel` select the files that it packs.

The tests in `src/corpus.rs` are the checks every page and skill has to pass to ship. CI runs them in `build-test`, or
in the `lint` job when a pull request only changes `docs/`, `guides/` or `skills/`.
