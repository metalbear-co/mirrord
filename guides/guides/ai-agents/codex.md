---
title: How to Let Codex Test Its Changes Against Your Staging Cluster
description: Set up Codex to run the code it writes against the real services in your staging Kubernetes cluster with mirrord, with no deploy and no mocks to maintain.
draft: false
toc: true
tags: ["oss", "team", "enterprise"]
---

# Test Codex Changes Against Staging

Codex can write a change to a microservice in seconds or minutes. To check that the change works, it needs the things that the service talks to: the other services, the queues, the database, and the configuration of the real environment. On a laptop, those are missing or mocked, so Codex can only check that the code compiles and that the unit tests pass.

mirrord closes that gap. Codex runs the service on your machine, and mirrord connects the process to a pod in your staging cluster. The process gets the pod's environment variables, DNS, network access, and incoming traffic. Codex can then run the service and its tests against the real services in staging, read the real responses, and fix what breaks before you review the change. Nothing is built or deployed. With mirrord for Teams, Codex can also create a [preview environment](https://metalbear.com/mirrord/docs/use-cases/preview-environments) for a pull request that you and your colleagues can open.

This also works when many developers and Codex sessions test against the same staging cluster at the same time. With the mirrord Operator, each session gets only its own requests, its own queue messages, and its own database branch, so the sessions do not break each other or the deployed services.

This guide sets this up for one service in about five minutes, with the Codex CLI or the Codex IDE extension on your machine. To set up many services at once, use the [meta-prompt](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/the-meta-prompt).

## What you need

- The Codex CLI or the Codex IDE extension.
- A kubeconfig with access to a **staging or development** cluster.
- A service that runs in that cluster, and its source code on your machine.

## 1. Install the mirrord CLI

{% tabs %}
{% tab title="macOS/Linux" %}

```sh
brew install metalbear-co/mirrord/mirrord
```

{% endtab %}
{% tab title="Windows" %}

```powershell
choco install mirrord
```

{% endtab %}
{% endtabs %}

