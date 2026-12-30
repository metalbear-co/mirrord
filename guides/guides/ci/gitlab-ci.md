---
title: GitLab CI
description: Use mirrord in GitLab CI/CD to test each merge request against staging and give each merge request its own preview environment.
tags:
  - enterprise
---

# GitLab CI

Many teams test each merge request in its own environment: a copy of the services, queues, and databases that the change uses. Each copy takes time to spin up and costs money to run. With mirrord, all merge requests share your staging cluster. Only the changed service runs on its own: in the CI job for the tests, and in one preview pod for reviewers.

This guide shows how to connect GitLab CI/CD pipelines to a shared staging cluster with mirrord. You get two flows, each with configuration that you can copy into your repository:

1. **Merge request tests against staging.** The pipeline starts the changed service in the CI job with `mirrord ci start`. The tests then send requests to the real staging service. mirrord sends only the requests that come from the tests to the CI job.
2. **A preview environment for each merge request.** The pipeline builds an image and starts a preview pod with `mirrord preview start`. Then it writes the key and header in a merge request comment. When you merge or close the merge request, GitLab stops the preview.

![Without mirrord, each merge request spins up its own copy of the stack. With mirrord, merge requests test against the shared staging cluster, and each gets one thin preview pod.](../.gitbook/assets/ci-gitlab-why.svg)

{% hint style="info" %}
The setup in this guide needs the mirrord operator. Preview environments need the **Enterprise** plan.
{% endhint %}

## How it works

In flow 1, `mirrord ci start` starts the service in the runner. It connects the service to the same service in staging, which mirrord calls the target. The tests send requests to the staging service with a header that holds the session key. mirrord compares the header with the filter of each session. It sends the requests that match to the runner. All other requests continue to the staging pods.

![GitLab CI flow 1: the tests send requests with the header, and mirrord sends them to the service on the runner](../.gitbook/assets/ci-gitlab-flow-1.svg)

In flow 2, `mirrord preview start` makes a preview pod in the cluster from the pod spec of the target and the new image. The pod stays after the job ends, until the stop job or the TTL removes it.

![GitLab CI flow 2: the pipeline starts a preview pod for each merge request, and the stop job removes it](../.gitbook/assets/ci-gitlab-flow-2.svg)

## Prerequisites

