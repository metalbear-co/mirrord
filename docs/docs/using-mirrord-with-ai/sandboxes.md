---
title: Run AI Sandbox Code Against Staging
description: How mirrord lets an AI agent run the code it writes in a sandbox against the real services in your shared staging cluster, and the limits and troubleshooting that apply on all sandbox platforms.
draft: false
toc: true
tags: ["enterprise"]
---

# Run AI Sandbox Code Against Staging

Sandbox platforms such as E2B, Modal, and Daytona give AI agents an isolated sandbox to run the code they write. The sandbox holds whatever you put in it: the repo, its dependencies, its unit tests. Putting the whole architecture in there too isn't practical, so the sandbox doesn't have the APIs, queues, and databases the code talks to. The agent can check that the code builds and that unit tests pass, but not that the change works against the rest of the system.

mirrord runs the code in the sandbox as if it were a pod of a service in your shared staging cluster. That service is called the target. Its outgoing traffic reaches the real services through the cluster, and requests to the target that carry the agent's own session key are routed to the sandbox. The agent can then test its change end to end, while other developers and agents keep using staging as usual.

![Without mirrord, agents in sandboxes take turns deploying to staging or collide. With mirrord, they all test against staging at the same time.](../.gitbook/assets/ai-sandbox-why.svg)

Each platform guide walks you through the whole setup, from cluster access to a Python script that creates a sandbox and checks that requests with the agent's session key reach it:

