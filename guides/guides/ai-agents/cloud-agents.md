---
title: Using mirrord with Cloud Agents
description: Let cloud agents such as Cursor cloud agents, Codex cloud, Claude Code on the web, and Devin run and test code against your staging cluster with mirrord, without a seat for each session.
draft: false
toc: true
tags: ["enterprise"]
---

# Using mirrord with Cloud Agents

Many coding agents run in the cloud, not on a developer's machine. Examples are Cursor cloud agents, Codex cloud, Claude Code on the web, Devin, and agent pods that your platform team runs. These agents can use mirrord to run and test their changes against your staging cluster, the same way an agent on a laptop does.

A cloud agent needs a different identity from a developer. By default, mirrord authenticates to the Operator with a user certificate that it creates for each machine. A cloud agent usually starts in a new, short-lived environment for each task. Each environment then registers as a new user and takes up a seat.

To prevent this, give your cloud agents a **CI API key**. Sessions that start with a CI API key don't take up seats. They are machine sessions, and they count towards the concurrent machine sessions of your [plan](https://metalbear.com/mirrord/pricing/).

## What you need

- The mirrord Operator in the cluster, on the Enterprise plan. You need the Enterprise plan to create a CI API key.
- mirrord CLI version `3.195.0` or later in the agent environment.
- A Linux or macOS agent environment. Sessions that use a CI API key don't support Windows.
- Network access from the agent environment to the Kubernetes API of your cluster.

## 1. Give the agent environment access to the cluster

