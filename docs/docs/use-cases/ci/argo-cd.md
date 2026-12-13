---
title: Argo CD
description: Use mirrord with Argo CD. Test pull requests against a staging cluster that Argo CD manages, and give each pull request a preview environment.
tags:
  - enterprise
---

# Argo CD

With Argo CD, a common pattern is an ApplicationSet that deploys a copy of the app, and often of its dependencies, for each pull request. Each copy takes time to spin up and costs money to run. With mirrord, all pull requests share the staging cluster that Argo CD already manages. Only the changed service runs on its own: in the CI job for the tests, and in one preview pod for reviewers.

Argo CD is a continuous delivery tool. It does not build code or run tests, but it often manages the staging cluster that your tests and previews use. This guide shows two flows:

1. **Test each pull request against a staging cluster that Argo CD manages.** Your CI system runs `mirrord ci start`. This guide tells you what mirrord changes in the cluster, and which Argo CD settings prevent conflicts between Argo CD and the operator.
2. **A preview environment for each pull request.** An ApplicationSet with the pull request generator makes one Argo CD Application for each pull request. Hook Jobs in that Application run `mirrord preview start` and `mirrord preview stop`.

![Without mirrord, each pull request spins up its own copy of the stack. With mirrord, pull requests test against the shared staging cluster, and each gets one thin preview pod.](../../.gitbook/assets/ci-argo-cd-why.svg)

## How it works

Argo CD keeps staging equal to Git. mirrord adds sessions next to the staging workloads and does not change the fields that Git sets, with two exceptions: `scale_down` and KEDA trigger changes. For these, if you set `operator.applicationPauseAutoSync` in the Helm values, the operator pauses automated sync and resumes it after the session.

![Argo CD flow 1: the tests send requests with the header, and mirrord sends them to the service on the CI runner](../../.gitbook/assets/ci-argo-cd-flow-1.svg)

For previews, the pull request generator makes one Application for each pull request. Its `PostSync` hook asks the operator for a preview, and its `PostDelete` hook removes the preview.

![Argo CD flow 2: the ApplicationSet and hook Jobs start and stop a preview pod for each pull request](../../.gitbook/assets/ci-argo-cd-flow-2.svg)

## Prerequisites

