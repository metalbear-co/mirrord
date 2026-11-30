---
title: Test Claude Ship Pull Requests Against Staging
description: Add a pull request check that runs the changed services against your staging Kubernetes cluster with mirrord, so Claude PR Steward fixes real failures before a merge.
draft: false
toc: true
tags: ["enterprise"]
---

# Test Claude Ship Pull Requests Against Staging

[Claude Ship](https://code.claude.com/docs/en/claude-ship) reviews, fixes, and approves pull requests on GitHub. Claude Code Review reads the diff and the code around it. PR Steward reads failed checks and review comments, and pushes fixes. Claude Approvals decides who must approve. No part of Claude Ship runs the change against the services, queues, and databases that it talks to. A change can pass review and still fail when it meets the deployed services.

This guide adds that part with a pull request check that uses mirrord. The check starts the changed services on the CI runner. mirrord runs each process as if it were the service's pod in staging: the process gets the pod's environment, and its outgoing calls leave from the pod. A test sends requests with the run's session key to the staging endpoint, and mirrord sends the requests and queue messages with that key to the changed services. In effect, the check tests the modified services in staging without needing to build or deploy anything.

When the check fails, PR Steward reads the real failure, pushes a fix, and the check runs again on the fix. Other agents keep using staging at the same time, because each run uses its own session key.

## How it works

- A GitHub Actions workflow runs on each pull request. It starts the changed services with `mirrord up`, runs a test against the staging endpoint, and checks that the changed services handled the test's requests.
- A ruleset on the default branch makes the check a required status check.
- PR Steward reads the check's log when the check fails. A `CLAUDE.md` file tells Code Review and PR Steward what the check does.

![How the mirrord check tests a pull request against staging](../.gitbook/assets/claude-ship-staging-flow.svg)

Claude Approvals decides who must approve a pull request, and whether Claude can approve it. Its rules read facts about the pull request, such as the changed paths and the author, and the results of Code Review and of custom classifiers. They cannot read CI results, so the policy file cannot require the mirrord check. Keep the two gates separate: GitHub requires the mirrord check, and the policy file decides who must approve.

{% hint style="info" %}
This guide targets services in Kubernetes. mirrord can also target Amazon ECS tasks. See [Beyond Kubernetes](../using-mirrord/beyond-kubernetes/README.md).
{% endhint %}

## Prerequisites

- A Claude Team or Enterprise organization with Claude Ship, and the Claude GitHub App on the repository (see [Set up Claude Ship](https://code.claude.com/docs/en/claude-ship#set-up-claude-ship)).
- The mirrord Operator in the staging cluster, on the Enterprise plan or the 7-day trial. The check needs a CI API key, and only the Enterprise plan has CI API keys. To install the Operator, see [Install the Operator](../getting-started/install-the-operator.md).
- A way for the test to reach staging: an ingress or load balancer that the GitHub runner can reach, or a port forward from the runner to the Service. See [the hint in step 3](#3-add-the-check).
- Services that forward the `baggage` header on their HTTP calls and queue messages, so that the session key reaches every hop. See [Header propagation](../sharing-the-cluster/header-propagation.md).
- For services that consume a queue: [queue splitting](../sharing-the-cluster/queue-splitting.md) for the queue, set up in the Operator.

## 1. Give the workflow access to staging

The workflow needs a Kubernetes identity and a CI API key. Sessions with a CI API key are machine sessions, and they do not take seats.

1. Give the workflow access to the cluster. Store a kubeconfig for a service account, base64-encoded, as the repository secret `KUBECONFIG_DATA`. The identity needs the `mirrord-operator-ci` ClusterRole, `get` on the target deployments, and `list` on their pods. To make the ServiceAccount and the binding, see [Cluster Access for CI](../use-cases/preview-environments-in-ci.md#cluster-access-for-ci). For the Operator roles, see [Security](../managing-mirrord/security.md#how-do-i-configure-role-based-access-control-for-mirrord-for-teams).

2. Make a CI API key:

   ```sh
   mirrord ci api-key
   ```

3. Add the key as the repository secret `MIRRORD_CI_API_KEY`.

## 2. Add a mirrord up file

The examples in this guide use a small shop. `orders` takes an order, reserves the items with a call to `stock`, writes the order to Postgres, and sends an event to the Kafka topic `orders`. `shipping` consumes the topic and writes the shipment. The check runs `orders` and `shipping` from the pull request, and uses the deployed `stock`, Postgres, and Kafka:

![The example shop, and the services that the check runs from the pull request](../.gitbook/assets/claude-ship-example-app.svg)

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

- Each service runs in `split` mode by default: mirrord steals the requests whose `baggage` header has `mirrord-session=<key>`, and the deployed service keeps all other requests.
- `shipping` gets only the Kafka messages whose headers carry the same key, when the Operator has a split config for it. All other messages go to the deployed `shipping`.
- `run.directory` is relative to the directory of the file.
- Services that the file does not list keep running in staging. The changed services call them there.

## 3. Add the check

Add a workflow such as `.github/workflows/e2e.yml`. The job name is the check name.

```yaml
name: E2E

on:
  pull_request:
    types: [opened, synchronize, reopened, ready_for_review]

permissions:
  contents: read

jobs:
  e2e:
    name: E2E (mirrord up)
    runs-on: ubuntu-latest
    # Forks get no staging credentials.
    if: github.event.pull_request.head.repo.full_name == github.repository
    env:
      SESSION_KEY: ci-${{ github.run_id }}-${{ github.run_attempt }}
      MIRRORD_UP_LOG: /tmp/mirrord-up.log
    steps:
      - uses: actions/checkout@v4

      - uses: actions/setup-node@v4
        with:
          node-version: 22

      - run: |
          npm ci --prefix services/orders
          npm ci --prefix services/shipping

      - name: Configure cluster access
        env:
          KUBECONFIG_DATA: ${{ secrets.KUBECONFIG_DATA }}
        run: |
          echo "$KUBECONFIG_DATA" | base64 -d > "$RUNNER_TEMP/kubeconfig"
          echo "KUBECONFIG=$RUNNER_TEMP/kubeconfig" >> "$GITHUB_ENV"

      - uses: metalbear-co/setup-mirrord@v1

      - name: Start the services with mirrord up
        env:
          MIRRORD_CI_API_KEY: ${{ secrets.MIRRORD_CI_API_KEY }}
        run: |
          setsid nohup mirrord up -f .mirrord/mirrord-up.yaml --key "$SESSION_KEY" > "$MIRRORD_UP_LOG" 2>&1 &
          echo $! > /tmp/mirrord-up.pid
          for i in $(seq 1 90); do
            if grep -q "orders listening" "$MIRRORD_UP_LOG" && grep -q "shipping consumes" "$MIRRORD_UP_LOG"; then exit 0; fi
            if ! kill -0 "$(cat /tmp/mirrord-up.pid)"; then cat "$MIRRORD_UP_LOG"; exit 1; fi
            sleep 2
          done
          cat "$MIRRORD_UP_LOG"; exit 1

      - name: Run the test
        run: ORDERS_URL=https://orders.staging.example.com node test/e2e.mjs

      - name: Check that the pull request's services handled the test
        run: |
          # The services can write the log lines a moment after the test ends.
          for i in $(seq 1 15); do
            if grep -qE "^orders: placed orders .*mirrord-session=$SESSION_KEY" "$MIRRORD_UP_LOG" \
              && grep -qE "^shipping: shipped order .*mirrord-session=$SESSION_KEY" "$MIRRORD_UP_LOG"; then exit 0; fi
            sleep 2
          done
          echo "The pull request's services did not handle the test."; exit 1

      - name: Show the service logs
        if: always()
        run: cat "$MIRRORD_UP_LOG"

      - name: Stop mirrord up
        if: always()
        run: kill -TERM -- "-$(cat /tmp/mirrord-up.pid)" || true
```

Change the services, the readiness lines, the endpoint, and the log lines for your services.

- The test sends every request with the header `baggage: mirrord-session=$SESSION_KEY`.
- The deployed services also pass the test. The step "Check that the pull request's services handled the test" fails the check when the changed services did not get the requests or the messages. Make each service log one line for each request or message that it handles, with the `baggage` value.
- The step "Show the service logs" puts the output of the changed services in the check's log. PR Steward reads it.

{% hint style="info" %}
If staging has no endpoint that the runner can reach, forward a port to the Service, and send the test there. mirrord sends the requests with the key to the changed service:

```yaml
      - name: Run the test
        run: |
          kubectl -n staging port-forward service/orders 8080:80 &
          sleep 5
          ORDERS_URL=http://localhost:8080 node test/e2e.mjs
```
{% endhint %}

{% hint style="warning" %}
If the test changes or deletes data that other people need, give each run its own copy of the database with [DB branching](../sharing-the-cluster/db-branching.md). Tests that only add and read their own data can use the shared database.
{% endhint %}

## 4. Tell Claude what the check does

Code Review and PR Steward read `CLAUDE.md` files in the repository. Add a section that explains the check:

```markdown
## The E2E check

`.github/workflows/e2e.yml` runs on each pull request. It starts the pull
request's `orders` and `shipping` on the runner with `mirrord up`, attached
to the deployed services in staging, and runs `test/e2e.mjs`. The deployed
`stock` service answers the calls of the local `orders`. So a change to
`orders` must work with the `stock` API that is deployed now.

When the check fails, read the step "Run the test" for the failed request,
and the step "Show the service logs" for the service logs.

Do not change `.github/` or `.mirrord/` to make the check pass. Fix the
service code.
```

Name the services that the check does not run from the pull request. A change to one of them reaches staging only after it deploys, so the changed services must work with the version that is deployed now.

## 5. Require the check

1. In the repository settings, add a ruleset on the default branch. Require a pull request, and require the status check `E2E (mirrord up)`.
2. Do not put the Claude GitHub App on the bypass list.
3. In the Claude organization settings, add the repository to Claude Ship. Set PR Steward to run on every pull request, or only when someone comments `@claude steward`.

## 6. Open a pull request

A good run looks like this:

1. A pull request changes `orders` to reserve a whole cart with one call to a new `POST /stock/reserve` endpoint, and adds the endpoint to `stock` in the same pull request.
2. The check starts the new `orders` with `mirrord up`. The deployed `stock` does not have the new endpoint yet, so the order fails with `502`, and the check fails.
3. PR Steward reads the check's log and the Code Review comments. It pushes a fix: `orders` uses the batch endpoint when `stock` has it, and reserves one item at a time when `stock` answers `404`.
4. The check runs on the fix. The order goes through the deployed `stock`, Postgres, and Kafka, and the changed `shipping` ships it. The check passes.

The first run on a cluster takes longer, because mirrord starts its agent pods.

## Behavior and limits

- **Each run needs its own key.** Runs with different keys can target the same services at the same time. Runs with the same key get each other's requests.
- **Nothing is deployed.** The targets keep serving all requests and messages without the run's key.
- **The check tests the changed services against the deployed versions of all other services.** A pull request that changes two services that deploy separately must work with each deployed version.
- **Pull requests from forks skip the check.** GitHub counts a skipped required check as passed, so a pull request from a fork can merge with no staging test. To test the change of a fork, push its branch to the repository.
- **Claude Approvals cannot require the check.** Use a GitHub ruleset for the check, and the policy file for approvals.
- **Sessions with a CI API key take no seats.** They count towards the concurrent machine sessions of your [plan](https://metalbear.com/mirrord/pricing/).

## Troubleshooting

| Problem | Cause and fix |
|---------|---------------|
| `mirrord ci api-key` prints nothing | The default progress mode prints nothing without a terminal. Set `MIRRORD_PROGRESS_MODE=dumb`. |
| The test passes, but the step that checks the logs fails | The changed services did not get the requests or the messages. Check that the test sends the `baggage` header with the exact key, and that every service on the path forwards it. |
| The queue consumer does not get its messages | The Operator has no split config for the consumer, or Kafka splitting is off in the Operator. See [Kafka](../sharing-the-cluster/queue-splitting/kafka.md). |
| `forbidden` errors from the Operator | The CI identity has no binding to `mirrord-operator-ci`, or no `get` on the target deployments. Check with `kubectl auth can-i --list`. |
| The sessions take seats | `MIRRORD_CI_API_KEY` is not set in the step that runs `mirrord up`. |
| Claude Approvals posts "did not run" | More than one Claude organization is connected to the GitHub account. An owner of the Claude organization must connect the account in the Claude Ship settings. |

For other errors, see [Common Issues](../troubleshooting/common-issues.md).

## FAQ

### Does Code Review find the same problems?

Sometimes. Code Review reads the diff and the code around it. It can find a problem that the code shows, and it can follow what `CLAUDE.md` says about deploys. It does not run the change, so it cannot show that a request fails against the services that run in staging now. The check shows it, and the check passes only when the fix works.

### Can PR Steward run mirrord itself?

PR Steward can run on a self-hosted runner in your network, with the mirrord CLI in the runner image ([Claude docs](https://code.claude.com/docs/en/self-hosted-environments)). This guide does not need that: PR Steward reads the result of the check that GitHub runs.

### Why `mirrord up` and not `mirrord ci start`?

`mirrord up` reads the targets from one file in the repository, puts the session key into the filters and the queue splits, and runs several services together.

## See also

- [mirrord for CI](../use-cases/mirrord-for-ci.md)
- [Using mirrord with Cloud Agents](./cloud-agents.md)
- [Test Claude Code Changes Against Staging](./claude-code.md)
- [mirrord up (multiple concurrent sessions)](../using-mirrord/multiple-concurrent-sessions.md)
- [Queue Splitting](../sharing-the-cluster/queue-splitting.md)
