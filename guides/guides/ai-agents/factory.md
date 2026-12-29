---
title: Test Factory Droid Changes Against Staging
description: Let Factory Droids run the code they change against the real services in your shared staging Kubernetes cluster with mirrord, on a laptop, in Factory cloud computers, and in CI.
draft: false
toc: true
tags: ["enterprise"]
---

# Test Factory Droid Changes Against Staging

[Factory](https://factory.ai) Droids write code changes on a developer laptop, in Factory cloud computers, and in CI with `droid exec`. To check a change to a microservice, a Droid needs the services, queues, and databases that the service talks to. Without them, the Droid can only check that the code compiles and that the unit tests pass.

mirrord gives the Droid that connection. The Droid runs the changed service on its own machine, and mirrord connects the process to a target in your staging cluster. The Droid then sends real requests, reads the real results, and fixes what breaks. Nothing is deployed. Each Droid session steals only the requests that carry its own session key in the `baggage` header, so other developers and agents continue to use staging.

A common alternative is a personal environment for each Droid session: a copy of the services, queues, and databases in a namespace, a separate cluster, or Docker Compose on the Droid machine. Each copy costs money and takes time to start, and it is not the same as staging. It often has old versions of the other services, test data, and mocks in place of the services that do not fit. With mirrord, all Droid sessions share one staging environment. Each session runs only the changed service, and it uses the real versions of all other services and data.

## How it works

The Droid reads the instructions in `AGENTS.md`, picks a session key, and starts the service with `mirrord up`. mirrord connects to the mirrord Operator in the staging cluster, and the Operator starts a session on the staging target. The target continues to serve all requests, except the requests whose `baggage` header holds `mirrord-session=` with the key of the Droid session. mirrord sends those requests to the service that the Droid runs.

![How a Factory Droid runs a change against staging with mirrord](../.gitbook/assets/factory-droid-flow.svg)

{% hint style="info" %}
This guide targets a service in Kubernetes. mirrord can also target Amazon ECS tasks. See [Beyond Kubernetes](https://metalbear.com/mirrord/docs/using-mirrord/beyond-kubernetes).
{% endhint %}

## Prerequisites

- The mirrord Operator in the staging cluster. The Operator lets many Droid sessions use the same target at the same time, each with its own session key. It also controls access with Kubernetes RBAC, and it gives queue splitting, DB branching, and CI API keys for machine sessions.
- A staging service with an HTTP endpoint that the Droid can reach, for example through an ingress. The ingress must forward the [OpenTelemetry `baggage`](https://opentelemetry.io/docs/concepts/signals/baggage/) header to the service. If the requests come through other services, those services must [propagate the header](https://metalbear.com/mirrord/docs/sharing-the-cluster/header-propagation).
- The source code of the service in the repository that the Droid works on.
- A Linux or macOS machine with glibc for the Droid. The mirrord Linux binary does not work on Alpine or other musl images.

For Factory cloud computers and CI, you also need the Enterprise plan or the 7-day trial. These Droids use a CI API key, and only the Enterprise plan has CI API keys. The trial includes the Enterprise features, so you can follow this guide during the trial. To install the Operator, see [Install the Operator](https://metalbear.com/mirrord/docs/getting-started/quick-start/install-the-operator). You also need `kubectl` access to the cluster as a cluster admin, to make the identity in [Give cloud and CI Droids access to staging](#give-cloud-and-ci-droids-access-to-staging). The Droid machines need network access to the Kubernetes API server of the staging cluster.

## Add the mirrord files to the repository

Save this file as `mirrord-up.yaml` at the root of the repository. Change the context, the target, and the command to match your service.

```yaml
common:
  operator: true
  context: staging
services:
  orders-api:
    target:
      path: deployment/orders-api
      namespace: staging
    run:
      command: ["python3", "app.py"]
```

- `context` is the name of the staging context in the kubeconfig. It keeps the session on staging after a context switch.
- With no `http_filter`, mirrord steals the requests whose `baggage` header has `mirrord-session=<key>`, where `<key>` is the value of `--key`. Each session steals only the requests with its own key. Without `--key`, `mirrord up` uses the OS username, so all Droids on the same machine image get the same key.

Then add this section to `AGENTS.md` at the root of the repository. Droids read `AGENTS.md` from the current directory up to the git root, and also accept `CLAUDE.md` ([AGENTS.md](https://docs.factory.com/docs/harness/agents-md)).

{% hint style="warning" %}
If the tests change or delete data that other people need, give each session its own copy of the database with [DB branching](https://metalbear.com/mirrord/docs/sharing-the-cluster/db-branching). Tests that only add and read their own data can use the shared database.
{% endhint %}

```markdown
## Test changes against staging with mirrord

ALWAYS test a change to orders-api against staging with mirrord before you report it as done.

1. If `KUBECONFIG_B64` is set and `~/.kube/config` does not exist, decode it:
   `mkdir -p ~/.kube && echo "$KUBECONFIG_B64" | base64 -d > ~/.kube/config.tmp && chmod 600 ~/.kube/config.tmp && mv ~/.kube/config.tmp ~/.kube/config`
2. Use `$MIRRORD_KEY` as the session key. If it is not set, make a key with `echo droid-$(openssl rand -hex 4)`,
   and start each later command with `export MIRRORD_KEY=<that key>;`. Each command runs in a new shell.
   Use only letters, numbers, and dashes in the key.
3. Start the service in the background, and save its process ID:
   `MIRRORD_PROGRESS_MODE=simple mirrord up --no-ui --key "$MIRRORD_KEY" > "/tmp/mirrord-up-$MIRRORD_KEY.log" 2>&1 & echo $! > "/tmp/mirrord-up-$MIRRORD_KEY.pid"`
4. Wait until the service listens on port 8080. Read `/tmp/mirrord-up-$MIRRORD_KEY.log` if it does not start.
5. Test the change with requests to https://orders.staging.example.com that carry the header `baggage: mirrord-session=$MIRRORD_KEY`.
   Read the answers and the service logs, and fix the code until the result is correct.
6. Stop the session: `kill -INT "$(cat "/tmp/mirrord-up-$MIRRORD_KEY.pid")"`. Do not leave it running.

- Every request you send must carry your `baggage` header. Requests without it go to the deployed service.
- NEVER target a production cluster.
- NEVER use `--mode replace`. It sends the traffic of all users to your process.
- After two failures to start mirrord, stop and report the error. Do not retry in a loop.
```

The Droid runs each command in a new shell. A background process stays alive across commands, but shell variables and job numbers such as `%1` do not.

`MIRRORD_PROGRESS_MODE=simple` makes mirrord print its progress as plain lines. Without a terminal, the default progress mode prints nothing. `--no-ui` stops `mirrord up` from starting the `mirrord ui` daemon, which stays alive after the session ends.

## Run a Droid on a developer laptop

A Droid on a laptop uses the kubeconfig and the mirrord license of the developer.

1. Install the mirrord CLI. See [Install mirrord](https://metalbear.com/mirrord/docs/getting-started/quick-start/install-mirrord).
2. Install the Droid CLI with `curl -fsSL https://app.factory.ai/cli | sh`. The binary goes to `~/.local/bin`.
3. Start `droid` in the repository and give it a task.

A prompt to start with: "Add a `currency` field to the `/orders` response, and test it against staging with mirrord as AGENTS.md says."

## Give cloud and CI Droids access to staging

Droids in Factory cloud computers and in CI use their own Kubernetes identity and a CI API key. Sessions with a CI API key are machine sessions, and they do not take up seats. Do these steps on your machine, with cluster admin access. The examples use the namespace `staging` and the deployment `orders-api`.

1. Make a service account for the Droids, and a token for it:

   ```yaml
   apiVersion: v1
   kind: ServiceAccount
   metadata:
     name: droid
     namespace: staging
   ---
   apiVersion: v1
   kind: Secret
   metadata:
     name: droid-token
     namespace: staging
     annotations:
       kubernetes.io/service-account.name: droid
   type: kubernetes.io/service-account-token
   ```

2. Let the service account use the Operator, and target the deployment. The `mirrord-operator-ci` ClusterRole comes with the Operator. It gives access to the Operator API for machine sessions. The Role gives `get` on the target deployment and `list` on its pods, which mirrord needs to find the target:

   ```yaml
   apiVersion: rbac.authorization.k8s.io/v1
   kind: ClusterRoleBinding
   metadata:
     name: droid-mirrord-operator-ci
   roleRef:
     apiGroup: rbac.authorization.k8s.io
     kind: ClusterRole
     name: mirrord-operator-ci
   subjects:
     - kind: ServiceAccount
       name: droid
       namespace: staging
   ---
   apiVersion: rbac.authorization.k8s.io/v1
   kind: Role
   metadata:
     name: droid-mirrord-target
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
     name: droid-mirrord-target
     namespace: staging
   roleRef:
     apiGroup: rbac.authorization.k8s.io
     kind: Role
     name: droid-mirrord-target
   subjects:
     - kind: ServiceAccount
       name: droid
       namespace: staging
   ```

   Apply both files with `kubectl apply -f`.

3. Build a kubeconfig from the token, with a context named `staging` to match `mirrord-up.yaml`. Use the public address of the API server, because the Droid machines connect from the internet:

   ```bash
   SERVER=$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}')
   CA=$(kubectl -n staging get secret droid-token -o jsonpath='{.data.ca\.crt}')
   TOKEN=$(kubectl -n staging get secret droid-token -o jsonpath='{.data.token}' | base64 -d)

   cat > droid-staging.kubeconfig <<EOF
   apiVersion: v1
   kind: Config
   clusters:
   - name: staging
     cluster:
       server: ${SERVER}
       certificate-authority-data: ${CA}
   users:
   - name: droid
     user:
       token: ${TOKEN}
   contexts:
   - name: staging
     context:
       cluster: staging
       user: droid
   current-context: staging
   EOF
   ```

   The kubeconfig uses a token and no auth plugin, such as `gke-gcloud-auth-plugin`, so it works on a Factory machine and a CI runner with no cloud CLI.

4. Make a CI API key. Run the command in a terminal:

   ```bash
   mirrord ci api-key
   ```

   Keep the key. You add it as a secret in the next sections.

## Run Droids in Factory cloud computers

Factory runs cloud Droids in two types of machines:

- An [Environment](https://docs.factory.com/docs/environments/create) is a build of your repositories and setup scripts. Each session starts a new instance from the last Ready build ([Run Droids](https://docs.factory.com/docs/environments/run-droids)).
- A [Droid Computer](https://docs.factory.com/docs/droid-computers/overview) is one cloud machine that stays. It keeps its files and tools between sessions.

Both get the secrets and the `AGENTS.md` section in the same way. Only the mirrord install is different.

### Factory Environments

{% hint style="warning" %}
Secrets are not available during the Environment build. Do not put the kubeconfig or the CI API key in a setup script.
{% endhint %}

1. In **Settings → Environments**, add this line to the global setup script. It installs mirrord to `~/.local/bin`.

   ```bash
   curl -fsSL https://raw.githubusercontent.com/metalbear-co/mirrord/main/scripts/install.sh | MIRRORD_INSTALL_DIR="$HOME/.local/bin" bash -s -- 3.288.0
   ```

2. On your workstation, encode the kubeconfig from [Give cloud and CI Droids access to staging](#give-cloud-and-ci-droids-access-to-staging) as one base64 line:

   ```bash
   base64 < droid-staging.kubeconfig | tr -d '\n'
   ```

3. In **Settings → Account → Secrets**, add `KUBECONFIG_B64` with that line. Choose **Organization** to share it with all members.
4. Add `MIRRORD_CI_API_KEY` with the CI API key.
5. Start a session on the Environment. Step 1 of the `AGENTS.md` section writes the kubeconfig at session runtime.

Factory gives secrets to sessions as environment variables. A secret value must be one line of at most 10,000 characters ([Secrets](https://docs.factory.com/docs/environments/prerequisites)). The kubeconfig from [Give cloud and CI Droids access to staging](#give-cloud-and-ci-droids-access-to-staging) is about 3.5 KB, and about 4.6 KB after encoding, so it fits. A kubeconfig is larger when it holds other clusters or users. To keep only the current context, make it with `kubectl config view --minify --flatten`. Each Droid session picks its own key, so many sessions can test the same service at the same time.

### Droid Computers

1. Run the install command from step 1 of [Factory Environments](#factory-environments) once in a session. The `factory-user` account has passwordless sudo, so you can also install mirrord to `/usr/local/bin`.
2. Add the `KUBECONFIG_B64` and `MIRRORD_CI_API_KEY` secrets as in steps 2 to 4 of [Factory Environments](#factory-environments).

On both types of machine, the secrets are in the environment of login shells. If a command does not see a secret, run it with `bash -lc`.

## Run headless Droids in CI with `droid exec`

`droid exec "<prompt>"` runs a Droid without a terminal and exits non-zero when the run stops early ([Droid Exec](https://docs.factory.com/docs/droid-exec/overview)). By default it is read-only. `--auto low`, `--auto medium`, and `--auto high` allow more actions.

### Prerequisites

- A paid Factory plan. `droid exec` in CI needs a Factory API key, and API keys need a paid plan.
- A Factory API key from [app.factory.ai/settings/api-keys](https://app.factory.ai/settings/api-keys).
- The Enterprise plan or the 7-day trial for mirrord, and the identity and CI API key from [Give cloud and CI Droids access to staging](#give-cloud-and-ci-droids-access-to-staging).
- A Kubernetes API server that the CI runners can reach.

### GitHub Actions example

Add three repository secrets: `FACTORY_API_KEY`, `STAGING_KUBECONFIG_B64` (the base64 line from step 2 of [Factory Environments](#factory-environments)), and `MIRRORD_CI_API_KEY`. This workflow lets a Droid test each pull request against staging and write a report.

```yaml
name: droid-staging-check
on:
  pull_request:

jobs:
  staging-check:
    # Secrets are not given to pull requests from forks.
    if: github.event.pull_request.head.repo.full_name == github.repository
    runs-on: ubuntu-latest
    permissions:
      contents: read
    env:
      FACTORY_API_KEY: ${{ secrets.FACTORY_API_KEY }}
      KUBECONFIG_B64: ${{ secrets.STAGING_KUBECONFIG_B64 }}
      MIRRORD_CI_API_KEY: ${{ secrets.MIRRORD_CI_API_KEY }}
      MIRRORD_KEY: droid-${{ github.run_id }}-${{ github.run_attempt }}
      MIRRORD_PROGRESS_MODE: simple
    steps:
      - uses: actions/checkout@v4
      - name: Install mirrord and droid
        run: |
          curl -fsSL https://raw.githubusercontent.com/metalbear-co/mirrord/main/scripts/install.sh \
            | MIRRORD_INSTALL_DIR="$HOME/.local/bin" bash -s -- 3.288.0
          curl -fsSL https://app.factory.ai/cli | sh
          echo "$HOME/.local/bin" >> "$GITHUB_PATH"
      - name: Test the change against staging
        run: |
          rm -f droid-report.md
          droid exec --auto medium --cwd "$GITHUB_WORKSPACE" \
            "Test the change in this pull request against staging with mirrord, as AGENTS.md says. \
            Do not edit files. Write the result to droid-report.md, and make its first line PASS or FAIL."
      - name: Check the result
        run: head -n 1 droid-report.md | grep -qx PASS
      - uses: actions/upload-artifact@v4
        if: always()
        with:
          name: droid-report
          path: droid-report.md
```

To pin the Droid CLI version, install it with `npm install -g droid@<version>`. The job runs for every pull request from a branch of the repository, with no manual approval. The `if` line keeps the secrets away from pull requests from forks. `droid exec` exits with 0 also when the Droid reports a failed test, so the `Check the result` step reads the first line of the report.

## Use the mirrord MCP server (optional)

The [mirrord MCP server](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/mcp-server) gives the Droid the mirrord skills for your installed mirrord version and a `validate_config` tool. The Droid works without it, because the `AGENTS.md` section has all the commands. To add the server, run this command where the Droid runs:

```bash
droid mcp add mirrord "mirrord mcp"
```

To install the skills as files, see [Agent Skills for mirrord](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/ai-skills-plugin). Droid loads skills from `.factory/skills/` and `.agents/skills/` in the repository, and from `~/.factory/skills/` ([Skills](https://docs.factory.com/docs/harness/skills)). To make the `AGENTS.md` section for many services at once, use the [meta-prompt](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/the-meta-prompt).

## Behavior and limits

- **Each Droid session needs its own key.** Sessions with different keys can target the same service at the same time. Sessions with the same key get each other's requests.
- **The session ends with mirrord.** The session ends when the Droid stops `mirrord up`, or when the instance or the CI job stops.
- **Nothing is deployed.** The staging target continues to serve all requests without the session key.
- **Queues and databases need their own setup.** `mirrord up` splits queues with the session key when the Operator has [queue splitting](https://metalbear.com/mirrord/docs/sharing-the-cluster/queue-splitting) for the target. For databases, use [DB branching](https://metalbear.com/mirrord/docs/sharing-the-cluster/db-branching).
- **Laptop sessions use the seat of the developer.** When `MIRRORD_CI_API_KEY` is set, `mirrord up` starts machine sessions, which do not take up seats.

## Troubleshooting

| Problem | Cause and fix |
|---|---|
| mirrord prints nothing, and the command does not end. | The Droid shell has no terminal. Set `MIRRORD_PROGRESS_MODE=simple`. |
| `mirrord: command not found` in a cloud session. | The install directory is not on `PATH`. Add `~/.local/bin` to `PATH`, or install to `/usr/local/bin`. |
| The session takes a seat. | `MIRRORD_CI_API_KEY` is not set for the session. Add it in **Settings → Account → Secrets**, and start a new session. |
| `~/.kube/config` is empty, or `base64: invalid input`. | The secret holds line breaks, or it is cut. Encode the file again with `tr -d '\n'`. |
| `Secret name is reserved by the managed computer runtime.` | Factory reserves this name. Use another name, for example `MY_` plus the name. |
| `... is forbidden: User "system:serviceaccount:..." cannot ...` | The agent identity does not have the permission. Bind it to `mirrord-operator-ci`, and give it `get` on the target deployment and `list` on pods. |
| `executable "gke-gcloud-auth-plugin" not found` or a similar error. | The kubeconfig uses an auth plugin that is not installed. Use a kubeconfig with a service account token. |
| The staging service, not the Droid, answers the request. | The service does not run yet, or the header does not match. Wait until the service listens on port 8080, and check the key in the `baggage` header. Also check that the ingress forwards the header. |
| `droid exec` passes, but the report says that the test failed. | `droid exec` exits with 0 when the Droid finishes. Check the first line of `droid-report.md` in a later step. |
| `droid exec` stops with a permission error. | The autonomy level is too low for mirrord. Use `--auto medium`. |

For mirrord logs, see [Collecting logs](https://metalbear.com/mirrord/docs/faq/troubleshooting/collecting-logs).

## FAQ

### Can a Factory Droid test its changes against my staging cluster?

Yes. Install mirrord where the Droid runs, give it a kubeconfig, and add the `AGENTS.md` section. The Droid then starts the changed service with `mirrord up` and sends requests through staging.

### Does each Droid session take a mirrord seat?

A Droid on a laptop uses the seat of the developer. Sessions in Factory cloud computers and CI use a CI API key. These are machine sessions, and they count towards the concurrent machine sessions of your [plan](https://metalbear.com/mirrord/pricing/).

### Can many Droids use the same staging service at the same time?

Yes. Give each Droid session a different key. Each session then steals only the requests with its own key, and the staging service serves all other requests.

### Why can the setup script not write the kubeconfig?

Factory does not give secrets to the Environment build. The Droid writes the kubeconfig from `KUBECONFIG_B64` when the session starts.

### Why `mirrord up` and not `mirrord exec`?

`mirrord up` reads the target, context, and filter from one file in the repository, and puts the session key into the filter. It can also run several services together.

### Do I need to expose the cluster to the internet?

The Droid machine needs to reach the Kubernetes API server and the staging endpoint that it tests. You do not need to expose the mirrord Operator.

## See also

- [Using mirrord with Cloud Agents](cloud-agents.md)
- [Test Claude Code Changes Against Staging](claude-code.md)
- [Configure AI Agents to Use mirrord](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/the-meta-prompt)
- [Multiple Concurrent Sessions (`mirrord up`)](https://metalbear.com/mirrord/docs/using-mirrord/multiple-concurrent-sessions)
- [CI/CD Integration](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci)
- [Filtering Incoming Traffic](https://metalbear.com/mirrord/docs/using-mirrord/incoming-traffic/filter-incoming-traffic)