- **mirrord CLI 3.272.0 or later and mirrord operator 3.224.0 or later.** These are the first versions that have all the features that this guide uses. This guide pins `3.288.0`. Change it to the [latest release](https://github.com/metalbear-co/mirrord/releases).
- **An Enterprise plan** for preview environments and for the CI API key.
- **`operator.previewEnv: true`** in the Helm values, for preview environments. This is the default.
- **Argo CD 2.11 or later** for the `PostDelete` hook that stops the preview. In Argo CD 2.10, the `PostDelete` hook does not run for an Application that an ApplicationSet makes ([argo-cd#17181](https://github.com/argoproj/argo-cd/issues/17181)).

## Cluster access

Each flow needs a Kubernetes identity bound to the `mirrord-operator-ci` ClusterRole, which the operator Helm chart creates. Create the namespace, the ServiceAccount, the bindings, and a token Secret. Do not put these objects in the chart of a per-PR Application. Argo CD deletes them before the `PostDelete` hook runs. This guide uses the namespace `mirrord-previews`. The target `deployment/orders` is in the namespace `staging`.

```yaml
apiVersion: v1
kind: Namespace
metadata:
  name: mirrord-previews
---
apiVersion: v1
kind: ServiceAccount
metadata:
  name: mirrord-ci
  namespace: mirrord-previews
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: mirrord-ci
subjects:
  - kind: ServiceAccount
    name: mirrord-ci
    namespace: mirrord-previews
roleRef:
  kind: ClusterRole
  name: mirrord-operator-ci
  apiGroup: rbac.authorization.k8s.io
---
# Lets the CLI read the target in the staging namespace.
# mirrord-operator-ci does not give access to deployments or pods.
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: mirrord-ci-target
  namespace: staging
rules:
  # For a different target kind, such as a rollout or a statefulset, change this rule.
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
  name: mirrord-ci-target
  namespace: staging
subjects:
  - kind: ServiceAccount
    name: mirrord-ci
    namespace: mirrord-previews
roleRef:
  kind: Role
  name: mirrord-ci-target
  apiGroup: rbac.authorization.k8s.io
---
# A long-lived token. Only the CI system outside the cluster (flow 1) needs it.
apiVersion: v1
kind: Secret
metadata:
  name: mirrord-ci-token
  namespace: mirrord-previews
  annotations:
    kubernetes.io/service-account.name: mirrord-ci
type: kubernetes.io/service-account-token
```

You can keep these objects in Git and let Argo CD sync them with your platform Application.

**Hook Jobs in the cluster (flow 2)** use the ServiceAccount directly through the in-cluster configuration, so they need no kubeconfig.

**A CI runner outside the cluster (flow 1)** needs a kubeconfig. Build it from the token:

```bash
SERVER=$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}')
CA=$(kubectl -n mirrord-previews get secret mirrord-ci-token -o jsonpath='{.data.ca\.crt}')
TOKEN=$(kubectl -n mirrord-previews get secret mirrord-ci-token -o jsonpath='{.data.token}' | base64 -d)

cat > mirrord-ci.kubeconfig <<EOF
apiVersion: v1
kind: Config
clusters:
- name: staging
  cluster:
    server: ${SERVER}
    certificate-authority-data: ${CA}
users:
- name: mirrord-ci
  user:
    token: ${TOKEN}
contexts:
- name: mirrord-ci
  context:
    cluster: staging
    user: mirrord-ci
current-context: mirrord-ci
EOF
```

### What the CI identity can do

The CI identity cannot edit or delete workloads. In all namespaces, it can steal traffic of a target without a filter, stop the sessions of other users, and start or stop previews. A session reads the environment and files of the target. Thus a CI job from a repository branch has the same access as a developer with staging access.

Do not give the credentials to code from outside the repository. GitHub does not pass secrets to workflows of pull requests from forks. Keep this default: use the `pull_request` trigger, not `pull_request_target`. See [Using secrets in GitHub Actions](https://docs.github.com/en/actions/how-tos/write-workflows/choose-what-workflows-do/use-secrets#using-secrets-in-a-workflow).

Store the kubeconfig as a secret in your CI system, not in Argo CD. In GitHub Actions, open **Settings > Secrets and variables > Actions > New repository secret**. Or use the GitHub CLI:

```bash
base64 < mirrord-ci.kubeconfig | tr -d '\n' | gh secret set KUBECONFIG_DATA
```

### The CI API key

With an operator on the Enterprise plan, `mirrord ci` needs a CI API key. For the plans and machine sessions, see [Using mirrord for CI on the Enterprise tier](../mirrord-for-ci.md#using-mirrord-for-ci-on-the-enterprise-tier). Run this command in a terminal:

```bash
mirrord ci api-key
```

If stderr is not a terminal, for example in a script, the command prints nothing. Then set `MIRRORD_PROGRESS_MODE=simple`:

```bash
MIRRORD_PROGRESS_MODE=simple mirrord ci api-key
```

Copy only the line after `mirrord CI API key:`, and save it as the secret `MIRRORD_CI_API_KEY` in your CI system:

```bash
gh secret set MIRRORD_CI_API_KEY
```

The CI job sets `MIRRORD_CI_API_KEY` only when the secret exists, because an empty value is an error. The hook Jobs of flow 2 do not need this key.

### The mirrord CLI

- **In a CI job**, install the CLI with the install script of a release tag, and set `VERSION` to the same release. To check the download against the release checksum, also set `MIRRORD_VERIFY=1`, which needs `unzip`.

  ```bash
  curl -fsSL https://raw.githubusercontent.com/metalbear-co/mirrord/3.288.0/scripts/install.sh | VERSION=3.288.0 bash
  ```

- **In a hook Job**, use the image `ghcr.io/metalbear-co/mirrord-cli:<version>`. Do not use the `latest` tag, because the CLI and operator versions must stay compatible.

### The session key

Both flows make their keys from the name of the source branch. Commit this script as `scripts/branch-key.sh`, and make it executable with `chmod +x`:

```sh
#!/bin/sh
# Prints the mirrord key for a branch name: lowercase letters, digits, and dashes from the first 31 characters, then a dash and 8 characters of the SHA-1 hash of the full name.
# Use ASCII branch names. With other characters, two CI systems can make different keys, for example because of the locale.
NAME=$(printf '%s' "$1" | tr 'A-Z' 'a-z' | sed 's/[^a-z0-9]/-/g' | cut -c1-31 | sed 's/^-*//; s/-*$//')
# A key must not start with a dash. Use "branch" when the name has no letters or digits.
[ -n "$NAME" ] || NAME=branch
HASH=$(printf '%s' "$1" | sha1sum | cut -c1-8)
printf '%s-%s\n' "$NAME" "$HASH"
```

For example, the branch `feature/Login-Fix` gives the key `feature-login-fix-91a7d8e4`. The ApplicationSet in flow 2 uses the same rule as a Go template, and both must give the same key. Then the same branch name in several repositories gives one key, and one header reaches the previews of all the services in the change.

## Flow 1: mirrord on a staging cluster that Argo CD manages

In this flow, the CI system starts the changed service on the runner with `mirrord ci start`. The service takes the test requests that carry its header. The `orders` Deployment in staging keeps all other traffic.

### The mirrord configuration

Commit this file as `.mirrord/mirrord-ci.json`:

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
  }
}
```

mirrord replaces `{{ key }}` with the key that you give to `mirrord ci start -k`. Each pipeline run uses the key `<branch key>-<run ID>`, so two runs do not take each other's requests.

### The CI job

This example uses GitHub Actions. The steps are the same in any CI system. For a full guide to one CI system, see [GitLab CI](gitlab-ci.md) or [Jenkins](jenkins.md).

```yaml
name: mirrord staging tests
on:
  pull_request:
    types: [opened, synchronize, reopened]

concurrency:
  group: mirrord-ci-${{ github.event.pull_request.number }}
  cancel-in-progress: true

jobs:
  test:
    # Workflows of pull requests from forks get no secrets.
    if: github.event.pull_request.head.repo.full_name == github.repository
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4

      # Set the key only if the secret exists. An empty MIRRORD_CI_API_KEY is an error,
      # and the Free and Team plans need no key.
      - name: Set the CI API key
        env:
          KEY: ${{ secrets.MIRRORD_CI_API_KEY }}
        run: |
          if [ -n "$KEY" ]; then
            echo "MIRRORD_CI_API_KEY=$KEY" >> "$GITHUB_ENV"
          fi

      - name: Make the session key
        env:
          HEAD_REF: ${{ github.head_ref }}
        run: echo "CI_KEY=$(./scripts/branch-key.sh "$HEAD_REF")-${GITHUB_RUN_ID}" >> "$GITHUB_ENV"

      - name: Configure cluster access
        env:
          KUBECONFIG_DATA: ${{ secrets.KUBECONFIG_DATA }}
        run: |
          echo "$KUBECONFIG_DATA" | base64 -d > "$RUNNER_TEMP/kubeconfig"
          echo "KUBECONFIG=$RUNNER_TEMP/kubeconfig" >> "$GITHUB_ENV"

      - name: Install mirrord
        run: curl -fsSL https://raw.githubusercontent.com/metalbear-co/mirrord/3.288.0/scripts/install.sh | VERSION=3.288.0 bash

      - name: Start the service with mirrord
        run: |
          npm ci
          mirrord ci start -f .mirrord/mirrord-ci.json -k "$CI_KEY" node server.js
          # mirrord ci start returns before the service listens. Until then, the deployed orders answers the requests.
          # Wait until the local service listens on its port (8080 in this example).
          for i in $(seq 1 60); do
            curl -fs http://localhost:8080/healthz > /dev/null 2>&1 && break
            sleep 2
          done
          # Fail here if the service did not start.
          curl -fsS http://localhost:8080/healthz > /dev/null

      - name: Run the tests against staging
        env:
          BASE_URL: https://orders.staging.example.com
          TEST_HEADER: "baggage: mirrord-session=${{ env.CI_KEY }}"
        run: ./scripts/test.sh

      - name: Stop mirrord
        if: always()
        run: mirrord ci stop
```

Use the port and the health path of your service. The tests send their requests to the staging address of `orders`, for example the staging Ingress. In `scripts/test.sh`, add the header to every call:

```bash
curl -fsS -H "$TEST_HEADER" "$BASE_URL/orders/42"
```

The Ingress, any proxy in front of `orders`, and the services between them must forward the `baggage` header. See [Header Propagation](../../sharing-the-cluster/header-propagation.md).

### What mirrord changes in the cluster

Argo CD reverts only the fields that Git sets. Steal, mirror, previews, and queue splitting do not change these fields, so they need no Argo CD changes. These features can conflict with Argo CD:

- **`copy_target` with `scale_down`** sets `spec.replicas` of the target to 0. With `selfHeal`, Argo CD sets the replicas back to the value in Git.
- **Queue splitting with KEDA.** With `operator.manageKedaScaledObjects`, the operator changes the triggers of the `ScaledObject`. This conflicts if Argo CD deploys the `ScaledObject`.
- **`copy_target` with label tracking.** The copy pod gets the labels of the target's pod template and has no owner. With label tracking, Argo CD can prune the copy pod, and the session fails with `copied pod is being deleted`. Use annotation tracking, the default in Argo CD 3.0 and later, or remove the `app.kubernetes.io/instance` label from pod templates.

### Let the operator pause Argo CD

For the `scale_down` and KEDA conflicts, set `operator.applicationPauseAutoSync` in the operator Helm values:

```yaml
operator:
  applicationPauseAutoSync: true
```

During such a session, the operator removes `syncPolicy.automated` from the Applications that deploy the workload, and from their parent Applications. It puts the setting back when the session ends. Git changes to a paused Application wait until then, so a long `scale_down` session blocks deploys of that Application.

{% hint style="warning" %}
If the operator runs with `namespaced: true`, add the Argo CD namespace to `allowedNamespaces`. Otherwise the operator cannot find the Applications.
{% endhint %}

If an ApplicationSet generates the staging Application, its controller resets `syncPolicy` and removes the two annotations that store the pause state. Without them, the operator cannot resume automated sync. Tell the controller to ignore `syncPolicy` and to keep the annotations:

```yaml
apiVersion: argoproj.io/v1alpha1
kind: ApplicationSet
metadata:
  name: staging
  namespace: argocd
spec:
  preservedFields:
    annotations:
      - operator.metalbear.co/suspended_by
      - operator.metalbear.co/stashed_automated
  ignoreApplicationDifferences:
    - jsonPointers:
        - /spec/syncPolicy
  # generators and template as before
```

### ignoreDifferences, only for a real difference

Add `ignoreDifferences` only when Argo CD shows a field as OutOfSync. This can be the replicas, if you do not use `applicationPauseAutoSync`. It can also be the `kube.kubernetes.io/restartedAt` pod template annotation that queue splitting adds to restart old pods.

```yaml
apiVersion: argoproj.io/v1alpha1
kind: Application
metadata:
  name: orders-staging
  namespace: argocd
spec:
  ignoreDifferences:
    - group: apps
      kind: Deployment
      name: orders
      namespace: staging
      jsonPointers:
        # Argo CD then also ignores replica changes in Git.
        - /spec/replicas
        - /spec/template/metadata/annotations/kube.kubernetes.io~1restartedAt
  syncPolicy:
    automated:
      prune: true
      selfHeal: true
    syncOptions:
      # Without this option, a sync sets the replicas back.
      - RespectIgnoreDifferences=true
```

## Flow 2: A preview environment for each pull request

In this flow, each pull request gets a preview pod in `staging`. The pod runs the image of the pull request with the pod spec of `deployment/orders`. It takes only the requests that carry `baggage: mirrord-session=<key>`. The CI system builds and pushes the image, and posts a comment on the pull request. Argo CD runs `mirrord preview start` on each new commit, and `mirrord preview stop` when the pull request closes.

### Why hook Jobs

The operator copies the preview from the live target, so the Application of a pull request does not deploy the service. It deploys a ConfigMap with the image tag and two hook Jobs:

- A `PostSync` hook Job runs `mirrord preview start` after all resources of the Application are healthy.
- A `PostDelete` hook Job runs `mirrord preview stop` after Argo CD deletes the resources of the Application. This needs Argo CD 2.11 or later.

The Jobs run as the `mirrord-ci` ServiceAccount, so they need no kubeconfig. Each new commit changes the ConfigMap, so the Application becomes OutOfSync and automated sync runs the hook again.

### 1. Add the preview chart to the repository

Add a small Helm chart at `deploy/mirrord-preview/` in the application repository, and merge it to the default branch. The ApplicationSet uses the chart from that branch, so a pull request cannot change the Jobs that run as `mirrord-ci`.

`deploy/mirrord-preview/Chart.yaml`:

```yaml
apiVersion: v2
name: mirrord-preview
version: 0.1.0
```

`deploy/mirrord-preview/mirrord.json`:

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

`idle.sleep_after_secs` scales an idle preview pod to zero, and the next request with the header starts it again. See [Auto Scaling Idle Mode](../preview-environments.md#auto-scaling-idle-mode). Do not set `idle.start_idle`. With it, `mirrord preview start` returns before the pod runs, so a bad image does not fail the Job. Do not write a fixed key in the filter, because all pull requests share this file.

`deploy/mirrord-preview/templates/preview.yaml`:

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: {{ .Release.Name }}-config
data:
  image: {{ .Values.image | quote }}
  mirrord.json: |
{{ .Files.Get "mirrord.json" | indent 4 }}
---
apiVersion: batch/v1
kind: Job
metadata:
  name: {{ .Release.Name }}-start
  annotations:
    argocd.argoproj.io/hook: PostSync
    argocd.argoproj.io/hook-delete-policy: BeforeHookCreation
spec:
  backoffLimit: 2
  template:
    spec:
      serviceAccountName: mirrord-ci
      restartPolicy: Never
      containers:
        - name: mirrord
          image: ghcr.io/metalbear-co/mirrord-cli:3.288.0
          env:
            # Writes each step to the Job log. Without it, the CLI in a pod prints nothing when it succeeds.
            - name: MIRRORD_PROGRESS_MODE
              value: simple
          command: ["mirrord"]
          args:
            - preview
            - start
            - -f
            - /config/mirrord.json
            - -i
            - {{ .Values.image | quote }}
            - -k
            - {{ .Values.key | quote }}
            - --timeout
            - "600"
          volumeMounts:
            - name: config
              mountPath: /config
      volumes:
        - name: config
          configMap:
            name: {{ .Release.Name }}-config
---
apiVersion: batch/v1
kind: Job
metadata:
  name: {{ .Release.Name }}-stop
  annotations:
    argocd.argoproj.io/hook: PostDelete
    argocd.argoproj.io/hook-delete-policy: HookSucceeded
spec:
  backoffLimit: 2
  template:
    spec:
      serviceAccountName: mirrord-ci
      restartPolicy: Never
      containers:
        - name: mirrord
          image: ghcr.io/metalbear-co/mirrord-cli:3.288.0
          env:
            - name: MIRRORD_PROGRESS_MODE
              value: simple
          command: ["sh", "-c"]
          args:
            - |
              STATUS=0
              # -t stops only the preview of this target. Other repositories can have previews with the same key.
              OUT=$(mirrord preview stop -k {{ .Values.key | quote }} -t deployment/orders -n staging 2>&1) || STATUS=$?
              echo "$OUT"
              # Fail the Job, except when the preview is already gone.
              # A failed PostDelete hook leaves the Application with a DeletionError condition.
              [ "$STATUS" -eq 0 ] || echo "$OUT" | grep -q "No preview sessions found"
```

### 2. Store the GitHub token for the generator

The pull request generator reads pull requests through the GitHub API. Create a token that can read the repository's pull requests, and store it in the Argo CD namespace:

```bash
kubectl -n argocd create secret generic github-token --from-literal=token=<token>
```

### 3. Create the ApplicationSet

```yaml
apiVersion: argoproj.io/v1alpha1
kind: ApplicationSet
metadata:
  name: orders-previews
  namespace: argocd
spec:
  goTemplate: true
  goTemplateOptions: ["missingkey=error"]
  generators:
    - pullRequest:
        github:
          owner: my-org
          repo: orders
          tokenRef:
            secretName: github-token
            key: token
          # Only pull requests with this label get a preview. Keep this filter if the repository
          # takes pull requests from forks: a fork branch with the name of an internal branch gets
          # the same key, and its hooks replace and then stop the internal preview.
          labels:
            - preview
        requeueAfterSeconds: 300
  template:
    metadata:
      name: 'orders-pr-{{.number}}'
      finalizers:
        - resources-finalizer.argocd.argoproj.io
    spec:
      project: default
      source:
        repoURL: https://github.com/my-org/orders.git
        targetRevision: main
        path: deploy/mirrord-preview
        helm:
          parameters:
            # The same rule as scripts/branch-key.sh. Do not use branch_slug, which uses a different rule.
            - name: key
              value: '{{ printf "%s-%s" (regexReplaceAll "[^a-z0-9]" (lower .branch) "-" | trunc 31 | trimAll "-" | default "branch") (sha1sum .branch | trunc 8) }}'
            # head_short_sha has 8 characters. The CI system must push the same tag.
            - name: image
              value: 'ghcr.io/my-org/orders:preview-pr-{{.number}}-{{.head_short_sha}}'
      destination:
        server: https://kubernetes.default.svc
        namespace: mirrord-previews
      syncPolicy:
        automated:
          prune: true
        # If the image is not in the registry yet, the start Job fails. The retries run it again for at least 12 minutes.
        retry:
          limit: 5
          backoff:
            duration: 30s
            factor: 2
            maxDuration: 5m
```

- **Trust.** The preview pod gets the ServiceAccount and secrets of the `orders` pod. See [What the CI identity can do](#what-the-ci-identity-can-do).
- **Webhook.** Without webhooks, the controller polls every `requeueAfterSeconds`. To react at once, configure the ApplicationSet webhook, and enable the GitHub **Pull requests** event.
- **Slow image builds.** If the build takes longer than the retries, run `argocd app sync orders-pr-<number>` after the image is in the registry.
- **Cleanup.** When the pull request closes or loses the label, the ApplicationSet controller deletes the Application, and the `PostDelete` hook stops the preview.
- **Other providers.** The generator also supports GitLab, Gitea, Bitbucket Server, Bitbucket Cloud, and Azure DevOps. Replace the `github` block, the token Secret, and `repoURL`. Check that your provider gives `number`, `branch`, and `head_short_sha`. Bitbucket does not support the `labels` filter. For GitLab, set `pullRequestState: opened`, or the previews of merged and closed merge requests do not stop. See the [pull request generator](https://argo-cd.readthedocs.io/en/stable/operator-manual/applicationset/Generators-Pull-Request/).

### 4. Build the image and comment on the pull request

The CI system builds the image with the tag that the ApplicationSet expects. In a `pull_request` workflow, `GITHUB_SHA` is the merge commit, so use the head commit of the pull request.

```yaml
name: mirrord preview image
on:
  pull_request:
    types: [opened, synchronize, reopened]

concurrency:
  group: mirrord-preview-${{ github.event.pull_request.number }}
  cancel-in-progress: true

permissions:
  contents: read
  packages: write
  pull-requests: write

jobs:
  image:
    runs-on: ubuntu-latest
    env:
      PR: ${{ github.event.pull_request.number }}
      HEAD_SHA: ${{ github.event.pull_request.head.sha }}
      HEAD_REF: ${{ github.head_ref }}
    # GITHUB_TOKEN cannot push packages for a pull request from a fork.
    if: github.event.pull_request.head.repo.full_name == github.repository
    steps:
      - uses: actions/checkout@v4
        with:
          ref: ${{ github.event.pull_request.head.sha }}

      - name: Build and push the image
        run: |
          TAG="preview-pr-${PR}-${HEAD_SHA::8}"
          echo "${{ secrets.GITHUB_TOKEN }}" | docker login ghcr.io -u "${{ github.actor }}" --password-stdin
          docker build -t "ghcr.io/my-org/orders:${TAG}" .
          docker push "ghcr.io/my-org/orders:${TAG}"

      - name: Post or update the preview comment
        env:
          GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}
        run: |
          KEY=$(./scripts/branch-key.sh "$HEAD_REF")
          BODY=$(cat <<EOF
          ## mirrord Preview Environment

          | Field | Value |
          |-------|-------|
          | Key | \`${KEY}\` |
          | Header | \`baggage: mirrord-session=${KEY}\` |
          | Commit | \`${HEAD_SHA::8}\` |

          Send the header with the [mirrord Browser Extension](https://metalbear.com/mirrord/docs/using-mirrord/incoming-traffic/debug-from-browser), or with:
          \`curl -H "baggage: mirrord-session=${KEY}" https://orders.staging.example.com/\`
          EOF
          )
          # --paginate reads all pages of comments. Keep the first ID that it finds.
          IDS=$(gh api --paginate "repos/${{ github.repository }}/issues/${PR}/comments" \
            --jq '.[] | select(.body | startswith("## mirrord Preview Environment")) | .id')
          ID=${IDS%%$'\n'*}
          if [ -n "$ID" ]; then
            gh api -X PATCH "repos/${{ github.repository }}/issues/comments/${ID}" -f body="$BODY"
          else
            gh pr comment "$PR" --body "$BODY"
          fi
```

Push the preview image to the registry and repository that `deployment/orders` already pulls from. The preview pod uses the pull credentials of the target, and by default the operator sets `imagePullPolicy: Always`. A new `ghcr.io` package that a workflow creates is private at first. Pull requests from forks get no image, so do not add the `preview` label to them. Only users with the Triage role or higher can add a label, so the label filter keeps fork pull requests out.

## Behavior and limits

- **Fork pull requests.** The key comes only from the branch name. A fork branch with the same name as an internal branch gets the same key, so its `PostSync` hook replaces the internal preview and its `PostDelete` hook stops it. Keep the `preview` label filter on a repository that takes pull requests from forks.
- **Preview readiness.** Preview pods never become `Ready`, so the target's Service does not send unfiltered traffic to them. A Service with `publishNotReadyAddresses: true` sends traffic to them.
- **TTL.** The `ttl_mins` value stops a preview if the `PostDelete` hook does not run. It also stops the preview of a pull request with no new commits. Sync the Application again to start it again.

## Troubleshooting

| Symptom | Cause and fix |
|---------|---------------|
| The target scales back up during a `scale_down` session | Argo CD self-heal set `spec.replicas` back. Set `operator.applicationPauseAutoSync: true`. If an ApplicationSet generates the Application, add `ignoreApplicationDifferences` for `/spec/syncPolicy`, and keep the operator annotations with `preservedFields`. |
| The start Job log shows `ErrImagePull` for the preview pod | The image is not in the registry yet, or the cluster cannot pull it. Check the tag (8 characters of the head SHA). Push to the repository the target pulls from. After the retries end, run `argocd app sync`. |
| The Application of a closed pull request stays with `DeletionError` | The `PostDelete` hook failed. Read the Job logs with `kubectl -n mirrord-previews logs job/orders-pr-<number>-stop`. Check the `mirrord-ci` ServiceAccount and its binding. |
| A new commit does not start a new preview | A sync of the earlier commit is still in retry. Wait for it to end, or run `argocd app terminate-op orders-pr-<number>`. |
| Requests with the header reach the normal `orders` pods | The header value must match the key exactly. Check `mirrord preview status -n staging`. Make sure the services between the caller and `orders` [propagate the header](../preview-environments-in-ci.md#header-propagation-for-backend-testing). |

For other errors, see [Common Issues](../../troubleshooting/common-issues.md).

## Frequently asked questions

### Does Argo CD self-heal undo mirrord sessions?

Not for normal steal or mirror sessions. Only `copy_target` with `scale_down` and KEDA trigger changes conflict with self-heal. Set `operator.applicationPauseAutoSync` to let the operator pause automated sync during those sessions.

### Do I need ignoreDifferences to use mirrord with Argo CD?

Usually not. Add `ignoreDifferences` only for a field that Argo CD shows as OutOfSync.

### Can Argo CD create a mirrord preview environment for each pull request?

Yes. An ApplicationSet with the pull request generator creates one Application for each pull request. Hook Jobs in that Application run `mirrord preview start` and `mirrord preview stop`.

### Is there a container image with the mirrord CLI?

Yes. Each mirrord release publishes `ghcr.io/metalbear-co/mirrord-cli:<version>`. Pin the version that matches your operator.

### Why does the CI system build the image instead of Argo CD?

Argo CD deploys manifests and does not build images. The preview needs an image in a registry that the cluster can pull from.

### Does this work with GitLab or Bitbucket instead of GitHub?

Yes. Replace the `github` block in the ApplicationSet, and post the comment from your CI system. For GitLab, set `pullRequestState: opened`. Bitbucket does not support the `labels` filter.

## See also

- [mirrord for CI](../mirrord-for-ci.md)
- [Preview Environments](../preview-environments.md)
- [Preview Environments in CI](../preview-environments-in-ci.md)
- [Security](../../managing-mirrord/security.md)
- [Filtering Incoming Traffic](../../using-mirrord/incoming-traffic/filter-incoming-traffic.md)
- [Header Propagation](../../sharing-the-cluster/header-propagation.md)
- [Queue Splitting](../../sharing-the-cluster/queue-splitting.md)
- [Copy Target](../../using-mirrord/copy-target.md)
