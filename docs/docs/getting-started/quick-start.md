---
title: Quick Start
date: 2020-11-16T12:59:39.000Z
lastmod: 2020-11-16T12:59:39.000Z
draft: false
images: []
menu:
  docs:
    parent: overview
weight: 105
toc: true
tags:
  - oss
  - team
  - enterprise
shallowToc: true
description: "Where to start with mirrord: install it and run your first session, or install the Operator for your team."
---

# Quick Start

Get mirrord running against your cluster in a few minutes.

## Developers

- **From the terminal:**
  1. [Install mirrord](install-mirrord.md): the CLI.
  2. [mirrord MCP Server](../using-mirrord-with-ai/mcp-server.md) (optional): your AI agent generates mirrord configs, validates them deterministically, explains each option, and follows mirrord's skills and safe defaults, all offline.
  3. [Onboarding Wizard](onboarding-wizard.md) (optional): generate a `mirrord-up.yaml` for your services.
  4. [Starting your first session](first-session.md): run your local code in the context of your Kubernetes cluster or Amazon ECS service.
- **From VS Code, Cursor or a JetBrains IDE:** [Use mirrord in your IDE](use-mirrord-in-your-ide.md): install the extension, then run or debug your app against your Kubernetes cluster or Amazon ECS service.

## Platform teams

The Operator lets a team share a cluster and adds the Team and Enterprise features. [Install it](install-the-operator.md) once per cluster, with a [mirrord for Teams](what-is-mirrord.md#mirrord-for-teams) or [Enterprise](what-is-mirrord.md#enterprise-plan) license, or a 7-day trial.
