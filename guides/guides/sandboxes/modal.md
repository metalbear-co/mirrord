---
title: Test Modal Sandbox Code Against Staging
description: Run the code that an AI agent writes in a Modal sandbox against the real services in your shared staging cluster with mirrord.
draft: false
toc: true
tags: ["enterprise"]
---

# Test Modal Sandbox Code Against Staging

Modal gives AI agents an isolated sandbox to run the code they write. The sandbox holds whatever you put in it: the repo, its dependencies, its unit tests. Putting the whole architecture in there too isn't practical, so the sandbox doesn't have the APIs, queues, and databases the code talks to. The agent can check that the code builds and that unit tests pass, but not that the change works against the rest of the system.

mirrord runs the code in the sandbox as if it were a pod of a service in your shared staging cluster. That service is called the target. Its outgoing traffic reaches the real services through the cluster, and requests to the target that carry the agent's own session key are routed to the sandbox. The agent can then test its change end to end, while other developers and agents keep using staging as usual.

![Without mirrord, agents in sandboxes take turns deploying to staging or collide. With mirrord, they all test against staging at the same time.](../.gitbook/assets/ai-sandbox-why.svg)

This guide keeps it simple: you work from your own machine and create one Modal sandbox. A Python script creates the sandbox, starts a service under mirrord, sends one request through staging, checks the answer, and stops mirrord. In production, whatever starts your agents creates the sandboxes and runs the same steps for each one.

## How it works

The Python script creates a Modal sandbox from an image that contains mirrord. The sandbox gets a kubeconfig and a CI API key as environment variables. mirrord starts the service in the sandbox and connects it to the target in the staging cluster, through the mirrord Operator. The target continues to serve all requests, except the requests whose `baggage` header carries the session key of the agent. mirrord sends those requests to the service in the sandbox.

![How mirrord connects a Modal sandbox to the staging cluster](../.gitbook/assets/ai-sandbox-flow-modal.svg)