- mirrord CLI `3.279.0` or later and mirrord operator `3.224.0` or later. These are the first versions that have all the features that this guide uses. This guide pins `3.288.0`. Change it to the [latest release](https://github.com/metalbear-co/mirrord/releases).
- A GitLab runner that can reach the Kubernetes API server of the staging cluster.
- A Linux runner image on `x86_64` or `aarch64` with glibc and `curl`. The mirrord install script needs `curl`. The mirrord binary needs glibc, so it does not run on Alpine (musl) images, also not with `gcompat`. Use a Debian or Ubuntu image, as the examples do.
- The Maintainer role in the GitLab project, to add CI/CD variables and access tokens.
- For flow 2: `operator.previewEnv: true` in the Helm values. This is the default. See [Preview Environments](https://metalbear.com/mirrord/docs/use-cases/preview-environments#prerequisites).
- For flow 2: a runner that can run [Docker-in-Docker with TLS](https://docs.gitlab.com/ci/docker/docker_in_docker/).

## Cluster access

The CI job needs a kubeconfig. The operator Helm chart includes the `mirrord-operator-ci` ClusterRole for machine sessions such as `mirrord ci` and `mirrord preview`. See [Security](https://metalbear.com/mirrord/docs/managing-mirrord/security).

### 1. Create a ServiceAccount and a token

Apply these objects to the staging cluster. The ServiceAccount is the identity of the pipeline, and the Secret holds a long-lived token for it.

```yaml
apiVersion: v1
kind: ServiceAccount
metadata:
  name: gitlab-ci
  namespace: staging
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: gitlab-ci-mirrord
subjects:
  - kind: ServiceAccount
    name: gitlab-ci
    namespace: staging
roleRef:
  kind: ClusterRole
  name: mirrord-operator-ci
  apiGroup: rbac.authorization.k8s.io
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: gitlab-ci-target
  namespace: staging
rules:
  - apiGroups: ["apps"]
    resources: ["deployments"]
    verbs: ["get"]
  - apiGroups: [""]
    resources: ["pods"]
    verbs: ["get", "list"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: gitlab-ci-target
  namespace: staging
subjects:
  - kind: ServiceAccount
    name: gitlab-ci
    namespace: staging
roleRef:
  kind: Role
  name: gitlab-ci-target
  apiGroup: rbac.authorization.k8s.io
---
apiVersion: v1
kind: Secret
metadata:
  name: gitlab-ci-token
  namespace: staging
  annotations:
    kubernetes.io/service-account.name: gitlab-ci
type: kubernetes.io/service-account-token
```

The `mirrord-operator-ci` role does not give access to deployments or pods, so the CLI needs the `gitlab-ci-target` Role to read the target and find its pods. If your target is a different kind, such as a rollout, change the first rule to match it.

### 2. Build a kubeconfig from the token

Kubernetes writes the token into the Secret a short time after it creates the Secret. Make sure that this command prints a value:

```bash
kubectl -n staging get secret gitlab-ci-token -o jsonpath='{.data.token}'
```

Then build the kubeconfig:

```bash
SERVER=$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}')
CA=$(kubectl -n staging get secret gitlab-ci-token -o jsonpath='{.data.ca\.crt}')
TOKEN=$(kubectl -n staging get secret gitlab-ci-token -o jsonpath='{.data.token}' | base64 -d)

cat > gitlab-ci.kubeconfig <<EOF
apiVersion: v1
kind: Config
clusters:
- name: staging
  cluster:
    server: ${SERVER}
    certificate-authority-data: ${CA}
users:
- name: gitlab-ci
  user:
    token: ${TOKEN}
contexts:
- name: gitlab-ci
  context:
    cluster: staging
    user: gitlab-ci
current-context: gitlab-ci
EOF
```

### 3. Store the kubeconfig as a File variable

A GitLab variable of type **File** writes its value to a temporary file and holds the path of that file. mirrord reads that path from `KUBECONFIG`.

1. In the project, go to **Settings > CI/CD** and expand **Variables**.
2. Select **Add variable**.
3. Set **Type** to **File**.
4. Set **Key** to `KUBECONFIG`.
5. Set **Visibility** to **Visible**.
6. Paste the content of `gitlab-ci.kubeconfig` into **Value**.
7. Clear **Protect variable**, so that merge request pipelines get the variable.
8. Select **Add variable**.

{% hint style="warning" %}
GitLab can mask only single-line values, so it cannot mask the kubeconfig. Do not print the file in a job. For a masked value, store the output of `base64 < gitlab-ci.kubeconfig | tr -d '\n'` as a masked variable. Then decode it in `.install-mirrord`, because the preview jobs replace `before_script`.
{% endhint %}

### 4. Store the CI API key

On the Enterprise plan, `mirrord ci` commands need a CI API key. On the Free and Team plans, skip this step. See [Using mirrord for CI on the Enterprise tier](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci#using-mirrord-for-ci-on-the-enterprise-tier).

1. In a terminal on a machine with access to the cluster, run `mirrord ci api-key`. Outside a terminal, run `MIRRORD_PROGRESS_MODE=simple mirrord ci api-key`, or the command prints nothing and the key is lost.
2. In **Settings > CI/CD > Variables**, add a variable with the key `MIRRORD_CI_API_KEY`.
3. Set **Type** to **Variable** and **Visibility** to **Masked**.
4. Clear **Expand variable reference** and **Protect variable**.

### 5. What the CI identity can do

The CI identity cannot edit or delete workloads. In all namespaces, it has the same operator rules as a developer. It can steal without a filter, stop other sessions, and start or stop previews. Thus a pipeline from a branch of the project has the same access as a developer with staging access.

{% hint style="warning" %}
Do not give the credentials to code from outside the project. A project member can run a pipeline for a merge request from a fork in the parent project, where it gets your variables. Do not do this for merge requests from forks. See [Run pipelines in the parent project](https://docs.gitlab.com/ci/pipelines/merge_request_pipelines/#run-pipelines-in-the-parent-project).
{% endhint %}

## Install the mirrord CLI in a job

Use the install script of a release tag, and set `VERSION` to the same release, so that each pipeline gets the same CLI:

```bash
curl -fsSL https://raw.githubusercontent.com/metalbear-co/mirrord/3.288.0/scripts/install.sh | VERSION=3.288.0 sh
```

To check the download against the release checksum, also set `MIRRORD_VERIFY=1`. This needs `unzip` in the image. To install to a different directory, set `MIRRORD_INSTALL_DIR`.

## Flow 1: Test each merge request against staging

In this flow, the service from the merge request runs in the CI job, connected to `deployment/orders` in the `staging` namespace. mirrord steals only the requests that carry the key of this pipeline.

### The mirrord configuration

Commit this file as `.mirrord/ci.json`:

```json
{
  "target": {
    "path": "deployment/orders",
    "namespace": "staging"
  },
  "feature": {
    "network": {
      "incoming": {
        "mode": "steal",
        "http_filter": {
          "header_filter": "^baggage: (.*[,; ])?mirrord-session={{ key }}([,; ]|$)"
        }
      }
    }
  },
  "ci": {
    "output_dir": "{{ get_env(name='CI_PROJECT_DIR', default='/tmp') }}/mirrord-logs"
  }
}
```

mirrord replaces `{{ key }}` with the session key from `-k`. Do not write a fixed key in the filter, because each pipeline must steal only its own requests. `ci.output_dir` puts the output of the service in the project directory, so the job can keep it as an artifact.

### The pipeline

Add these parts to `.gitlab-ci.yml`. If your file already has `workflow` or `stages`, merge these values into it. The `workflow` rules stop duplicate branch and merge request pipelines for the same push.

```yaml
workflow:
  rules:
    - if: $CI_PIPELINE_SOURCE == "merge_request_event"
    - if: $CI_COMMIT_BRANCH && $CI_OPEN_MERGE_REQUESTS
      when: never
    - if: $CI_COMMIT_BRANCH
  auto_cancel:
    on_new_commit: interruptible

stages:
  - test
  - build
  - preview

variables:
  MIRRORD_VERSION: "3.288.0"
  # A GitLab job has no terminal. Without this, mirrord CLI commands print no progress or results.
  MIRRORD_PROGRESS_MODE: simple
  TARGET_NAMESPACE: staging
  # The public URL of the orders service in staging.
  STAGING_URL: "https://orders.staging.example.com"

.install-mirrord:
  before_script:
    - curl -fsSL "https://raw.githubusercontent.com/metalbear-co/mirrord/${MIRRORD_VERSION}/scripts/install.sh" | VERSION="$MIRRORD_VERSION" sh
    - mirrord --version

# The key of the source branch: lowercase letters, digits, and dashes from the first 31 characters, then a dash and 8 characters of the SHA-1 hash of the full name.
# Use the same rule in all repositories, so that one branch name gives one key.
# Use ASCII branch names. Other characters can give different keys in different CI systems.
.branch-key:
  script:
    - BRANCH_NAME=$(printf '%s' "$CI_MERGE_REQUEST_SOURCE_BRANCH_NAME" | tr 'A-Z' 'a-z' | sed 's/[^a-z0-9]/-/g' | cut -c1-31 | sed 's/^-*//; s/-*$//')
    # A key must not start with a dash. Use "branch" when the name has no letters or digits.
    - test -n "$BRANCH_NAME" || BRANCH_NAME=branch
    - export BRANCH_KEY="${BRANCH_NAME}-$(printf '%s' "$CI_MERGE_REQUEST_SOURCE_BRANCH_NAME" | sha1sum | cut -c1-8)"

mr-staging-tests:
  stage: test
  extends: .install-mirrord
  image: node:22-bookworm
  interruptible: true
  rules:
    - if: $CI_PIPELINE_SOURCE == "merge_request_event"
  script:
    - !reference [.branch-key, script]
    # One key for each pipeline, so two pipelines of the same branch do not share requests.
    - export MIRRORD_KEY="${BRANCH_KEY}-${CI_PIPELINE_ID}"
    - npm ci
    # Start the service from this MR in the background, connected to deployment/orders.
    - >
      mirrord ci start -f .mirrord/ci.json -k "$MIRRORD_KEY"
      --environment staging
      --pipeline "$CI_JOB_NAME"
      --triggered-by merge_request_event
      node server.js
    # Wait until the local service listens on its port (8080 in this example).
    # The service must listen on the same port as the target container.
    - |
      for i in $(seq 1 60); do
        curl -fs http://localhost:8080/healthz > /dev/null 2>&1 && break
        sleep 2
      done
      # Fail here if the service did not start. Its output is in mirrord-logs/.
      curl -fsS http://localhost:8080/healthz > /dev/null
    # The tests read STAGING_URL and MIRRORD_KEY.
    - npm test
  after_script:
    # GitLab does not run after_script after a timeout, and after a cancel this can fail. "|| true" keeps it from failing the job.
    # The runner then removes the container, and the operator ends the session within about 30 seconds.
    - mirrord ci stop || true
  artifacts:
    when: always
    paths:
      - mirrord-logs/
```

### Where the tests send requests

The tests send requests to the staging URL, not to `localhost`, with the header `baggage: mirrord-session=<key>`. mirrord sees the header and sends the request to the service in the CI job. This test does it with `fetch`:

```javascript
const res = await fetch(`${process.env.STAGING_URL}/orders`, {
  method: "POST",
  headers: {
    "content-type": "application/json",
    baggage: `mirrord-session=${process.env.MIRRORD_KEY}`,
  },
  body: JSON.stringify({ sku: "test-sku", quantity: 1 }),
});
```

The same check with `curl`:

```bash
curl -H "baggage: mirrord-session=$MIRRORD_KEY" "$STAGING_URL/orders"
```

If the tests call a different service first, and that service calls `orders`, each service must forward the `baggage` header. See [Header Propagation](https://metalbear.com/mirrord/docs/sharing-the-cluster/header-propagation).

## Flow 2: A preview environment for each merge request

In this flow, each merge request gets a preview pod that runs the merge request image with the configuration of `deployment/orders`. Reviewers send the header `baggage: mirrord-session=<key>` to reach it.

### The mirrord configuration

Commit this file as `.mirrord/preview.json`:

```json
{
  "target": {
    "path": "deployment/orders",
    "namespace": "staging"
  },
  "feature": {
    "preview": {
      "ttl_mins": 1440,
      "creation_timeout_secs": 600,
      "idle": {
        "sleep_after_secs": 600
      }
    },
    "network": {
      "incoming": {
        "mode": "steal",
        "http_filter": {
          "header_filter": "^baggage: (.*[,; ])?mirrord-session={{ key }}([,; ]|$)"
        }
      }
    }
  }
}
```

`idle.sleep_after_secs` scales the preview pod to zero after 10 minutes without requests, and the next request with the header starts it again. Do not set `idle.start_idle`, because then `mirrord preview start` returns before the pod runs, and a bad image does not fail the job. See [Auto Scaling Idle Mode](https://metalbear.com/mirrord/docs/use-cases/preview-environments#auto-scaling-idle-mode). The TTL is a guard against preview pods that nobody stops.

### The merge request comment token

The job writes the merge request comment with a project access token. On GitLab.com, project access tokens need the Premium or Ultimate tier. On the Free tier, use the personal access token of a bot user that is a Developer in the project.

1. In the project, go to **Settings > Access tokens** and select **Add new token**.
2. Select the **Developer** role and the `api` scope.
3. Set an expiry date. By default, GitLab sets 365 days.
4. Store the token as a CI/CD variable with the key `GITLAB_NOTES_TOKEN`. Set **Visibility** to **Masked**, and clear **Protect variable**.

### The pipeline

Add these jobs to the `.gitlab-ci.yml` from flow 1:

```yaml
.preview-vars:
  variables:
    PREVIEW_IMAGE: "${CI_REGISTRY_IMAGE}/orders:preview-mr-${CI_MERGE_REQUEST_IID}-${CI_COMMIT_SHORT_SHA}"

build-preview-image:
  stage: build
  needs: []
  extends: .preview-vars
  image: docker:27
  services:
    - docker:27-dind
  variables:
    DOCKER_TLS_CERTDIR: "/certs"
  interruptible: true
  rules:
    - if: $CI_PIPELINE_SOURCE == "merge_request_event"
  script:
    - echo "$CI_REGISTRY_PASSWORD" | docker login -u "$CI_REGISTRY_USER" --password-stdin "$CI_REGISTRY"
    - docker build -t "$PREVIEW_IMAGE" .
    - docker push "$PREVIEW_IMAGE"

preview-start:
  stage: preview
  # Do not wait for the tests. A failed test must not block the preview or its cleanup.
  needs: [build-preview-image]
  extends: [.install-mirrord, .preview-vars]
  image: debian:bookworm-slim
  resource_group: preview-mr-$CI_MERGE_REQUEST_IID
  rules:
    - if: $CI_PIPELINE_SOURCE == "merge_request_event"
  environment:
    name: preview/mr-$CI_MERGE_REQUEST_IID
    on_stop: preview-stop
    auto_stop_in: 1 day
  before_script:
    - apt-get update && apt-get install -y --no-install-recommends curl ca-certificates jq
    - !reference [.install-mirrord, before_script]
  script:
    - !reference [.branch-key, script]
    - export PREVIEW_KEY="$BRANCH_KEY"
    # A new start replaces the preview of an earlier push with the same key and target.
    - set -o pipefail
    - >
      mirrord preview start -f .mirrord/preview.json
      -i "$PREVIEW_IMAGE" -k "$PREVIEW_KEY"
      --timeout 600 2>&1 | tee preview.log
    # The CLI prints a `preview URL:` line only when share links are configured.
    # MIRRORD_PROGRESS_MODE: simple makes it a plain line in preview.log.
    - |
      PREVIEW_URL=$(grep -o 'preview URL: [^ ]*' preview.log | sed 's/preview URL: //' || true)
      MARKER="## mirrord Preview Environment"
      BODY=$(cat <<EOF
      $MARKER

      | Field | Value |
      |-------|-------|
      | Key | \`$PREVIEW_KEY\` |
      | Header | \`baggage: mirrord-session=$PREVIEW_KEY\` |
      | Image | \`$PREVIEW_IMAGE\` |
      | Preview URL | ${PREVIEW_URL:-$STAGING_URL} |

      Set the header with the mirrord Browser Extension, or use:
      \`curl -H "baggage: mirrord-session=$PREVIEW_KEY" $STAGING_URL/orders\`
      EOF
      )
      API="$CI_API_V4_URL/projects/$CI_MERGE_REQUEST_PROJECT_ID/merge_requests/$CI_MERGE_REQUEST_IID/notes"
      # GitLab lets only the author of a note edit it. Each token has its own bot user,
      # so look only at the notes of the bot user of this token.
      BOT_ID=$(curl -fsS -H "PRIVATE-TOKEN: $GITLAB_NOTES_TOKEN" "$CI_API_V4_URL/user" | jq -r .id)
      # Read the notes page by page until the marker is found or a page is empty.
      NOTE_ID=""
      PAGE=1
      while [ -z "$NOTE_ID" ]; do
        NOTES=$(curl -fsS -H "PRIVATE-TOKEN: $GITLAB_NOTES_TOKEN" "$API?sort=asc&per_page=100&page=$PAGE")
        [ "$(printf '%s' "$NOTES" | jq length)" -gt 0 ] || break
        NOTE_ID=$(printf '%s' "$NOTES" | jq -r --arg m "$MARKER" --argjson bot "$BOT_ID" '[.[] | select(.author.id == $bot and (.body | startswith($m)))][0].id // empty')
        PAGE=$((PAGE + 1))
      done
      DATA=$(jq -n --arg body "$BODY" '{body: $body}')
      if [ -n "$NOTE_ID" ]; then
        curl -fsS -X PUT -H "PRIVATE-TOKEN: $GITLAB_NOTES_TOKEN" -H "Content-Type: application/json" \
          --data "$DATA" "$API/$NOTE_ID" > /dev/null
      else
        curl -fsS -X POST -H "PRIVATE-TOKEN: $GITLAB_NOTES_TOKEN" -H "Content-Type: application/json" \
          --data "$DATA" "$API" > /dev/null
      fi

preview-stop:
  stage: preview
  needs: []
  extends: [.install-mirrord, .preview-vars]
  image: debian:bookworm-slim
  resource_group: preview-mr-$CI_MERGE_REQUEST_IID
  rules:
    - if: $CI_PIPELINE_SOURCE == "merge_request_event"
      when: manual
  allow_failure: true
  environment:
    name: preview/mr-$CI_MERGE_REQUEST_IID
    action: stop
  variables:
    # The source branch can be gone after a merge, so do not check out the code.
    GIT_STRATEGY: none
  before_script:
    - apt-get update && apt-get install -y --no-install-recommends curl ca-certificates
    - !reference [.install-mirrord, before_script]
  script:
    - !reference [.branch-key, script]
    - |
      STATUS=0
      # -t stops only the preview of this target. Other repositories can have previews with the same key.
      OUT=$(mirrord preview stop -k "$BRANCH_KEY" -t deployment/orders -n "$TARGET_NAMESPACE" 2>&1) || STATUS=$?
      echo "$OUT"
      # Fail the job, except when the preview is already gone.
      [ "$STATUS" -eq 0 ] || printf '%s' "$OUT" | grep -q "No preview sessions found"
```

These are the GitLab rules that this pipeline uses:

- **The key.** `.branch-key` makes the key from the source branch name, so all pushes and the stop job get the same key. The key stays the same after you delete the branch. Use the same rule in all your repositories and CI systems. Then one header reaches the previews of all services in a change.
- **Cleanup.** `preview-start` names `preview-stop` as the `on_stop` job of its environment. GitLab runs the stop job when the merge request is merged or closed. The stop job must have the same rules as the start job. The image build and both preview jobs use `needs`, so a failed test job does not skip them.
- **Second guard.** `auto_stop_in: 1 day` runs the stop job after one day. If no stop job runs, the preview TTL of 1440 minutes removes the preview.
- **Concurrency.** `interruptible: true` cancels the build and test jobs of an older pipeline after a new push. `resource_group` lets only one start or stop job run for each merge request at a time.
- **Registry.** The preview pod uses the pull credentials of `deployment/orders`. If the deployment does not pull from the GitLab container registry, push the image to the registry that it uses.

## Behavior and limits

- **Concurrent sessions.** Without the operator, only one CI session at a time can steal from a target with a filter. With the operator, many pipelines can use the same target at the same time.
- **Readiness.** A preview pod never shows `Ready`, so the Service does not send unfiltered traffic to it. This does not apply to a Service with `publishNotReadyAddresses: true`. Use `mirrord preview status -n staging` to see the real state.
- **Several services.** For more than one service in a merge request, use `mirrord preview up` and `mirrord preview down` with `-k "$BRANCH_KEY"`. Without `-k`, they make the key from the Git branch, and a GitLab job checks out a detached HEAD. See [Previewing Several Services](https://metalbear.com/mirrord/docs/use-cases/preview-environments#previewing-several-services).

## Troubleshooting

| Symptom | Cause and fix |
|---------|---------------|
| `` `MIRRORD_CI_API_KEY` is required `` (CLI error) | On the Enterprise plan, the job did not get the variable. Make sure that the variable is not protected, and that the pipeline does not run in a fork. See [Cluster access](#cluster-access). On the Free and Team plans, the operator is older than the [prerequisites](#prerequisites) require, so upgrade it. |
| `` mirrord operator ... is too old to start a mirrord CI session `` (mirrord `3.302.0` or later) | On the Enterprise plan, the job did not get the variable, so check the same as for a missing key. On the Free and Team plans, upgrade the operator. |
| The service fails with `failed to initialize proxy connection` | The command starts a wrapper, such as `npm start`, and the wrapper takes more than 5 seconds to start the service. The mirrord proxy then stops. Start the service directly, or add `"internal_proxy": { "idle_timeout": 30 }` to `.mirrord/ci.json`. |
| mirrord cannot connect to the cluster, or `KUBECONFIG` is empty | The `KUBECONFIG` File variable is not set, has a different environment scope, or is protected. See [Cluster access](#cluster-access). |
| `forbidden` errors for operator resources or the target | The ServiceAccount is not bound to `mirrord-operator-ci`, or it does not have the `gitlab-ci-target` Role. Check the ClusterRoleBinding and the RoleBinding in the target namespace. |
| The tests get answers from staging, not from the service in the runner | The header value is not the session key. Make sure the tests send `mirrord-session=$MIRRORD_KEY` and the filter uses `{{ key }}`. If the request passes through other services first, make sure they forward `baggage`. |

For other errors, open the `mirrord-logs/` artifact of the job, and see [Common Issues](https://metalbear.com/mirrord/docs/faq/troubleshooting/common-issues).

## Frequently asked questions

### Can I run mirrord in GitLab CI without the mirrord operator?

Yes, for flow 1. Without the operator, the CLI creates the agent Job itself, so the CI identity needs permissions to create Jobs and to port-forward to pods. The ServiceAccount in this guide does not have them. Preview environments need the operator and the Enterprise plan.

### Do GitLab CI jobs that use mirrord take user seats?

No. The operator counts CI sessions and previews as machine sessions. `mirrord preview start` uses the kubeconfig identity, not the key. See [Using mirrord for CI on the Enterprise tier](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci#using-mirrord-for-ci-on-the-enterprise-tier).

### How do I stop a mirrord preview environment when a GitLab merge request is merged?

Give the start job an environment with `on_stop`, and give the stop job `environment:action: stop` with the same rules. Add `auto_stop_in` and a preview TTL as a second guard.

### Why does my GitLab merge request pipeline not see my CI/CD variables?

The variables are protected, or the pipeline runs in a fork. Clear **Protect variable** on the mirrord variables. See [Cluster access](#cluster-access).

### Do I need to deploy the merge request to staging to test it with mirrord?

No. In flow 1, the service runs in the GitLab runner. In flow 2, only the changed service runs as a preview pod.

### Can I use a self-managed GitLab runner in the cluster?

Yes. The runner needs network access to the Kubernetes API server and the kubeconfig from this guide.

## See also

- [mirrord for CI](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci)
- [Preview Environments](https://metalbear.com/mirrord/docs/use-cases/preview-environments)
- [Preview Environments in CI](preview-environments-in-ci.md)
- [Security](https://metalbear.com/mirrord/docs/managing-mirrord/security)
- [Filtering Incoming Traffic](https://metalbear.com/mirrord/docs/using-mirrord/incoming-traffic/filter-incoming-traffic)
- [Header Propagation](https://metalbear.com/mirrord/docs/sharing-the-cluster/header-propagation)
