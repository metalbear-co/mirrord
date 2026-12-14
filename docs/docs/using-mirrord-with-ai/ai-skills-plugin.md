---
title: Agent Skills for mirrord
tags:
  - oss
  - team
  - enterprise
description: "Install the mirrord skills plugin to give AI coding assistants like Cursor and Claude Code domain-specific knowledge of how to work with mirrord."
---

# Agent Skills for mirrord

MetalBear maintains a **mirrord skills plugin** that extends AI coding assistants, such as Cursor and Claude Code with domain-specific knowledge about mirrord. Instead of relying solely on general instructions in `AGENTS.md`, these skills give your AI assistant built-in expertise for mirrord configuration, troubleshooting, and best practices.

{% embed url="https://www.youtube.com/watch?v=zbbJaorZYl0" %}

**See the mirrord agent skills plugin in action**

## What Are mirrord Skills?

Skills are reusable instruction modules that teach AI agents how to work with mirrord. When you install the mirrord skills plugin, your AI assistant can:

- Generate and validate `mirrord.json` configuration files
- Guide you through installation and your first mirrord session
- Help set up mirrord in CI pipelines
- Configure the mirrord operator for team environments
- Help set up [database branching](../sharing-the-cluster/db-branching.md) for your cluster
- Configure [queue splitting](../sharing-the-cluster/queue-splitting.md) for Kafka topics
- Make your services [propagate the baggage header](../sharing-the-cluster/header-propagation.md) across HTTP, gRPC, and queues, so filters, preview environments, and queue splitting follow a request end to end, and get a report of every hop where the header is still dropped
- Create [preview environments](../use-cases/preview-environments.md), ad hoc or per-PR in CI
- [Chaos test](../use-cases/chaos-testing.md) your app with per-session latency and connection-error rules


## Available Skills

For the full list of skills, what each one covers, and example prompts, see <a href="https://github.com/metalbear-co/skills/#mirrord-agent-skills" target="_blank" rel="noopener noreferrer">mirrord Agent Skills</a> in the <a href="https://github.com/metalbear-co/skills/" target="_blank" rel="noopener noreferrer">metalbear-co/skills</a> repository.

## Installing the mirrord Skills

The mirrord skills are distributed as a plugin that you install into your AI coding assistant. Installation steps depend on your tool.

Check the <a href="https://github.com/metalbear-co/skills/" target="_blank" rel="noopener noreferrer">mirrord skills repository</a> for the latest installation instructions...

The [mirrord MCP server](./mcp-server.md) also serves the skills, through its `get_skill` tool, in the versions that ship with your installed mirrord CLI. The Claude Code, Codex and Cursor plugins register that server for you, so your agent can validate the configs it writes, and the agent follows the server's skills over the plugin's copy. The server needs `mirrord` on the client's `PATH`, which clients started from a desktop launcher often don't see. If your client lists no `mirrord` tools, start it from a shell, or turn off the plugin's `mirrord` server and [register the server](./mcp-server.md#register-the-server) with the absolute path to `mirrord`. If you install the skills another way, [register the server](./mcp-server.md) yourself.

## Agents That Don't Support Agent Skills

GitHub Copilot and Cline read repository rules files instead of Agent Skills. The skills repository ships drop-in equivalents carrying the same core content in its <a href="https://github.com/metalbear-co/skills/tree/main/ports" target="_blank" rel="noopener noreferrer">ports directory</a>: copy `ports/github-copilot/copilot-instructions.md` into your repository's `.github/` folder, or `ports/cline/.clinerules` into the repository root.
