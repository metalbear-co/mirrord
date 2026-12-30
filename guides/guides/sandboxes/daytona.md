---
title: Test Daytona Sandbox Code Against Staging
description: Run the code that an AI agent writes in a Daytona sandbox against the real services in your shared staging cluster with mirrord.
draft: false
toc: true
tags: ["enterprise"]
---

# Test Daytona Sandbox Code Against Staging

Daytona gives AI agents an isolated sandbox to run the code they write. The sandbox holds whatever you put in it: the repo, its dependencies, its unit tests. Putting the whole architecture in there too isn't practical, so the sandbox doesn't have the APIs, queues, and databases the code talks to. The agent can check that the code builds and that unit tests pass, but not that the change works against the rest of the system.

mirrord runs the code in the sandbox as if it were a pod of a service in your shared staging cluster. That service is called the target. Its outgoing traffic reaches the real services through the cluster, and requests to the target that carry the agent's own session key are routed to the sandbox. The agent can then test its change end to end, while other developers and agents keep using staging as usual.

![Without mirrord, agents in sandboxes take turns deploying to staging or collide. With mirrord, they all test against staging at the same time.](../.gitbook/assets/ai-sandbox-why.svg)

This guide keeps it simple: you work from your own machine and create one Daytona sandbox. A Python script creates the sandbox, starts a service under mirrord, sends one request through staging, checks the answer, and stops mirrord. In production, whatever starts your agents creates the sandboxes and runs the same steps for each one.

## How it works

The Python script creates a Daytona sandbox from an image that contains mirrord. The sandbox gets a kubeconfig and a CI API key as environment variables. mirrord starts the service in the sandbox and connects it to the target in the staging cluster, through the mirrord Operator. The target continues to serve all requests, except the requests whose `baggage` header carries the session key of the agent. mirrord sends those requests to the service in the sandbox.

![How mirrord connects a Daytona sandbox to the staging cluster](../.gitbook/assets/ai-sandbox-flow-daytona.svg)

