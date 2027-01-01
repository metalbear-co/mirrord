---
description: Step-by-step guides for AI coding agents, AI sandboxes, CI, end-to-end tests, queues, and microservices in Kubernetes with mirrord
layout:
  pagination:
    visible: false
---

# Guides

These guides show how to set up [mirrord](https://metalbear.com/mirrord/) for one tool or one task, from start to end. For what mirrord does and how its features work, see the [mirrord docs](https://metalbear.com/mirrord/docs).

## AI Guides

Use mirrord to test AI-generated code and run AI coding agents against your Kubernetes cluster.

| Guide | Description |
|-------|-------------|
| **[How to Set Up AI Tools with mirrord](ai-guides/setting-up-mirrord-for-ai-tools.md)** | Configure Cursor, Claude Code, Copilot, Codex, and Windsurf |
| **[How to Test AI-Generated Code with mirrord](ai-guides/testing-ai-generated-code.md)** | Validate AI-generated code against your Kubernetes cluster |
| **[Autonomous AI Workflows with mirrord](ai-guides/running-ai-agents-with-mirrord.md)** | Set up E2E guardrails so agents validate their own changes |

## AI Coding Agents

Let a coding agent run its changes against your staging cluster before it opens a pull request.

| Agent | Guide |
|-------|-------|
| **Claude Code** | [Test Claude Code Changes Against Staging](ai-agents/claude-code.md) |
| **Cursor** | [Test Cursor Changes Against Staging](ai-agents/cursor.md) |
| **Codex** | [Test Codex Changes Against Staging](ai-agents/codex.md) |
| **Cloud agents (Cursor, Codex, and others)** | [Using mirrord with Cloud Agents](ai-agents/cloud-agents.md) |
| **Devin** | [Test Devin Changes Against Staging](ai-agents/devin.md) |
| **Factory Droid** | [Test Factory Droid Changes Against Staging](ai-agents/factory.md) |

## AI Sandboxes

Run code from an AI sandbox against your staging cluster.

| Sandbox | Guide |
|---------|-------|
| **E2B** | [Test E2B Sandbox Code Against Staging](sandboxes/e2b.md) |
| **Modal** | [Test Modal Sandbox Code Against Staging](sandboxes/modal.md) |
| **Daytona** | [Test Daytona Sandbox Code Against Staging](sandboxes/daytona.md) |

## CI and Preview Environments

Run mirrord in your CI pipeline, and start a preview environment for each pull request.

| Tool | Guide |
|------|-------|
| **GitHub Actions** | [Preview Environments in CI](ci/preview-environments-in-ci.md) |
| **GitLab CI** | [GitLab CI](ci/gitlab-ci.md) |
| **Jenkins** | [Jenkins](ci/jenkins.md) |
| **Argo CD** | [Argo CD](ci/argo-cd.md) |
| **Claude Ship** | [Test Claude Ship Pull Requests Against Staging](ci/claude-ship.md) |

## End-to-End Tests

Run browser tests from your machine or from CI against a shared staging cluster.

| Tool | Guide |
|------|-------|
| **Playwright** | [Playwright](e2e-tests/playwright.md) |
| **Cypress** | [Cypress](e2e-tests/cypress.md) |

## Queue Guides

Test queue consumers and workflow workers against a shared staging queue. Start with the [overview](queue-guides/overview.md).

| Queue | Guide |
|-------|-------|
| **Amazon SQS** | [How to Debug SQS Consumers](queue-guides/how-to-debug-sqs-consumers.md) |
| **Azure Service Bus** | [How to Test Azure Service Bus Consumers](queue-guides/how-to-test-azure-service-bus-consumers.md) |
| **BullMQ** | [How to Test BullMQ Workers](queue-guides/how-to-test-bullmq-workers.md) |
| **Google Cloud Pub/Sub** | [How to Test GCP Pub/Sub Consumers](queue-guides/how-to-test-gcp-pubsub-consumers.md) |
| **Kafka** | [How to Debug Kafka Consumers](queue-guides/how-to-debug-kafka-consumers.md) |
| **NATS** | [How to Test NATS Consumers](queue-guides/how-to-test-nats-consumers.md) |
| **RabbitMQ** | [How to Test RabbitMQ Consumers](queue-guides/how-to-test-rabbitmq-consumers.md) |
| **Redis Pub/Sub** | [How to Test Redis Pub/Sub Consumers](queue-guides/how-to-test-redis-pubsub-consumers.md) |
| **Temporal** | [How to Test Temporal Workers](queue-guides/how-to-test-temporal-workers.md) |

## Language Guides

Debug microservices written in your language of choice, with IDE integration and CLI workflows.

| Language | IDE | Guide |
|----------|-----|-------|
| **Java** | IntelliJ IDEA | [How to Debug Java Microservices](language-guides/how-to-debug-a-java-microservice.md) |
| **Go** | GoLand | [How to Debug Go Microservices](language-guides/how-to-debug-a-go-microservice.md) |
| **Node.js** | VS Code | [How to Debug Node.js Microservices](language-guides/how-to-debug-a-nodejs-microservice.md) |
| **Kotlin** | IntelliJ IDEA | [How to Debug Kotlin Microservices](language-guides/how-to-debug-a-kotlin-microservice.md) |
| **Ruby** | RubyMine | [How to Debug Ruby Microservices](language-guides/how-to-debug-a-ruby-microservice.md) |
| **PHP** | CLI | [How to Debug PHP Microservices](language-guides/how-to-debug-a-php-microservice.md) |
| **Python** | VS Code | [How to Debug Python Microservices](language-guides/how-to-debug-a-python-microservice.md) |
| **.NET** | VS Code | [How to Debug .NET Microservices](language-guides/how-to-debug-a-dotnet-microservice.md) |

***

{% hint style="info" %}
Most guides use a sample application. Each guide links to its source code.
{% endhint %}
