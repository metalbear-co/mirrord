---
title: AI Coding Agents
description: Guides that let an AI coding agent run its changes against a shared staging cluster, so that it checks its own work before it opens a pull request.
tags:
  - oss
  - team
  - enterprise
---

# AI Coding Agents

These guides set up mirrord for one AI coding agent each. mirrord lets the agent run the code that it changed against a shared staging cluster, with the real services, data and traffic, and check the result before it opens a pull request. For the mirrord MCP server, the agent skills and the instructions to give an agent, see [Using mirrord with AI](../../using-mirrord-with-ai/README.md). For agents that run in a sandbox, see [AI Sandboxes](../../using-mirrord-with-ai/sandboxes.md).

| Agent | Guide |
|---|---|
| Claude Code | [Test Claude Code Changes Against Staging](../../using-mirrord-with-ai/claude-code.md) |
| Claude Ship | [Test Claude Ship Pull Requests Against Staging](../../using-mirrord-with-ai/claude-ship.md) |
| Devin | [Test Devin Changes Against Staging](../../using-mirrord-with-ai/devin.md) |
| Factory Droid | [Test Factory Droid Changes Against Staging](../../using-mirrord-with-ai/factory.md) |
| Cursor, Codex and other cloud agents | [Using mirrord with Cloud Agents](../../using-mirrord-with-ai/cloud-agents.md) |
