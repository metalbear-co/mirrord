---
title: Test Claude Ship Pull Requests Against Staging
description: Add a pull request check that runs your services against your staging Kubernetes cluster with mirrord, so Claude PR Steward fixes real failures before a merge.
draft: false
toc: true
tags: ["enterprise"]
---

# Test Claude Ship Pull Requests Against Staging

[Claude Ship](https://code.claude.com/docs/en/claude-ship) takes a GitHub pull request through review, fixes, and approval. It reads the diff and the code around it, but it does not run the change against your real services. A change can pass review and still fail in staging.

This guide adds a pull request check that runs the pull request's code in staging with mirrord. The check starts the services under test on the CI runner, and mirrord runs each process as if it were the service's pod in staging. A test sends requests with the run's session key, and mirrord sends the requests and queue messages with that key to the services on the runner. Nothing is built or deployed. When the check fails, PR Steward reads the failure, pushes a fix, and the check runs again.

For example, a pull request changes `orders` to read a new field from the response of `stock`, a service that another team owns in another repository. The diff looks correct, but review cannot see what the `stock` in staging returns. The check sends a real order through that `stock` and fails with the real error. PR Steward reads the error and fixes `orders`.

![Without mirrord, a change breaks staging after the merge, and each fix is merged and deployed to be tested. With mirrord, the check finds the failure before the merge, and PR Steward fixes it.](../.gitbook/assets/claude-ship-why.svg)

## How it works

![How the mirrord check tests a pull request against staging](../.gitbook/assets/claude-ship-staging-flow.svg)

A GitHub Actions workflow starts the services under test with `mirrord up`, sends a test request through staging, and checks that the services on the runner handled it. A ruleset makes the check required, and a `CLAUDE.md` section tells Code Review and PR Steward what the check does. The workflow needs only a kubeconfig, a mirrord CI API key, the mirrord CLI, and your build tools, so the same steps work in other CI systems.

{% hint style="info" %}
This guide targets services in Kubernetes. mirrord can also target Amazon ECS tasks. See [Beyond Kubernetes](https://metalbear.com/mirrord/docs/using-mirrord/beyond-kubernetes).
{% endhint %}

## What you need

- A Claude Team or Enterprise organization with Claude Ship on the repository. See [Set up Claude Ship](https://code.claude.com/docs/en/claude-ship#set-up-claude-ship). Start PR Steward on **Manual** (`@claude steward`), and set a spend limit for it: each fix that PR Steward pushes starts the check again.
- The mirrord Operator in the staging cluster, on the Enterprise plan or the 7-day trial. The check needs a CI API key, and both have CI API keys. To install the Operator, see [Install the Operator](https://metalbear.com/mirrord/docs/getting-started/quick-start/install-the-operator).
- A Kubernetes API server that the CI runners can reach. If your API server is private, use self-hosted runners in the cluster network, or allow the addresses of the GitHub-hosted runners. The test reaches the services through a port forward, so the services need no public endpoint.

The examples on this page test two services of a small shop: `orders`, which serves HTTP, and `shipping`, which consumes the Kafka topic `orders`. `stock`, Postgres, and Kafka run as deployed. The examples use the namespace `staging`. Change the names, the namespace, and the commands for your services. For a complete repository with the check in place, see [metalbear-co/claude-ship-demo](https://github.com/metalbear-co/claude-ship-demo). It uses the namespace `shop`.

## 1. Give the workflow access to staging

1. Make a service account for the workflow, bind it to the `mirrord-operator-ci` ClusterRole, and store a kubeconfig for it, base64-encoded, as the repository secret `KUBECONFIG_DATA`. See [Cluster Access for CI](preview-environments-in-ci.md#cluster-access-for-ci).

2. Let the service account find the targets and forward a port to the service that the test calls. Change the subject `mirrord-ci` to the name of the service account from the previous step:

   ```yaml
   apiVersion: rbac.authorization.k8s.io/v1
   kind: Role
   metadata:
     name: mirrord-ci-targets
     namespace: staging
   rules:
     - apiGroups: ["apps"]
       resources: ["deployments"]
       verbs: ["get"]
     - apiGroups: [""]
       resources: ["pods", "services"]
       verbs: ["get", "list"]
     - apiGroups: [""]
       resources: ["pods/portforward"]
       verbs: ["create"]
   ---
   apiVersion: rbac.authorization.k8s.io/v1
   kind: RoleBinding
   metadata:
     name: mirrord-ci-targets
     namespace: staging
   roleRef:
     apiGroup: rbac.authorization.k8s.io
     kind: Role
     name: mirrord-ci-targets
   subjects:
     - kind: ServiceAccount
       name: mirrord-ci
       namespace: staging
   ```

3. Make a CI API key, and store it as the repository secret `MIRRORD_CI_API_KEY`:

   ```sh
   mirrord ci api-key
   ```

   Run the command in a terminal. Without a terminal, it prints nothing unless you set `MIRRORD_PROGRESS_MODE=dumb`.

## 2. Prepare your services

The check can only see what your services pass on and print. Make these changes once:

- **Forward the `baggage` header.** Each service must copy the `baggage` header of an incoming request to its HTTP calls and to the queue messages that it sends. Otherwise the session key does not reach the next service: in the shop, the Kafka message of an order never reaches the `shipping` on the runner. See [Header propagation](https://metalbear.com/mirrord/docs/sharing-the-cluster/header-propagation). The [`mirrord-header-propagation`](https://github.com/metalbear-co/skills/tree/main/skills/mirrord-header-propagation) skill sets this up across your services.
- **Print a line when the service is ready.** The workflow waits for it before it runs the test.
- **Log one line for each request or message that the service handles, with the `baggage` value.** The deployed services also pass the test, so the workflow reads these lines to confirm that the services on the runner did the work.

`mirrord up` writes the output of each service to its log with the service name in front, for example `orders: orders listening on 8080`. The workflow in [step 4](#4-add-the-test-and-the-check) looks for these lines from the shop:

| Service | Ready line | Line for each request or message |
|---|---|---|
| `orders` | `orders listening on 8080` | `placed orders 12 (baggage=mirrord-session=<key>)` |
| `shipping` | `shipping consumes orders as group shipping` | `shipped order 12 (baggage=mirrord-session=<key>)` |

Print lines like these from your services, and change the patterns in the workflow to match them.
- **Split the queues that a service consumes.** Turn on [queue splitting](https://metalbear.com/mirrord/docs/sharing-the-cluster/queue-splitting) in the Operator, and add a split config for the consumer. Then the consumer on the runner gets only the messages with the run's key. For Kafka, see [Kafka](https://metalbear.com/mirrord/docs/sharing-the-cluster/queue-splitting/kafka).

## 3. Add a mirrord up file

Add `.mirrord/mirrord-up.yaml` to the repository. List the services that the check runs from the pull request:

```yaml
common:
  operator: true

services:
  orders:
    target:
      path: deployment/orders
      namespace: staging
    run:
      directory: ../services/orders
      command: ["node", "index.js"]

  shipping:
    target:
      path: deployment/shipping
      namespace: staging
    run:
      directory: ../services/shipping
      command: ["node", "index.js"]
```

- The check always runs the services in this list from the pull request. All other services run as deployed, also when the pull request changes them.
- Each service runs in `split` mode by default: mirrord steals the requests whose `baggage` header has `mirrord-session=<key>`, and the deployed service keeps all other requests.
- `run.directory` is relative to the directory of the file.

## 4. Add the test and the check

The test is a script in the repository, `test/e2e.mjs` in the shop. It must:

- send every request with the header `baggage: mirrord-session=$SESSION_KEY`,
- wait until the result appears, for example until the order has the status `shipped`,
- exit with an error code and print the failed request when a step fails. PR Steward reads this output.

Then add `.github/workflows/e2e.yml`. The job name is the check name.

```yaml
name: E2E

on:
  pull_request:
    types: [opened, synchronize, reopened, ready_for_review]
  workflow_dispatch:

permissions:
  contents: read

jobs:
  e2e:
    name: E2E (mirrord up)
    runs-on: ubuntu-latest
    # Forks get no staging credentials.
    if: github.event_name == 'workflow_dispatch' || github.event.pull_request.head.repo.full_name == github.repository
    timeout-minutes: 15
    env:
      SESSION_KEY: ci-${{ github.run_id }}-${{ github.run_attempt }}
      MIRRORD_UP_LOG: /tmp/mirrord-up.log
    steps:
      - uses: actions/checkout@v4

      - uses: actions/setup-node@v4
        with:
          node-version: 22

      - name: Install the service dependencies
        run: |
          npm ci --prefix services/orders
          npm ci --prefix services/shipping

      - name: Configure cluster access
        env:
          KUBECONFIG_DATA: ${{ secrets.KUBECONFIG_DATA }}
        run: |
          echo "$KUBECONFIG_DATA" | base64 -d > "$RUNNER_TEMP/kubeconfig"
          echo "KUBECONFIG=$RUNNER_TEMP/kubeconfig" >> "$GITHUB_ENV"

      - uses: metalbear-co/setup-mirrord@v1
        with:
          version: 3.288.0

      - name: Start orders and shipping with mirrord up
        env:
          MIRRORD_CI_API_KEY: ${{ secrets.MIRRORD_CI_API_KEY }}
        run: |
          setsid nohup mirrord up -f .mirrord/mirrord-up.yaml --key "$SESSION_KEY" > "$MIRRORD_UP_LOG" 2>&1 &
          echo $! > /tmp/mirrord-up.pid
          for i in $(seq 1 90); do
            if grep -q "orders listening" "$MIRRORD_UP_LOG" && grep -q "shipping consumes" "$MIRRORD_UP_LOG"; then
              echo "both services are ready"; exit 0
            fi
            if ! kill -0 "$(cat /tmp/mirrord-up.pid)" 2>/dev/null; then
              echo "mirrord up stopped before the services were ready"; cat "$MIRRORD_UP_LOG"; exit 1
            fi
            sleep 2
          done
          echo "the services were not ready after 180 seconds"; cat "$MIRRORD_UP_LOG"; exit 1

      - name: Place an order and wait until it ships
        run: |
          kubectl -n staging port-forward service/orders 18080:80 > /tmp/port-forward.log 2>&1 &
          for i in $(seq 1 30); do grep -q "Forwarding from" /tmp/port-forward.log && break; sleep 1; done
          ORDERS_URL=http://localhost:18080 node test/e2e.mjs

      - name: Check that the pull request's services handled the order
        run: |
          for i in $(seq 1 15); do
            if grep -qE "^orders: placed orders .*mirrord-session=$SESSION_KEY" "$MIRRORD_UP_LOG" \
              && grep -qE "^shipping: shipped order .*mirrord-session=$SESSION_KEY" "$MIRRORD_UP_LOG"; then exit 0; fi
            sleep 2
          done
          echo "The pull request's orders or shipping did not handle the order."; exit 1

      - name: Show the output of mirrord up and the services
        if: always()
        run: cat "$MIRRORD_UP_LOG" || true

      - name: Stop mirrord up
        if: always()
        run: |
          if [ -f /tmp/mirrord-up.pid ]; then
            kill -TERM -- "-$(cat /tmp/mirrord-up.pid)" 2>/dev/null || true
          fi
```

Change the services, the ready lines, the port forward, and the log lines for your services.

- The test reaches the deployed `orders` through a port forward, and mirrord sends the requests with the key to the `orders` on the runner. That `orders` listens on port 8080, so the forward uses another local port. If your staging has an ingress that the runner can reach, send the test there instead.
- The step "Check that the pull request's services handled the order" reads the log lines from [step 2](#2-prepare-your-services). It waits some seconds, because the services can write the lines after the test ends.
- The step "Show the output of mirrord up and the services" puts the output of the services in the check's log. PR Steward reads it.

{% hint style="warning" %}
If the test changes or deletes data that other people need, give each run its own copy of the database with [DB branching](https://metalbear.com/mirrord/docs/sharing-the-cluster/db-branching). Tests that only add and read their own data can use the shared database.
{% endhint %}

## 5. Tell Claude what the check does

Code Review and PR Steward read `CLAUDE.md` files in the repository. Add a section that explains the check. Name the services that the check does not run from the pull request: a change to one of them reaches staging only after it is deployed, so the services under test must work with the version that is deployed now.

For the shop, the section looks like this. Change the services, the paths, and the step names for your repository:

```markdown
## The E2E check

`.github/workflows/e2e.yml` runs on each pull request. It starts the pull
request's `orders` and `shipping` on the runner with `mirrord up`
(`.mirrord/mirrord-up.yaml`), attached to the deployed services in staging,
and runs `test/e2e.mjs`. The deployed `stock` service answers the calls of
the local `orders`. So a change to `orders` must work with the `stock` API
that is deployed now.

When the check fails, read the step "Place an order and wait until it ships"
for the failed request, and the step "Show the output of mirrord up and the
services" for the service logs.

Do not change `.github/` or `.mirrord/` to make the check pass. Fix the
service code.
```

## 6. Require the check

1. In the repository settings, add a ruleset on the default branch. Require a pull request, and require the status check `E2E (mirrord up)`.
2. Do not put the Claude GitHub App on the bypass list.

Claude Approvals cannot require the check: its policy rules cannot read CI results. The ruleset requires the check, and the Approvals policy file decides who must approve.

## 7. Open a pull request

1. Merge the setup to the default branch: the workflow, the `mirrord up` file, and the `CLAUDE.md` section. Code Review reads its instructions from the base branch, not from the pull request.
2. Open a pull request that changes one of the services under test. The check `E2E (mirrord up)` starts.
3. If the check fails, read its log. The step "Place an order and wait until it ships" shows the failed request.
4. Comment `@claude steward` on the pull request. PR Steward reads the failed check and pushes a fix, and the check runs again on the fix.

## Behavior and limits

- **Each run needs its own key.** Runs with different keys can target the same services at the same time. Runs with the same key get each other's requests.
- **Nothing is deployed.** The targets keep serving all requests and messages without the run's key.
- **The check tests a fixed list of services.** The services in `mirrord-up.yaml` run from the pull request. All other services run as deployed, so a pull request that changes two services that are deployed separately must work with each deployed version.
- **Dependabot pull requests fail the check.** GitHub gives them no Actions secrets, so the workflow has no kubeconfig.
- **Pull requests from forks skip the check.** GitHub counts a skipped required check as passed, so a pull request from a fork can merge with no staging test. To test the change of a fork, push its branch to the repository.
- **Sessions with a CI API key take no seats.** They count towards the concurrent machine sessions of your [plan](https://metalbear.com/mirrord/pricing/).
- **The first run on a cluster takes longer**, because mirrord starts its agent pods.

## Troubleshooting

| Problem | Cause and fix |
|---------|---------------|
| The test passes, but the step that checks the logs fails | The services on the runner did not get the request or the message. Check that the test sends the `baggage` header with the exact key, and that every service on the path forwards it. |
| The queue consumer does not get its messages | The Operator has no split config for the consumer, or queue splitting is off in the Operator. See [Kafka](https://metalbear.com/mirrord/docs/sharing-the-cluster/queue-splitting/kafka). |
| `forbidden` errors from the Operator | The CI identity has no binding to `mirrord-operator-ci`, or no `get` on the target deployments. Check with `kubectl auth can-i --list`. |
| The sessions take seats | `MIRRORD_CI_API_KEY` is not set in the step that runs `mirrord up`. |
| `invalid api key format`, or from mirrord `3.302.0`, `` `MIRRORD_CI_API_KEY` does not contain a valid mirrord CI API key `` or `` `MIRRORD_CI_API_KEY` is required `` | The step that runs `mirrord up` does not get the key. Check that the repository secret `MIRRORD_CI_API_KEY` exists and holds the key, and that the step sets the variable from it. |

For other errors, see [Common Issues](https://metalbear.com/mirrord/docs/faq/troubleshooting/common-issues).

## FAQ

### Does Code Review find the same problems?

Sometimes. Code Review reads the diff and the code around it. It can find a problem that the code shows, and it can follow what `CLAUDE.md` says about the deployed services. It does not run the change, so it cannot show that a request fails against the services that run in staging now. The check shows it, and the check passes only when the fix works.

## See also

- [metalbear-co/claude-ship-demo](https://github.com/metalbear-co/claude-ship-demo), the complete example repository
- [mirrord for CI](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci)
- [Using mirrord with Cloud Agents](../ai-agents/cloud-agents.md)
- [Test Claude Code Changes Against Staging](../ai-agents/claude-code.md)
- [mirrord up (multiple concurrent sessions)](https://metalbear.com/mirrord/docs/using-mirrord/multiple-concurrent-sessions)
- [Queue Splitting](https://metalbear.com/mirrord/docs/sharing-the-cluster/queue-splitting)
