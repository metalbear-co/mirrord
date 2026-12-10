---
title: Run AI Sandbox Code Against Staging
description: Prepare the setup that all AI sandbox platforms share to run the code that an AI agent writes in a sandbox against the real services in your shared staging cluster with mirrord.
draft: false
toc: true
tags: ["enterprise"]
---

# Run AI Sandbox Code Against Staging

Sandbox platforms such as E2B and Modal give AI agents an isolated sandbox to run the code they write. The sandbox holds whatever you put in it: the repo, its dependencies, its unit tests. Putting the whole architecture in there too isn't practical, so the sandbox doesn't have the APIs, queues, and databases the code talks to. The agent can check that the code builds and that unit tests pass, but not that the change works against the rest of the system.

mirrord runs the code in the sandbox as if it were a pod of a service in your shared staging cluster. That service is called the target. Its outgoing traffic reaches the real services through the cluster, and requests to the target that carry the agent's own session key are routed to the sandbox. The agent can then test its change end to end, while other developers and agents keep using staging as usual.

This page holds the setup that all sandbox platforms share: the cluster access, the mirrord configuration, and a check script that runs in the sandbox, starts the service under mirrord, and confirms that requests with the agent's session key reach the sandbox while other requests still reach staging. Each specific platform page gives a Python script that creates a sandbox, starts a service under mirrord, sends one request through staging, checks the answer, and stops mirrord:

- [Test E2B Sandbox Code Against Staging](./e2b.md)
- [Test Modal Sandbox Code Against Staging](./modal.md)

This guide keeps it simple: you work from your own machine and create one sandbox. In production, whatever starts your agents creates the sandboxes and runs the same steps for each one.

## How it works

A Python script on your machine creates a sandbox from an image that contains mirrord. The sandbox gets a kubeconfig and a CI API key as secrets. mirrord starts the service in the sandbox and connects it to the target in the staging cluster, through the mirrord Operator. The target continues to serve all requests, except the requests whose `baggage` header carries the session key of the agent. mirrord sends those requests to the service in the sandbox.

![How mirrord connects a sandbox to the staging cluster](../.gitbook/assets/ai-sandbox-flow.svg)

{% hint style="info" %}
This guide targets a service in Kubernetes. mirrord can also target Amazon ECS tasks. See [Beyond Kubernetes](../using-mirrord/beyond-kubernetes/README.md).
{% endhint %}

The check script runs `mirrord up` in the background, so one shell script can start the service, send the request, and stop the session.

## What you need