- [Test E2B Sandbox Code Against Staging](https://metalbear.com/mirrord/docs/guides/ai-sandboxes/e2b)
- [Test Modal Sandbox Code Against Staging](https://metalbear.com/mirrord/docs/guides/ai-sandboxes/modal)
- [Test Daytona Sandbox Code Against Staging](https://metalbear.com/mirrord/docs/guides/ai-sandboxes/daytona)

This page explains how it works, and holds the limits, troubleshooting, and FAQ that apply on all platforms.

## How it works

A script creates a sandbox from an image that contains mirrord, and gives it a kubeconfig and a CI API key. mirrord starts the service in the sandbox and connects it to the target in the staging cluster, through the mirrord Operator. The target continues to serve all requests, except the requests whose `baggage` header carries the session key of the agent. mirrord sends those requests to the service in the sandbox.

![How mirrord connects a sandbox to the staging cluster](../.gitbook/assets/ai-sandbox-flow.svg)

{% hint style="info" %}
These guides target a service in Kubernetes. mirrord can also target Amazon ECS tasks. See [Beyond Kubernetes](../using-mirrord/beyond-kubernetes/README.md).
{% endhint %}

## Behavior and limits

These limits apply on all platforms. Each platform page adds the limits of that platform.

- **The platform must allow the layer.** mirrord loads its layer into the service with `LD_PRELOAD`. A sandbox with its own Linux kernel, such as an E2B sandbox or a Modal sandbox with `runtime="vm"`, behaves like a Linux VM. A gVisor sandbox, such as a Modal sandbox with the gVisor runtime, implements the Linux system calls itself, and a Python service does not work there. See [Test Modal Sandbox Code Against Staging](https://metalbear.com/mirrord/docs/guides/ai-sandboxes/modal).
- **The image needs glibc.** The mirrord Linux binary needs glibc. Images based on Alpine or another musl distribution do not work, also with `gcompat`. Use a Debian or Ubuntu image.
- **mirrord runs on Linux x86_64 and aarch64 only.** The install script stops on other architectures.
- **The sandbox must reach the Kubernetes API server.** mirrord connects to the Operator through the Kubernetes API, so the sandbox needs no other path into the cluster. If your API server accepts only some source addresses, add the egress addresses of the sandbox platform.
- **Each sandbox needs its own session key.** Sandboxes with different keys can target the same service at the same time. Sandboxes with the same key get each other's requests.
- **The session ends with mirrord.** The session ends when the check script in the platform guide stops `mirrord up`, or when the platform stops the sandbox. Set the sandbox timeout longer than the tests.
- **Nothing from the sandbox is deployed.** The staging target continues to serve all requests without the session key.
- **Queues and databases are shared.** The service in the sandbox uses the same staging queues and databases as everyone else. That is fine when the change only serves HTTP requests and reads data. If the service consumes a queue, it competes with the staging service for the messages: use [queue splitting](../sharing-the-cluster/queue-splitting.md) so the sandbox gets only its own messages. If the change writes data or changes the schema, use [DB branching](../sharing-the-cluster/db-branching.md) so the sandbox works on its own copy of the database.

## Troubleshooting

These problems can occur on all platforms. Each platform page adds the problems of that platform.

| Problem | Cause and fix |
|---|---|
| mirrord prints nothing, and the command does not end. | The sandbox command has no terminal. Set `MIRRORD_PROGRESS_MODE=simple`. |
| `mirrord: not found`, or the binary does not start, on an Alpine image. | The image uses musl. Use an image with glibc, such as Debian. |
| `` `MIRRORD_CI_API_KEY` is required `` or `` `MIRRORD_CI_API_KEY` does not contain a valid mirrord CI API key ``. | The variable is not set, or it holds a placeholder, such as the value of a platform secret. Give the real key as an environment variable. |
| `... is forbidden: User "system:serviceaccount:..." cannot ...` | The agent identity does not have the permission. Bind it to `mirrord-operator-ci`, and give it `get` on the target deployment and `list` on pods. |
| A timeout when mirrord connects to the Kubernetes API. | The platform or the cluster blocks the connection. Allow the API server in the egress settings of the sandbox, and allow the platform in the authorized networks of the cluster. |
| `executable "gke-gcloud-auth-plugin" not found` or a similar error. | The kubeconfig uses an auth plugin that is not in the image. Use a kubeconfig with a service account token. |
| The staging service, not the sandbox, answers the request. | The steal is not active yet, or the `baggage` header does not carry the key. Send requests again for some seconds, and check the key. Also check that the ingress forwards the header. |

For logs, see [Collecting logs](../troubleshooting/collecting-logs.md). The check script in the platform guides writes the output of `mirrord up` and the service to `/tmp/mirrord-up.log`.

## FAQ

### Does each sandbox take a mirrord seat?

No. Sessions that use a CI API key are machine sessions. They count towards the concurrent machine sessions of your [plan](https://metalbear.com/mirrord/pricing/).

### Can many agents use the same staging service at the same time?

Yes. Give each sandbox a different session key. Each session then steals only the requests with its own key, and the staging service serves all other requests.

### Why run `mirrord up` in the background?

`mirrord up` runs until it stops. In the background, the same script can send requests and run tests while the service runs, and then stop the session.

### Do I need to expose the cluster to the internet?

The sandbox needs to reach the Kubernetes API server. The check script in the platform guides also sends requests from the sandbox to `STAGING_URL`. The sandbox needs a route to that endpoint, for example through an ingress. You do not need to expose the other staging services or the mirrord Operator. Limit access to the API server to the egress addresses of the sandbox platform where the platform publishes them.

## See also

- [Test E2B Sandbox Code Against Staging](https://metalbear.com/mirrord/docs/guides/ai-sandboxes/e2b)
- [Test Modal Sandbox Code Against Staging](https://metalbear.com/mirrord/docs/guides/ai-sandboxes/modal)
- [Test Daytona Sandbox Code Against Staging](https://metalbear.com/mirrord/docs/guides/ai-sandboxes/daytona)
- [Using mirrord with Cloud Agents](https://metalbear.com/mirrord/docs/guides/ai-coding-agents/cloud-agents)
- [CI/CD Integration](../use-cases/mirrord-for-ci.md)
- [Filtering Incoming Traffic](../using-mirrord/incoming-traffic/filter-incoming-traffic.md)
- [Queue Splitting](../sharing-the-cluster/queue-splitting.md)
- [DB Branching](../sharing-the-cluster/db-branching.md)
- [Security](../managing-mirrord/security.md)