{% hint style="info" %}
This guide targets a service in Kubernetes. mirrord can also target Amazon ECS tasks. See [Beyond Kubernetes](https://metalbear.com/mirrord/docs/using-mirrord/beyond-kubernetes).
{% endhint %}

## What you need

- A Modal account, and the Modal Python SDK on your machine.
- A Kubernetes cluster that runs your staging services, with the mirrord Operator installed on the Enterprise plan or the 7-day trial. The sandbox needs a CI API key, and only the Enterprise plan has CI API keys. The trial includes the Enterprise features, so you can follow this guide during the trial. To install the Operator, see [Install the Operator](https://metalbear.com/mirrord/docs/getting-started/quick-start/install-the-operator).
- `kubectl` access to the cluster as a cluster admin, to make the agent identity.
- A Kubernetes API server that the sandbox can reach from the internet. Modal must also let the sandbox open outbound connections to it.
- A staging service with an HTTP endpoint that the sandbox can reach, for example through an ingress. The ingress must forward the [OpenTelemetry `baggage`](https://opentelemetry.io/docs/concepts/signals/baggage/) header to the service.

## Give the sandbox access to staging

The sandbox uses its own Kubernetes identity and a CI API key. Sessions with a CI API key are machine sessions, and they do not take up seats. Do these steps on your machine, with your admin access to the cluster.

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

   The command prints the key. On your machine, set it as an environment variable with `export MIRRORD_CI_API_KEY=<key>`. The Python script reads it from there and passes it into the sandbox. Keep it out of your repository and your logs.

## Prepare the files for the sandbox

The Python script puts two files in the sandbox: a `mirrord up` file and a shell script that runs the check. Save both in one directory on your machine.

### The mirrord configuration

Save this file as `mirrord-up.yaml`. Change the service name and the target to your staging service.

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

Save this file as `check.sh`. It runs in the sandbox, and it takes the command that starts the service as its arguments. The check passes when a request with the session key gets the answer of the service in the sandbox, and a request without the key gets the answer of staging.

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

## Run the check in a Modal sandbox

The script reads these environment variables on your machine:

- `SANDBOX_KUBECONFIG`: the path on your machine of the kubeconfig that you built in step 3 of [Give the sandbox access to staging](#give-the-sandbox-access-to-staging), for example `sandbox.kubeconfig` if you run the script from the directory where step 3 wrote it.
- `MIRRORD_CI_API_KEY`: the CI API key from the same section.
- `STAGING_URL`: the staging URL to send the request to, for example `https://orders.staging.example.com/health`.

You set `MIRRORD_CI_API_KEY` in step 4. Set the other two the same way, for example:

```bash
export SANDBOX_KUBECONFIG=sandbox.kubeconfig
export STAGING_URL=https://orders.staging.example.com/health
```

The script also has these constants. Change them to match your service:

- `APP_REPO`: the repository of the service. In an agent sandbox, the code is usually there already. Then remove the `git clone` step.
- `APP_CMD`: the command that starts the service, for example `python3 app.py`.
- `APP_PORT`: the port that the service listens on. It must be the port of the target container.
- `EXPECTED`: a text that only the answer of the changed code contains, for example `"version": "sandbox"`. The answer of staging must not contain it.

1. Install the SDK with `pip install modal`, and run `modal setup`.
2. Save this script as `run_modal.py` in the directory with `mirrord-up.yaml` and `check.sh`.
3. Run `python3 run_modal.py`.

```python
import base64
import os
import uuid

import modal

APP_REPO = "https://github.com/your-org/orders-api.git"
APP_CMD = "python3 app.py"
APP_PORT = "8080"
EXPECTED = '"version": "sandbox"'
KEY = f"agent-{uuid.uuid4().hex}"

image = (
    modal.Image.debian_slim()
    .apt_install("curl", "ca-certificates", "git")
    .run_commands(
        "curl -fsSL https://raw.githubusercontent.com/metalbear-co/mirrord/main/scripts/install.sh"
        " | MIRRORD_INSTALL_DIR=/usr/local/bin bash"
    )
)

with open(os.environ["SANDBOX_KUBECONFIG"], "rb") as f:
    kubeconfig_b64 = base64.b64encode(f.read()).decode()

# For a long-lived setup, create a named secret and use modal.Secret.from_name.
secret = modal.Secret.from_dict({
    "KUBECONFIG_B64": kubeconfig_b64,
    "MIRRORD_CI_API_KEY": os.environ["MIRRORD_CI_API_KEY"],
})

app = modal.App.lookup("mirrord-sandbox", create_if_missing=True)
sandbox = modal.Sandbox.create(
    app=app,
    image=image,
    secrets=[secret],
    env={
        "AGENT_KEY": KEY,
        "APP_PORT": APP_PORT,
        "STAGING_URL": os.environ["STAGING_URL"],
        "EXPECTED": EXPECTED,
    },
    timeout=900,
    # Under the gVisor runtime, a Python service stops with a segmentation fault.
    runtime="vm",
)
try:
    for name in ("mirrord-up.yaml", "check.sh"):
        with open(name) as f:
            sandbox.filesystem.write_text(f.read(), f"/tmp/{name}")
    process = sandbox.exec(
        "bash", "-c",
        f"git clone --depth 1 {APP_REPO} /tmp/app"
        f" && cd /tmp/app && bash /tmp/check.sh {APP_CMD}",
        timeout=600,
    )
    print(process.stdout.read())
    print(process.stderr.read())
    process.wait()
    if process.returncode != 0:
        raise SystemExit(f"check.sh failed with exit code {process.returncode}")
finally:
    sandbox.terminate()
```

## Modal behavior and limits

Create the sandbox with `runtime="vm"`. With `runtime="vm"`, `Sandbox.create` runs the sandbox in a VM with its own Linux kernel, and the mirrord layer works as on other Linux VMs. `Image.debian_slim` is a Debian image, so it has glibc ([Images](https://modal.com/docs/guide/images)).

- **Network:** `Sandbox.create` does not block the network by default (`block_network=False`). If you set `outbound_cidr_allowlist`, include the CIDR of the Kubernetes API server and of `STAGING_URL` ([modal.Sandbox](https://modal.com/docs/reference/modal.Sandbox)).
- **Egress addresses:** Modal gives fixed egress addresses with a Proxy on the Team and Enterprise plans ([Proxy IPs](https://modal.com/docs/guide/proxy-ips)).
- **Secrets:** Modal gives the keys of a secret to the sandbox as environment variables ([Secrets](https://modal.com/docs/guide/secrets)).

{% hint style="warning" %}
Modal runs containers in an isolated sandbox with "primitives like gVisor or microVMs" ([Security](https://modal.com/docs/guide/security)), and Modal uses gVisor as its container runtime ([Modal and gVisor](https://modal.com/blog/modal-gvisor-maintainer)). gVisor implements the Linux system calls in user space, and some calls have only partial support ([gVisor compatibility](https://gvisor.dev/docs/user_guide/compatibility/linux/amd64/)). Under the gVisor runtime (`runtime="gvisor"`), the mirrord layer has these limits:

- A Python service stops with a segmentation fault (`SIGSEGV`) when it imports the `socket` module, also with all mirrord features off.
- The sandbox has no IPv6 loopback address. The service must listen on an IPv4 address, such as `0.0.0.0`, not on `::`.
- With the default `fs` mode, `busybox httpd` stops with `memory allocation of ... bytes failed` when it answers a request. Set `feature.fs` to `local` if your service stops with this error.

A service that is not written in Python, such as `busybox httpd`, listens on `0.0.0.0`, and runs with `feature.fs` set to `local`, gets the stolen requests.
{% endhint %}

For the limits on all platforms, see [Behavior and limits](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/sandboxes#behavior-and-limits).

## Troubleshooting

| Problem | Cause and fix |
|---|---|
| The service stops with a segmentation fault. | The sandbox uses the gVisor runtime, and the service is written in Python. Create the sandbox with `runtime="vm"`. |
| `Cannot assign requested address (os error 99)` in the answer. | The sandbox uses the gVisor runtime, which has no IPv6 loopback address, and the service listens on `::`. Create the sandbox with `runtime="vm"`, or make the service listen on `0.0.0.0`. |

For the problems on all platforms, see [Troubleshooting](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/sandboxes#troubleshooting). The check script writes the output of `mirrord up` and the service to `/tmp/mirrord-up.log`.

## FAQ

### Can I use mirrord in a Modal sandbox?

Yes. Create the sandbox with `runtime="vm"`, and make sure it can reach the Kubernetes API server of your cluster. See [What you need](#what-you-need).

### Does mirrord work in a gVisor sandbox?

gVisor implements the Linux system calls in user space. Under gVisor, a Python service stops with a segmentation fault, and the service must listen on IPv4. On Modal, use `runtime="vm"`.

For more questions, see [FAQ](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/sandboxes#faq).

## See also

- [Run AI Sandbox Code Against Staging](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/sandboxes)
- [Test E2B Sandbox Code Against Staging](e2b.md)
- [Test Daytona Sandbox Code Against Staging](daytona.md)
- [Using mirrord with Cloud Agents](../ai-agents/cloud-agents.md)
- [CI/CD Integration](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci)