The agent environment needs a [kubeconfig](https://kubernetes.io/docs/concepts/configuration/organize-cluster-access-kubeconfig/) that points to your staging cluster. We recommend that you create a Kubernetes [service account](https://kubernetes.io/docs/concepts/security/service-accounts/) for your agents, and do not use the credentials of a developer.

Add the kubeconfig to the environment that the agents start from, for example as a file in the agent image.

### If your cluster is behind Teleport

If you use [Teleport](https://goteleport.com/docs/enroll-resources/kubernetes-access/introduction/) to access your cluster, don't put a kubeconfig in the agent image. Run `tbot`, Teleport's agent for machines, when the agent environment starts. It writes a kubeconfig with short-lived credentials, and mirrord uses that kubeconfig like any other.

You need Operator version `3.206.0` or later. For [DB branching](https://metalbear.com/mirrord/docs/sharing-the-cluster/db-branching) with literal connection values, you need Operator version `3.220.0` or later and mirrord CLI version `3.273.0` or later.

1. Create a Teleport role for your agents. The role must allow the resources of the mirrord Operator and the workloads that the agents target:

   ```yaml
   kind: role
   version: v8
   metadata:
     name: mirrord-agents
   spec:
     allow:
       kubernetes_labels:
         env: staging
       kubernetes_groups: ["mirrord-agents"]
       kubernetes_resources:
         - kind: "*"
           api_group: operator.metalbear.co
           namespace: "*"
           name: "*"
           verbs: ["*"]
         - kind: deployments
           api_group: apps
           namespace: "*"
           name: "*"
           verbs: ["get", "list"]
         - kind: pods
           api_group: ""
           namespace: "*"
           name: "*"
           verbs: ["get", "list"]
   ```

   Set `kubernetes_labels` to a label that your cluster has in Teleport. To see the labels, run `tsh kube ls`.

   Keep `namespace: "*"` in the first rule, because some Operator resources are cluster-wide. Add a rule for each other type of workload that the agents target, for example `rollouts` in the `argoproj.io` API group. For DB branching, add a rule like the first one for the `dbs.mirrord.metalbear.co` API group, and for [mirrord profiles](https://metalbear.com/mirrord/docs/sharing-the-cluster/profiles), for `profiles.mirrord.metalbear.co`.

2. In the cluster, give the group from the Teleport role the `mirrord-operator-ci` ClusterRole, and read access to the same workloads:

   ```sh
   kubectl create clusterrolebinding mirrord-agents --clusterrole=mirrord-operator-ci --group=mirrord-agents
   kubectl create clusterrole mirrord-agents-targets --verb=get,list --resource=deployments.apps,pods
   kubectl create clusterrolebinding mirrord-agents-targets --clusterrole=mirrord-agents-targets --group=mirrord-agents
   ```

3. Create a Teleport bot with the `mirrord-agents` role, and a [join token](https://goteleport.com/docs/reference/deployment/join-methods/) for it. Each new agent environment joins again, so use a join method that works more than once. If the agents run on a platform that Teleport can identify, such as AWS or Kubernetes, use the join method for that platform. If not, use a [static key](https://goteleport.com/docs/reference/machine-workload-identity/bound-keypair/static-keys/), and store the key as a secret.

4. Install `tbot` in the agent environment, and add this configuration as `/etc/tbot.yaml`. Set `join_method` and `token` to the values from step 3:

   ```yaml
   version: v2
   proxy_server: example.teleport.sh:443
   oneshot: true
   onboarding:
     join_method: <join-method>
     token: <token-name>
   storage:
     type: memory
   credential_ttl: 8h
   services:
     - type: kubernetes/v2
       selectors:
         - name: <teleport-kubernetes-cluster>
       destination:
         type: directory
         path: /opt/teleport
   ```

   Set `credential_ttl` to more than the length of your longest agent task. The default is one hour, and the maximum is 24 hours.

5. When the agent environment starts, run `tbot`, and set `KUBECONFIG` for the agent:

   ```sh
   mkdir -p /opt/teleport
   tbot start -c /etc/tbot.yaml
   export KUBECONFIG=/opt/teleport/kubeconfig.yaml
   kubectl get mirrordoperators operator
   ```

   The last command checks the access. The kubeconfig runs `tbot` to get the credentials, so keep `tbot` installed after this step.

   With a static key, Teleport can refuse agents that start within a few seconds of each other, with the error `please try again`. In that case, replace the `tbot start` line with a Bash loop that tries again after a random pause:

   ```sh
   for i in {1..10}; do
     tbot start -c /etc/tbot.yaml && break
     [ "$i" = 10 ] && exit 1
     sleep $((RANDOM % 10 + 1))
   done
   ```

If mirrord or `kubectl` prints a `forbidden` error that contains `Ask your Teleport admin`, the Teleport role does not allow the resource that the error names.

## 2. Create a CI API key

Run this command from a machine that has access to the cluster:

```sh
mirrord ci api-key
```

Set the key as an environment variable named `MIRRORD_CI_API_KEY` in the agent environment. All your agents can use the same key. The key is a credential, so we recommend that you store it as a secret if your agent platform supports secrets.

## 3. Install mirrord and tell the agent when to use it

Install the mirrord CLI in the environment that the agents start from. Then tell the agent when to run its code with mirrord, the same way you do for an agent on a laptop:

- Register the [mirrord MCP server](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/mcp-server), if the agent platform supports MCP servers.
- Install the [mirrord agent skills](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/ai-skills-plugin).
- Generate an `AGENTS.md` file with the [meta-prompt](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/the-meta-prompt).
- Point the agent at [metalbear.com/agents.md](https://metalbear.com/agents.md).

The agent then runs mirrord commands as it needs them. When `MIRRORD_CI_API_KEY` is set, every session that the agent starts uses the key, and you don't have to change the commands. mirrord runs `mirrord exec` as a CI session in the foreground. For the `mirrord ci` commands, see [CI/CD Integration](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci).

## 4. Keep agent sessions apart

Many agent sessions can target the same service at the same time, as long as each session has a different session key. The session key is not the CI API key. It is a name for one mirrord session, for example the ID of the agent task. Set it in the `MIRRORD_KEY` environment variable of the agent environment, or pass it with `--key`.

Then use the session key so that each session gets only its own traffic and data:

- **Incoming traffic:** Use steal mode with an [HTTP filter](https://metalbear.com/mirrord/docs/using-mirrord/incoming-traffic/filter-incoming-traffic) on a header that carries the session key. Without a filter, one agent session takes all the traffic of the target.
- **Queues:** Use [queue splitting](https://metalbear.com/mirrord/docs/sharing-the-cluster/queue-splitting) with a filter on the session key, so that each session gets only its own messages.
- **Databases:** If you don't want all the agents to write to the same database, use [DB branching](https://metalbear.com/mirrord/docs/sharing-the-cluster/db-branching). Each session then writes to its own branch.

Put the filters in a `mirrord.json` file in the repository, and refer to the session key with `{{ key }}`. The header filter is a regular expression, so anchor it at both ends. Without the anchors, the filter for the key `task-1` also matches `task-10`. Use keys that contain only letters, numbers, and dashes. For example:

```json
{
  "feature": {
    "network": {
      "incoming": {
        "mode": "steal",
        "http_filter": {
          "header_filter": "^x-agent-task: {{ key }}$"
        }
      }
    }
  }
}
```

If the agent runs several services together, use [`mirrord up`](https://metalbear.com/mirrord/docs/using-mirrord/multiple-concurrent-sessions) with the same session key, for example `mirrord up --key "$AGENT_TASK_ID"`. mirrord makes the HTTP filter and the queue filter of each service from the key. Give the `--key` flag every time. Without it, `mirrord up` uses the OS username as the key. Agent environments usually all have the same username, so all the agents get the same key and receive each other's traffic and messages.
