---
title: Test E2B Sandbox Code Against Staging
description: Run the code that an AI agent writes in an E2B sandbox against the real services in your shared staging cluster with mirrord.
draft: false
toc: true
tags: ["enterprise"]
---

# Test E2B Sandbox Code Against Staging

E2B gives AI agents an isolated sandbox to run the code they write. With mirrord, that code runs as if it were a pod in your shared staging cluster, so the agent can test its change end to end against the real services while other developers and agents keep using staging.

This page runs the check from [Run AI Sandbox Code Against Staging](./sandboxes.md) in an E2B sandbox. A Python script creates the sandbox, starts a service under mirrord, sends one request through staging, checks the answer, and stops mirrord.

## How it works

The script creates an E2B sandbox from a template that contains mirrord, and gives it a kubeconfig and a CI API key. For the full flow, see [How it works](./sandboxes.md#how-it-works).

![How mirrord connects an E2B sandbox to the staging cluster](../.gitbook/assets/ai-sandbox-flow-e2b.svg)

## What you need

- The setup in [Run AI Sandbox Code Against Staging](./sandboxes.md): the mirrord Operator on the Enterprise plan or the 7-day trial, cluster access for the agents, a CI API key, and the files `mirrord-up.yaml` and `check.sh`.
- An E2B account and an API key, and the E2B Python SDK on the machine that runs the script.

## E2B behavior and limits

- **Network:** Sandboxes have outbound internet access by default. If you limit egress with `network`, allow the IP address of the Kubernetes API server and of `STAGING_URL` ([Internet access](https://docs.e2b.dev/sandbox/internet-access)).
- **Egress addresses:** E2B does not publish fixed egress addresses ([E2B egress IP ranges](https://docs.e2b.dev/faq/egress-ip-ranges)).
- **Secrets:** Give the kubeconfig and the CI API key with `envs` ([Environment variables](https://docs.e2b.dev/sandbox/environment-variables)). These values are visible to all processes in the sandbox. Do not use E2B secrets for them. The environment variable of an E2B secret holds a placeholder, such as `${e2b.secrets.<name>}`, and mirrord needs the real value.

For the limits on all platforms, see [Behavior and limits](./sandboxes.md#behavior-and-limits).

## Run the check in an E2B sandbox

The script reads `SANDBOX_KUBECONFIG`, `MIRRORD_CI_API_KEY`, and `STAGING_URL` from your environment. Change its constants to match your service. See [The values for the Python scripts](./sandboxes.md#the-values-for-the-python-scripts).

1. Install the SDK with `pip install e2b`, and set `E2B_API_KEY`.
2. Save `mirrord-up.yaml` and `check.sh` from [Prepare the files for the sandbox](./sandboxes.md#prepare-the-files-for-the-sandbox) in one directory.
3. Save this script as `run_e2b.py` in the same directory.
4. Run `python3 run_e2b.py`.

```python
import base64
import os
import uuid

from e2b import Sandbox, Template, default_build_logger

MIRRORD_VERSION = "3.288.0"
APP_REPO = "https://github.com/your-org/orders-api.git"
APP_CMD = "python3 app.py"
APP_PORT = "8080"
EXPECTED = '"version": "sandbox"'
KEY = f"agent-{uuid.uuid4().hex}"

INSTALL = (
    "curl -fsSL https://raw.githubusercontent.com/metalbear-co/mirrord/main/scripts/install.sh"
    f" | MIRRORD_INSTALL_DIR=/usr/local/bin bash -s -- {MIRRORD_VERSION}"
)

# The Debian base image has glibc, curl, git, and Python.
template = Template().from_base_image().run_cmd(INSTALL, user="root")
Template.build(template, "mirrord-sandbox", cpu_count=2, memory_mb=2048,
               on_build_logs=default_build_logger())

with open(os.environ["SANDBOX_KUBECONFIG"], "rb") as f:
    kubeconfig_b64 = base64.b64encode(f.read()).decode()

sandbox = Sandbox.create(
    template="mirrord-sandbox",
    timeout=900,
    envs={
        "KUBECONFIG_B64": kubeconfig_b64,
        "MIRRORD_CI_API_KEY": os.environ["MIRRORD_CI_API_KEY"],
        "AGENT_KEY": KEY,
        "APP_PORT": APP_PORT,
        "STAGING_URL": os.environ["STAGING_URL"],
        "EXPECTED": EXPECTED,
    },
)
try:
    for name in ("mirrord-up.yaml", "check.sh"):
        with open(name) as f:
            sandbox.files.write(f"/tmp/{name}", f.read())
    sandbox.commands.run(f"git clone --depth 1 {APP_REPO} /tmp/app", timeout=120)
    # commands.run raises an exception when check.sh exits with an error.
    result = sandbox.commands.run(
        f"cd /tmp/app && bash /tmp/check.sh {APP_CMD}", timeout=600
    )
    print(result.stdout)
finally:
    sandbox.kill()
```

## Troubleshooting

See [Troubleshooting](./sandboxes.md#troubleshooting). On E2B, a key that does not decode usually means the variable holds an E2B secret placeholder, and a timeout to the Kubernetes API usually means the sandbox's `network` setting blocks the API server. See [E2B behavior and limits](#e2b-behavior-and-limits).

## FAQ

### Can I use mirrord in an E2B sandbox?

Yes, as long as the sandbox can reach the Kubernetes API server of your cluster. See [What you need](#what-you-need).

For more questions, see [FAQ](./sandboxes.md#faq).

## See also

- [Run AI Sandbox Code Against Staging](./sandboxes.md)
- [Test Modal Sandbox Code Against Staging](./modal.md)
- [Using mirrord with Cloud Agents](./cloud-agents.md)
- [CI/CD Integration](../use-cases/mirrord-for-ci.md)