- An account and an API key for the sandbox platform, and the Python SDK of that platform on your machine. Each platform page ([E2B](./e2b.md), [Modal](./modal.md)) gives a short Python script that creates the sandbox and runs the check.
- A Kubernetes cluster that runs your staging services, with the mirrord Operator installed on the Enterprise plan or the 7-day trial. The sandboxes need a CI API key, and only the Enterprise plan has CI API keys. The trial includes the Enterprise features, so you can follow this guide during the trial. To install the Operator, see [Install the Operator](../getting-started/install-the-operator.md).
- `kubectl` access to the cluster as a cluster admin, to make the agent identity.
- A Kubernetes API server that the sandbox can reach from the internet. The sandbox platform must also let the sandbox open outbound connections to it.
- A staging service with an HTTP endpoint that the sandbox can reach, for example through an ingress. The ingress must forward the [OpenTelemetry `baggage`](https://opentelemetry.io/docs/concepts/signals/baggage/) header to the service.

## Give the sandboxes access to staging

The sandboxes use their own Kubernetes identity and a CI API key. Sessions with a CI API key are machine sessions, and they do not take up seats. Do these steps on your machine, with your admin access to the cluster.

The identity only gets access to the services that agents work on, the targets. The examples use one target: the deployment `orders-api` in the namespace `staging`. Replace it with your own service, or add a rule for each service your agents change.

1. Make a Kubernetes service account for the agents, and a token for it. Save this as `mirrord-agent.yaml`, and apply it with `kubectl apply -f mirrord-agent.yaml`:

   ```yaml
   apiVersion: v1
   kind: ServiceAccount
   metadata:
     name: mirrord-agent
     namespace: staging
   ---
   apiVersion: v1
   kind: Secret
   metadata:
     name: mirrord-agent-token
     namespace: staging
     annotations:
       kubernetes.io/service-account.name: mirrord-agent
   type: kubernetes.io/service-account-token
   ```

2. Let the service account use the Operator, and target the deployment. The `mirrord-operator-ci` ClusterRole comes with the Operator. It gives access to the Operator API for machine sessions. The Role gives `get` on the target deployment and `list` on its pods, which mirrord needs to find the target. Save this as `mirrord-agent-rbac.yaml`, and apply it with `kubectl apply -f mirrord-agent-rbac.yaml`:

   ```yaml
   apiVersion: rbac.authorization.k8s.io/v1
   kind: ClusterRoleBinding
   metadata:
     name: mirrord-agent-operator-ci
   roleRef:
     apiGroup: rbac.authorization.k8s.io
     kind: ClusterRole
     name: mirrord-operator-ci
   subjects:
     - kind: ServiceAccount
       name: mirrord-agent
       namespace: staging
   ---
   apiVersion: rbac.authorization.k8s.io/v1
   kind: Role
   metadata:
     name: mirrord-sandbox-target
     namespace: staging
   rules:
     - apiGroups: ["apps"]
       resources: ["deployments"]
       resourceNames: ["orders-api"]
       verbs: ["get"]
     - apiGroups: [""]
       resources: ["pods"]
       verbs: ["list"]
   ---
   apiVersion: rbac.authorization.k8s.io/v1
   kind: RoleBinding
   metadata:
     name: mirrord-sandbox-target
     namespace: staging
   roleRef:
     apiGroup: rbac.authorization.k8s.io
     kind: Role
     name: mirrord-sandbox-target
   subjects:
     - kind: ServiceAccount
       name: mirrord-agent
       namespace: staging
   ```

3. Build a kubeconfig from the token. Use the public address of the API server, because the sandbox connects from the internet:

   ```bash
   SERVER=$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}')
   CA=$(kubectl -n staging get secret mirrord-agent-token -o jsonpath='{.data.ca\.crt}')
   TOKEN=$(kubectl -n staging get secret mirrord-agent-token -o jsonpath='{.data.token}' | base64 -d)

   cat > sandbox.kubeconfig <<EOF
   apiVersion: v1
   kind: Config
   clusters:
   - name: staging
     cluster:
       server: ${SERVER}
       certificate-authority-data: ${CA}
   users:
   - name: mirrord-agent
     user:
       token: ${TOKEN}
   contexts:
   - name: staging
     context:
       cluster: staging
       user: mirrord-agent
   current-context: staging
   EOF
   ```

   The kubeconfig uses a token and no auth plugin. A sandbox image usually does not contain plugins such as `gke-gcloud-auth-plugin` or `aws`.

4. Make a CI API key. Run the command in a terminal:

   ```bash
   mirrord ci api-key
   ```

   The command prints the key. On your machine, set it as an environment variable with `export MIRRORD_CI_API_KEY=<key>`. The platform's Python script reads it from there and passes it into the sandbox. Keep it out of your repository and your logs.

## Prepare the files for the sandbox

All platform scripts put the same two files in the sandbox: a `mirrord up` file and a shell script that runs the check.

### The mirrord configuration

Save this file as `mirrord-up.yaml` next to the Python script. Change the service name and the target to your staging service.

```yaml
common:
  operator: true
services:
  orders-api:
    target:
      path: deployment/orders-api
      namespace: staging
    run:
      command: ["/bin/sh", "-c", "exec $APP_CMD"]
```

- By default, mirrord steals only the requests whose [OpenTelemetry `baggage`](https://opentelemetry.io/docs/concepts/signals/baggage/) header has `mirrord-session=<key>`, where `<key>` is the session key that the script gives with `--key`. The Python script makes a new key for each run. If you make your own keys, use only letters, numbers, and dashes.
- The `run` command in the file starts whatever command the `APP_CMD` environment variable holds, so the same file works for any service. The check script sets `APP_CMD` to the command that starts the service. The command runs in the directory that the script starts `mirrord up` from.

### The check script

Save this file as `check.sh` next to the Python script. It runs in the sandbox, and it takes the command that starts the service as its arguments. The check passes when a request with the session key gets the answer of the service in the sandbox, and a request without the key gets the answer of staging.

{% hint style="info" %}
The steal starts some seconds after the service listens, so the script sends requests with the key until the service in the sandbox answers.
{% endhint %}

```bash
#!/bin/bash
# Runs in the sandbox: bash /tmp/check.sh <command that starts the service>
# Needs KUBECONFIG_B64, MIRRORD_CI_API_KEY, AGENT_KEY, APP_PORT, STAGING_URL, and EXPECTED.
set -euo pipefail

# Without a terminal, the default progress mode prints nothing.
export MIRRORD_PROGRESS_MODE=simple
export APP_CMD="$*"

mkdir -p "$HOME/.kube"
echo "$KUBECONFIG_B64" | base64 -d > "$HOME/.kube/config"
chmod 600 "$HOME/.kube/config"

# mirrord up runs in the background and writes its output and the output of the service to a log.
nohup mirrord up -f /tmp/mirrord-up.yaml --key "$AGENT_KEY" --no-ui > /tmp/mirrord-up.log 2>&1 &
UP_PID=$!
trap 'kill "$UP_PID" 2>/dev/null || true; wait "$UP_PID" 2>/dev/null || true' EXIT

# Wait until the service listens on its port.
for i in $(seq 1 60); do
  if (exec 3<>"/dev/tcp/127.0.0.1/$APP_PORT") 2>/dev/null; then break; fi
  if ! kill -0 "$UP_PID" 2>/dev/null; then cat /tmp/mirrord-up.log >&2; exit 1; fi
  if [ "$i" -eq 60 ]; then echo "The service did not start." >&2; cat /tmp/mirrord-up.log >&2; exit 1; fi
  sleep 2
done

# The steal starts some seconds after the service listens.
for i in $(seq 1 30); do
  answer=$(curl -s --connect-timeout 5 --max-time 10 \
    -H "baggage: mirrord-session=$AGENT_KEY" "$STAGING_URL" || true)
  if [[ "$answer" == *"$EXPECTED"* ]]; then break; fi
  if [ "$i" -eq 30 ]; then
    echo "The answer with the key is not from the sandbox: $answer" >&2; exit 1
  fi
  sleep 2
done
echo "With the key: $answer"

# A request without the key must get a successful answer of staging.
if ! answer=$(curl -sf --connect-timeout 5 --max-time 10 "$STAGING_URL"); then
  echo "Staging did not send a successful answer to the request without the key." >&2; exit 1
fi
echo "Without the key: $answer"
if [[ "$answer" == *"$EXPECTED"* ]]; then
  echo "A request without the key got the answer of the sandbox." >&2; exit 1
fi
echo "The sandbox got the request with the key, and staging got the request without it."
```

### The values for the Python scripts

Each Python script reads these environment variables on your machine:

- `SANDBOX_KUBECONFIG`: the path on your machine of the kubeconfig that you built in step 3 of [Give the sandboxes access to staging](#give-the-sandboxes-access-to-staging), for example `sandbox.kubeconfig` if you run the Python script from the directory where step 3 wrote it.
- `MIRRORD_CI_API_KEY`: the CI API key from the same section.
- `STAGING_URL`: the staging URL to send the request to, for example `https://orders.staging.example.com/health`.

You set `MIRRORD_CI_API_KEY` in step 4. Set the other two the same way, for example:

```bash
export SANDBOX_KUBECONFIG=sandbox.kubeconfig
export STAGING_URL=https://orders.staging.example.com/health
```

Each script also has these constants. Change them to match your service:

- `APP_REPO`: the repository of the service. In an agent sandbox, the code is usually there already. Then remove the `git clone` step.
- `APP_CMD`: the command that starts the service, for example `python3 app.py`.
- `APP_PORT`: the port that the service listens on. It must be the port of the target container.
- `EXPECTED`: a text that only the answer of the changed code contains, for example `"version": "sandbox"`. The answer of staging must not contain it.

Then run the script for your platform. See [Test E2B Sandbox Code Against Staging](./e2b.md) or [Test Modal Sandbox Code Against Staging](./modal.md).

## Behavior and limits

These limits apply on all platforms. Each platform page adds the limits of that platform.

- **The platform must allow the layer.** mirrord loads its layer into the service with `LD_PRELOAD`. A sandbox with its own Linux kernel, such as an E2B sandbox or a Modal sandbox with `runtime="vm"`, behaves like a Linux VM. A gVisor sandbox, such as a Modal sandbox with the gVisor runtime, implements the Linux system calls itself, and a Python service does not work there. See [Test Modal Sandbox Code Against Staging](./modal.md).
- **The image needs glibc.** The mirrord Linux binary needs glibc. Images based on Alpine or another musl distribution do not work, also with `gcompat`. Use a Debian or Ubuntu image.
- **mirrord runs on Linux x86_64 and aarch64 only.** The install script stops on other architectures.
- **The sandbox must reach the Kubernetes API server.** mirrord connects to the Operator through the Kubernetes API, so the sandbox needs no other path into the cluster. If your API server accepts only some source addresses, add the egress addresses of the sandbox platform.
- **Each sandbox needs its own session key.** Sandboxes with different keys can target the same service at the same time. Sandboxes with the same key get each other's requests.
- **The session ends with mirrord.** The session ends when the check script stops `mirrord up`, or when the platform stops the sandbox. Set the sandbox timeout longer than the tests.
- **Nothing from the sandbox is deployed.** The staging target continues to serve all requests without the session key.
- **Queues and databases are shared.** The service in the sandbox uses the same staging queues and databases as everyone else. That is fine when the change only serves HTTP requests and reads data. If the service consumes a queue, it competes with the staging service for the messages: use [queue splitting](../sharing-the-cluster/queue-splitting.md) so the sandbox gets only its own messages. If the change writes data or changes the schema, use [DB branching](../sharing-the-cluster/db-branching.md) so the sandbox works on its own copy of the database.

## Troubleshooting

These problems can occur on all platforms. Each platform page adds the problems of that platform.

| Problem | Cause and fix |
|---|---|
| mirrord prints nothing, and the command does not end. | The sandbox command has no terminal. Set `MIRRORD_PROGRESS_MODE=simple`. |
| `mirrord: not found`, or the binary does not start, on an Alpine image. | The image uses musl. Use an image with glibc, such as Debian. |
| `` `MIRRORD_CI_API_KEY` is required `` or the key does not decode. | The variable is not set, or it holds a placeholder, such as the value of a platform secret. Give the real key as an environment variable. |
| `... is forbidden: User "system:serviceaccount:..." cannot ...` | The agent identity does not have the permission. Bind it to `mirrord-operator-ci`, and give it `get` on the target deployment and `list` on pods. |
| A timeout when mirrord connects to the Kubernetes API. | The platform or the cluster blocks the connection. Allow the API server in the egress settings of the sandbox, and allow the platform in the authorized networks of the cluster. |
| `executable "gke-gcloud-auth-plugin" not found` or a similar error. | The kubeconfig uses an auth plugin that is not in the image. Use a kubeconfig with a service account token. |
| The staging service, not the sandbox, answers the request. | The steal is not active yet, or the `baggage` header does not carry the key. Send requests again for some seconds, and check the key. Also check that the ingress forwards the header. |

For logs, see [Collecting logs](../troubleshooting/collecting-logs.md). The check script writes the output of `mirrord up` and the service to `/tmp/mirrord-up.log`.

## FAQ

### Does each sandbox take a mirrord seat?

No. Sessions that use a CI API key are machine sessions. They count towards the concurrent machine sessions of your [plan](https://metalbear.com/mirrord/pricing/).

### Can many agents use the same staging service at the same time?

Yes. Give each sandbox a different session key. Each session then steals only the requests with its own key, and the staging service serves all other requests.

### Why run `mirrord up` in the background?

`mirrord up` runs until it stops. In the background, the same script can send requests and run tests while the service runs, and then stop the session.

### Do I need to expose the cluster to the internet?

The sandbox needs to reach the Kubernetes API server. The check script on this page also sends requests from the sandbox to `STAGING_URL`. The sandbox needs a route to that endpoint, for example through an ingress. You do not need to expose the other staging services or the mirrord Operator. Limit access to the API server to the egress addresses of the sandbox platform where the platform publishes them.

## See also

- [Test E2B Sandbox Code Against Staging](./e2b.md)
- [Test Modal Sandbox Code Against Staging](./modal.md)
- [Using mirrord with Cloud Agents](./cloud-agents.md)
- [CI/CD Integration](../use-cases/mirrord-for-ci.md)
- [Filtering Incoming Traffic](../using-mirrord/incoming-traffic/filter-incoming-traffic.md)
- [Queue Splitting](../sharing-the-cluster/queue-splitting.md)
- [DB Branching](../sharing-the-cluster/db-branching.md)
- [Security](../managing-mirrord/security.md)
