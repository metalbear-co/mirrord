---
title: Test Daytona Sandbox Code Against Staging
description: Run the code that an AI agent writes in a Daytona sandbox against the real services in your shared staging cluster with mirrord.
draft: false
toc: true
tags: ["enterprise"]
---

# Test Daytona Sandbox Code Against Staging

Many AI agents run their code in a Daytona sandbox. The sandbox isolates the code from your machines and your cluster. It does not give the code the services, queues, and databases of your real environment. The agent then can only check that the code compiles and that the unit tests pass.

mirrord adds that connection. The Daytona sandbox runs the code, and mirrord in the sandbox connects the code to a target in your staging cluster. The agent can then test a change against the real APIs, queues, and databases. The process steals only the requests that carry its own header, so other developers and agents continue to use staging.

This page shows a Python script that creates a Daytona sandbox, starts a service under mirrord, sends one request through staging, checks the answer, and stops mirrord.

## How it works

The script creates a Daytona sandbox from an image that contains mirrord, and gives the sandbox a kubeconfig and a CI API key. mirrord starts the service in the sandbox and connects to the mirrord Operator in the staging cluster. The staging target continues to serve all requests, except the requests whose header carries the session key of the agent. mirrord sends those requests to the service in the sandbox. For the full flow, see [How it works](./sandboxes.md#how-it-works).

![How mirrord connects a Daytona sandbox to the staging cluster](../.gitbook/assets/ai-sandbox-flow-daytona.svg)

## What you need

- The setup in [Run AI Sandbox Code Against Staging](./sandboxes.md): the mirrord Operator on the Enterprise plan or the 7-day trial, a CI API key, an agent identity with its RBAC, a kubeconfig without an auth plugin, a Kubernetes API server and a staging endpoint that the sandbox can reach, and the files `mirrord-up.yaml` and `check.sh`. Sessions with a CI API key are machine sessions and do not take up seats.
- A Daytona organization with network access to your cluster. See [Daytona behavior and limits](#daytona-behavior-and-limits).
- A Daytona API key.
- The Daytona Python SDK on the machine that runs the script.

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

For the limits on all platforms, see [Behavior and limits](./sandboxes.md#behavior-and-limits).

## Run the check in a Daytona sandbox

The script reads `SANDBOX_KUBECONFIG`, `MIRRORD_CI_API_KEY`, and `STAGING_URL` from your environment. Change its constants to match your service. See [The values for the Python scripts](./sandboxes.md#the-values-for-the-python-scripts).

1. Install the SDK with `pip install "daytona[v0-sdk]>=2,<3"`, and set `DAYTONA_API_KEY`. The script uses the `v0` API of version 2 of the SDK, which needs the `v0-sdk` extra.
2. Save `mirrord-up.yaml` and `check.sh` from [Prepare the files for the sandbox](./sandboxes.md#prepare-the-files-for-the-sandbox) in one directory.
3. Save this script as `run_daytona.py` in the same directory.
4. Run `python3 run_daytona.py`.

```python
import base64
import os
import uuid

from daytona import Daytona
from daytona.v0 import CreateSandboxFromImageParams, Image

MIRRORD_VERSION = "3.288.0"
APP_REPO = "https://github.com/your-org/orders-api.git"
APP_CMD = "python3 app.py"
APP_PORT = "8080"
EXPECTED = '"version": "sandbox"'
KEY = f"agent-{uuid.uuid4().hex}"

image = Image.debian_slim("3.12").run_commands(
    "apt-get update && apt-get install -y --no-install-recommends curl ca-certificates git"
    " && rm -rf /var/lib/apt/lists/*",
    "curl -fsSL https://raw.githubusercontent.com/metalbear-co/mirrord/main/scripts/install.sh"
    f" | MIRRORD_INSTALL_DIR=/usr/local/bin bash -s -- {MIRRORD_VERSION}",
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

## Troubleshooting

| Problem | Cause and fix |
|---|---|
| mirrord cannot connect to the cluster, with `client error (Connect)`. | The organization is on Tier 1 or Tier 2, which limits outbound access. Move the organization to Tier 3 or higher, or ask Daytona support for network access. |
| `x509: certificate signed by unknown authority`. | A domain allow list intercepts HTTPS. Use `network_allow_list` with a CIDR. |
| `'Daytona' object has no attribute 'create'`, or a message that the method moved to `v0`. | Version 2 of the SDK moved the sandbox API. Use `Daytona().v0` and import from `daytona.v0`, as in the script. |
| `` `MIRRORD_CI_API_KEY` is required `` or the key does not decode. | The variable holds the placeholder of a Daytona secret. Give the real key with `env_vars`. |

For the problems on all platforms, see [Troubleshooting](./sandboxes.md#troubleshooting).

## FAQ

### Can I use mirrord in a Daytona sandbox?

Yes. Install mirrord in the sandbox image, and give the sandbox a kubeconfig and a CI API key. The sandbox must reach the Kubernetes API server of your cluster, so the organization needs full network access.

### Does mirrord work in a Daytona container sandbox?

Yes. A container sandbox runs on a Linux kernel, and the mirrord layer loads in it with no special settings.

For more questions, see [FAQ](./sandboxes.md#faq).

## See also

- [Run AI Sandbox Code Against Staging](./sandboxes.md)
- [Test E2B Sandbox Code Against Staging](./e2b.md)
- [Test Modal Sandbox Code Against Staging](./modal.md)
- [Using mirrord with Cloud Agents](./cloud-agents.md)
- [CI/CD Integration](../use-cases/mirrord-for-ci.md)