{% hint style="info" %}
This guide targets a service in Kubernetes. mirrord can also target Amazon ECS tasks. See [Beyond Kubernetes](https://metalbear.com/mirrord/docs/using-mirrord/beyond-kubernetes).
{% endhint %}

## What you need

- A Daytona organization with network access to your cluster. See [Daytona behavior and limits](#daytona-behavior-and-limits).
- A Daytona API key, and the Daytona Python SDK on your machine.
- A Kubernetes cluster that runs your staging services, with the mirrord Operator installed on the Enterprise plan or the 7-day trial. The sandbox needs a CI API key, and only the Enterprise plan has CI API keys. The trial includes the Enterprise features, so you can follow this guide during the trial. To install the Operator, see [Install the Operator](https://metalbear.com/mirrord/docs/getting-started/quick-start/install-the-operator).
- `kubectl` access to the cluster as a cluster admin, to make the agent identity.
- A Kubernetes API server that the sandbox can reach from the internet. Daytona must also let the sandbox open outbound connections to it.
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

## Run the check in a Daytona sandbox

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

1. Install the SDK with `pip install "daytona>=2,<3"`, and set `DAYTONA_API_KEY`. The script uses the `v0` API of version 2 of the SDK.
2. Save this script as `run_daytona.py` in the directory with `mirrord-up.yaml` and `check.sh`.
3. Run `python3 run_daytona.py`.

```python
import base64
import os
import uuid

from daytona import Daytona
from daytona.v0 import CreateSandboxFromImageParams, Image

APP_REPO = "https://github.com/your-org/orders-api.git"
APP_CMD = "python3 app.py"
APP_PORT = "8080"
EXPECTED = '"version": "sandbox"'
KEY = f"agent-{uuid.uuid4().hex}"

image = Image.debian_slim("3.12").run_commands(
    "apt-get update && apt-get install -y --no-install-recommends curl ca-certificates git"
    " && rm -rf /var/lib/apt/lists/*",
    "curl -fsSL https://raw.githubusercontent.com/metalbear-co/mirrord/main/scripts/install.sh"
    " | MIRRORD_INSTALL_DIR=/usr/local/bin bash",
)

with open(os.environ["SANDBOX_KUBECONFIG"], "rb") as f:
    kubeconfig_b64 = base64.b64encode(f.read()).decode()

daytona = Daytona().v0
# Daytona builds the image when it creates the sandbox.
sandbox = daytona.create(
    CreateSandboxFromImageParams(
        image=image,
        auto_stop_interval=15,
        env_vars={
            "KUBECONFIG_B64": kubeconfig_b64,
            "MIRRORD_CI_API_KEY": os.environ["MIRRORD_CI_API_KEY"],
            "AGENT_KEY": KEY,
            "APP_PORT": APP_PORT,
            "STAGING_URL": os.environ["STAGING_URL"],
            "EXPECTED": EXPECTED,
        },
    ),
    timeout=0,
    on_snapshot_create_logs=print,
)
try:
    for name in ("mirrord-up.yaml", "check.sh"):
        with open(name, "rb") as f:
            sandbox.fs.upload_file(f.read(), f"/tmp/{name}")
    # The && makes a clone error stop the command, and result shows the error.
    result = sandbox.process.exec(
        f"git clone --depth 1 {APP_REPO} /tmp/app"
        f" && cd /tmp/app && bash /tmp/check.sh {APP_CMD}",
        timeout=600,
    )
    print(result.result)
    if result.exit_code != 0:
        raise SystemExit(f"the check failed with exit code {result.exit_code}")
finally:
    daytona.delete(sandbox)
```

## Daytona behavior and limits

Daytona runs sandboxes as Linux containers by default ([Sandboxes](https://www.daytona.io/docs/en/sandboxes)). A container sandbox runs on a Linux kernel, and the mirrord layer loads in it with no special settings. Daytona builds the image when it creates the sandbox ([Declarative builder](https://www.daytona.io/docs/en/declarative-builder)). `Image.debian_slim` is a Debian image, so it has glibc.

{% hint style="warning" %}
The sandbox must reach the Kubernetes API server and `STAGING_URL`. On Tier 1 and Tier 2, Daytona limits the outbound access of the organization, and sandbox settings, also `network_allow_list`, cannot change that limit ([Network limits](https://www.daytona.io/docs/en/network-limits)). To get full network access, move the organization to Tier 3 or higher ([Limits](https://www.daytona.io/docs/en/limits)), or ask Daytona support to give network access to the organization.
{% endhint %}

- **Network:** On Tier 3 and Tier 4, and after Daytona support gives network access, the sandbox has full internet access by default.
- **Egress limits:** To limit egress, use `network_allow_list` with the CIDRs of the Kubernetes API server, of `STAGING_URL`, and of the Git host of `APP_REPO`. Do not use `domain_allow_list`. With a domain allow list, Daytona intercepts HTTPS with its own CA, and the CA in the kubeconfig does not trust it.
- **Egress addresses:** Daytona does not publish fixed egress addresses.
- **Secrets:** Give the kubeconfig and the CI API key with `env_vars` ([Python SDK](https://www.daytona.io/docs/en/python-sdk/sync/daytona)). Do not use Daytona `secrets` for them. The environment variable of a Daytona secret holds a placeholder, and Daytona puts the real value only in outbound requests to allowed hosts. mirrord needs the real value in the sandbox.
- **Stop:** Set `auto_stop_interval` in minutes. Daytona then stops the sandbox if the script stops before it deletes the sandbox.

For the limits on all platforms, see [Behavior and limits](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/sandboxes#behavior-and-limits).

## Troubleshooting

| Problem | Cause and fix |
|---|---|
| mirrord cannot connect to the cluster, with `client error (Connect)`. | The organization is on Tier 1 or Tier 2, which limits outbound access. Move the organization to Tier 3 or higher, or ask Daytona support for network access. |
| `x509: certificate signed by unknown authority`. | A domain allow list intercepts HTTPS. Use `network_allow_list` with a CIDR. |
| `'Daytona' object has no attribute 'create'`, or a message that the method moved to `v0`. | Version 2 of the SDK moved the sandbox API. Use `Daytona().v0` and import from `daytona.v0`, as in the script. |
| `` `MIRRORD_CI_API_KEY` is required `` or `` `MIRRORD_CI_API_KEY` does not contain a valid mirrord CI API key ``. | The variable holds the placeholder of a Daytona secret. Give the real key with `env_vars`. |

For the problems on all platforms, see [Troubleshooting](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/sandboxes#troubleshooting). The check script writes the output of `mirrord up` and the service to `/tmp/mirrord-up.log`.

## FAQ

### Can I use mirrord in a Daytona sandbox?

Yes. Install mirrord in the sandbox image, and give the sandbox a kubeconfig and a CI API key. The sandbox must reach the Kubernetes API server of your cluster, so the organization needs full network access.

### Does mirrord work in a Daytona container sandbox?

Yes. A container sandbox runs on a Linux kernel, and the mirrord layer loads in it with no special settings.

For more questions, see [FAQ](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/sandboxes#faq).

## See also

- [Run AI Sandbox Code Against Staging](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/sandboxes)
- [Test E2B Sandbox Code Against Staging](e2b.md)
- [Test Modal Sandbox Code Against Staging](modal.md)
- [Using mirrord with Cloud Agents](../ai-agents/cloud-agents.md)
- [CI/CD Integration](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci)