For other install methods, see [Install mirrord](https://metalbear.com/mirrord/docs/getting-started/quick-start/install-mirrord).

Check the install with `mirrord --version`, and check cluster access with `kubectl get pods -n <namespace>`.

## 2. Add mirrord to Codex

Register the [mirrord MCP server](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/mcp-server), then restart Codex:

```sh
codex mcp add mirrord -- mirrord mcp
```

If Codex lists no `mirrord` tools, register the server again with the absolute path that `which mirrord` prints.

The server gives Codex the mirrord skills for your installed version: how to find a target, write a valid config, run a session, and use the features for shared clusters. It also validates every config Codex writes against your version's schema.

You can also install the skills as a Codex plugin. In a terminal, add the mirrord plugin marketplace:

```sh
codex plugin marketplace add metalbear-co/skills
```

Then start Codex, enter `/plugins`, and install the `mirrord` plugin. See [Agent Skills for mirrord](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/ai-skills-plugin) for the full list of skills.

## 3. Add the mirrord config to the repository

Save this file as `mirrord-up.yaml` at the root of the repository. Change the context, the target, and the command to match your service. To pick the target from your cluster instead, run `mirrord up init`.

```yaml
common:
  context: staging
services:
  orders-api:
    target:
      path: deployment/orders-api
      namespace: staging
    run:
      command: ["npm", "start"]
```

Two settings keep the session safe on a shared cluster:

- **The context.** `context` is the name of the staging context in your kubeconfig. It keeps the session on staging after you switch contexts.
- **The session key.** `mirrord up --key <your-name>` steals only the requests whose `baggage` header has the entry `mirrord-session=<your-name>`. All other requests keep going to the deployed service, so your session does not break staging for the rest of the organization.

See [Running Several Services with mirrord up](https://metalbear.com/mirrord/docs/using-mirrord/multiple-concurrent-sessions) for the other settings.

## 4. Tell Codex how to test in this repository

{% hint style="warning" %}
If the integration tests write to or delete data in a database that other people use, do not run them against the shared database. Use [DB branching](https://metalbear.com/mirrord/docs/sharing-the-cluster/db-branching) to give the session its own copy, or leave the test line out.
{% endhint %}

Add a short section to the `AGENTS.md` file at the root of the repository. Codex reads this file at the start of each session.

```markdown
## Testing against staging

ALWAYS test changes to <service> against the staging cluster with mirrord before you report them as done.

- Start the service in the background with `mirrord up --no-ui --key <your-name>`, and keep it running while you test.
  Restart it after each code change, unless the service reloads by itself.
- Send test requests with the header `baggage: mirrord-session=<your-name>`, so that only your requests reach your local process.
- Run the integration tests (if the service has them) with the service running, against <staging URL>.
- Stop `mirrord up` when you are done. Do not leave it running.
- NEVER target a production cluster.
- NEVER use `--mode replace`. It sends the traffic of all users to your process.
```

## 5. Propagate the header (if requests reach the service through other services)

The session key matches only the requests that reach the target with the header. If those requests come from other services, such as a frontend or an API gateway, those services must copy the `baggage` header onto the calls they make. This is [header propagation](https://metalbear.com/mirrord/docs/sharing-the-cluster/header-propagation). Many services already propagate `baggage`, because OpenTelemetry and other tracing libraries forward it by default. Skip this step if your services already propagate it, or if you send requests to the service directly.

The `mirrord-header-propagation` skill from step 2 sets it up. Ask Codex:

```
Use the mirrord-header-propagation skill to propagate the baggage header across my services.
```

## 6. Let mirrord run outside the Codex sandbox

In the default `workspace-write` sandbox, commands have no network access, so a mirrord session cannot reach the cluster. Codex then asks for approval each time it runs mirrord. A [rule](https://learn.chatgpt.com/docs/agent-configuration/rules) that allows mirrord lets these commands run outside the sandbox without a prompt.

Create the file `~/.codex/rules/default.rules`, or add to it if it exists:

```python
prefix_rule(
    pattern = ["mirrord", ["up", "ls"]],
    decision = "allow",
    justification = "mirrord connects local processes to the staging cluster",
    match = [
        "mirrord up --no-ui --key alice",
        "mirrord ls",
    ],
)
```

Restart Codex to load the rule. To check the rule, run:

```sh
codex execpolicy check --pretty \
  --rules ~/.codex/rules/default.rules \
  -- mirrord up --no-ui --key alice
```

To share the rule with everyone who works in the repository, put the file in `.codex/rules/` in the repository instead. Codex loads project rules only when you trust the project.

The rule covers only the mirrord commands. The commands that Codex uses to test the service, such as `curl` to the staging URL or `kubectl`, still run in the sandbox, so they cannot reach the network. To let them reach staging, add this to `~/.codex/config.toml`:

```toml
[sandbox_workspace_write]
network_access = true
```

This setting gives network access to all commands in the sandbox, but keeps the limits on which files they can write. Without it, the test requests fail with a connection error. In an interactive session, Codex may ask for approval to run each one outside the sandbox.

Do not set `sandbox_mode = "danger-full-access"` for this. The rule lets mirrord through and keeps the sandbox for all other commands.

## 7. Ask Codex to make and test a change

Some prompts to start with:

- "Add a `currency` field to the `/orders` response. Then run the service with mirrord and call `/orders` on staging with my header to check the new field."
- "Run the integration tests for this service against staging with mirrord, and fix what fails."
- "Before you change the payment client, run the service with mirrord and print the real response from the payments service, so you see the actual schema."

Codex starts `mirrord up`, sends requests with your header, reads the responses and logs, and changes the code until the result is correct. The first session on a cluster takes longer, because mirrord starts its agent pod.

## More than one developer or agent on the same cluster

Open-source mirrord works on any cluster. When several developers or several Codex sessions test against the same service at the same time, the cluster needs the mirrord Operator, which is part of mirrord for Teams. With the Operator, each session gets only the requests that carry its own session key, and `mirrord up` also gives it:

- its own branch of a staging database ([DB branching](https://metalbear.com/mirrord/docs/sharing-the-cluster/db-branching)), so its writes do not change the shared data
- only its own messages from a shared queue ([queue splitting](https://metalbear.com/mirrord/docs/sharing-the-cluster/queue-splitting)) for Kafka, SQS, RabbitMQ, and other brokers

A [preview environment](https://metalbear.com/mirrord/docs/use-cases/preview-environments) keeps the change running after the session ends, for review.

If the cluster has no license, Codex can start a seven-day Enterprise trial itself with `mirrord operator signup`, install the Operator with `mirrord operator install --from-signup`, and give you a link to claim it. See [Agent-Started Trials](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/agent-started-trials).

## If a session does not start

- **The session cannot reach the cluster.** Check that the command ran outside the sandbox. If Codex asks for approval for each mirrord command, the rule did not match. Rules match a command only when Codex runs it alone: a command inside a longer shell script, with `&`, `>`, or an environment variable before it, does not match. Check the rule with `codex execpolicy check`, and restart Codex. Then check that `kubectl get pods -n <namespace>` works from the same terminal.
- **mirrord starts, but the test requests fail with a connection error.** The requests run in the sandbox. Set `network_access = true` as in step 6, and restart Codex.
- **Codex cannot connect to the mirrord agent.** Check that you can create pods in the namespace where mirrord starts its agent. Without the Operator, that is the current namespace of your kubecontext, not the target's namespace, unless you set `agent.namespace` under `services.<name>.config_patch` in `mirrord-up.yaml`. Tell Codex to stop and report the error after two failures, not to retry in a loop.
- **The requests do not reach the local process.** Check that the requests carry the `baggage` entry `mirrord-session=<your-name>`, with the same key as `--key`. If the requests come through other services, check that those services [propagate the header](https://metalbear.com/mirrord/docs/sharing-the-cluster/header-propagation).
- **The service reads a file that is not on your machine.** mirrord reads files from the pod by default. Change the `fs` setting of the service if it must read local files.

For other errors, see [Common Issues](https://metalbear.com/mirrord/docs/faq/troubleshooting/common-issues).

## Related

- [mirrord MCP Server](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/mcp-server)
- [Agent Skills for mirrord](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/ai-skills-plugin)
- [Test Claude Code changes against staging](claude-code.md)
- [Test Cursor changes against staging](cursor.md)
- [Configure AI agents to use mirrord](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/the-meta-prompt) (the meta-prompt)
- [metalbear.com/agents.md](https://metalbear.com/agents.md), instructions written for agents
