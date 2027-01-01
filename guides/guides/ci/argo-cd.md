---
title: Argo CD
description: Use an Argo CD ApplicationSet to start a mirrord preview environment for each pull request. Each preview is one pod in your staging cluster, not a copy of the entire stack.
tags:
  - enterprise
---

# Argo CD

Many teams use an Argo CD ApplicationSet to deploy a copy of the app for each pull request, so that reviewers can try the change before the merge. Each copy needs its own databases, queues, and other services, and its databases need test data. Each copy takes time to spin up, costs money while it runs, and is different from staging.

With mirrord, a pull request does not need a copy of the stack. mirrord deploys only the changed service, as one preview pod in the staging cluster that you already have. The preview pod uses the real databases, queues, and other services of staging. When a request carries the session key of the pull request, mirrord sends it to the preview pod. A pull request gets no URL of its own: reviewers use the staging URL and add the header, for example with the mirrord Browser Extension. All other traffic goes to staging as usual, so other users and other pull requests do not see the change.

This guide keeps the ApplicationSet. For each pull request, the ApplicationSet still makes an Argo CD Application. But the Application does not deploy a copy of the stack. Its hook Jobs run `mirrord preview start`, which deploys the preview pod, and `mirrord preview stop`, which removes the pod when the pull request closes.

Use this guide when your CI system has no access to the cluster, and only Argo CD changes the cluster. If your CI system can reach the cluster, start the preview from CI instead. That setup is simpler. See [Preview Environments in CI](preview-environments-in-ci.md).

![Without mirrord, each pull request spins up its own copy of the stack. With mirrord, the ApplicationSet starts one thin preview pod for each pull request in the shared staging cluster.](../.gitbook/assets/ci-argo-cd-why.svg)

## How it works

Each pull request gets a preview pod in `staging`. The pod runs the image of the pull request with the pod spec of `deployment/orders`. It takes only the requests that carry `baggage: mirrord-session=<key>`. The CI system builds and pushes the image, and posts a comment on the pull request. Argo CD runs `mirrord preview start` on each new commit, and `mirrord preview stop` when the pull request closes.

![The ApplicationSet and hook Jobs start and stop a preview pod for each pull request](../.gitbook/assets/ci-argo-cd-preview-flow.svg)

The CI system needs no cluster credentials. Only the hook Jobs talk to the operator, and they run in the cluster.

## Prerequisites

- **mirrord operator 3.224.0 or later, and the mirrord CLI image 3.272.0 or later.** These are the first versions that have all the features that this guide uses. This guide pins `3.288.0`. Change it to the [latest release](https://github.com/metalbear-co/mirrord/releases).
- **An Enterprise plan** for preview environments.
- **`operator.previewEnv: true`** in the Helm values. This is the default.
- **Argo CD 2.11 or later** for the `PostDelete` hook that stops the preview. In Argo CD 2.10, the `PostDelete` hook does not run for an Application that an ApplicationSet makes ([argo-cd#17181](https://github.com/argoproj/argo-cd/issues/17181)).

## Cluster access

The hook Jobs need a Kubernetes identity with two ClusterRoles that the operator Helm chart creates. A RoleBinding gives `mirrord-operator-ci` only in the namespace of the target. A ClusterRoleBinding gives `mirrord-operator-user-basic`, which has the rules that the CLI needs at the cluster scope. Create the namespace, the ServiceAccount, and the bindings. Do not put these objects in the chart of a per-PR Application. Argo CD deletes them before the `PostDelete` hook runs. This guide uses the namespace `mirrord-previews`. The target `deployment/orders` is in the namespace `staging`.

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
# Lets mirrord-ci start and stop previews only in the namespace of the target.
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: mirrord-ci
  namespace: staging
subjects:
  - kind: ServiceAccount
    name: mirrord-ci
    namespace: mirrord-previews
roleRef:
  kind: ClusterRole
  name: mirrord-operator-ci
  apiGroup: rbac.authorization.k8s.io
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: mirrord-ci-basic
subjects:
  - kind: ServiceAccount
    name: mirrord-ci
    namespace: mirrord-previews
roleRef:
  kind: ClusterRole
  name: mirrord-operator-user-basic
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
```

You can keep these objects in Git and let Argo CD sync them with your platform Application. The hook Jobs use the ServiceAccount through the in-cluster configuration, so they need no kubeconfig and no token.

### What the mirrord-ci ServiceAccount can do

The ServiceAccount cannot edit or delete workloads. In the `staging` namespace, it can steal traffic of a target without a filter, stop the sessions of other users, and start or stop previews. It cannot do these things in other namespaces. A session reads the environment and files of the target.

The ApplicationSet takes the preview chart from the default branch, so a pull request cannot change the Jobs that run as `mirrord-ci`. The pull request controls only the image. The preview pod runs that image with the ServiceAccount and secrets of the target, so give previews only to pull requests that you trust. See [Fork pull requests](#behavior-and-limits).

### The session key

The ApplicationSet and the CI comment step make the key from the name of the source branch. Commit this script as `scripts/branch-key.sh`, and make it executable with `chmod +x`:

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

For example, the branch `feature/Login-Fix` gives the key `feature-login-fix-91a7d8e4`. The ApplicationSet uses the same rule as a Go template, and both must give the same key. Then the same branch name in several repositories gives one key, and one header reaches the previews of all the services in the change.

## Why hook Jobs

The operator copies the preview from the live target, so the Application of a pull request does not deploy the service. It deploys a ConfigMap with the image tag and two hook Jobs:

- A `PostSync` hook Job runs `mirrord preview start` after all resources of the Application are healthy.
- A `PostDelete` hook Job runs `mirrord preview stop` after Argo CD deletes the resources of the Application. This needs Argo CD 2.11 or later.

Each new commit changes the ConfigMap, so the Application becomes OutOfSync and automated sync runs the hook again.

## 1. Add the preview chart to the repository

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

`idle.sleep_after_secs` scales an idle preview pod to zero, and the next request with the header starts it again. mirrord holds that request for `idle.wake_timeout_secs`, 90 seconds by default. If the image pull on a new node takes longer, raise this value. See [Auto Scaling Idle Mode](https://metalbear.com/mirrord/docs/use-cases/preview-environments#auto-scaling-idle-mode). Do not set `idle.start_idle`. With it, `mirrord preview start` returns before the pod runs, so a bad image does not fail the Job. Do not write a fixed key in the filter, because all pull requests share this file.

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

## 2. Store the GitHub token for the generator

The pull request generator reads pull requests through the GitHub API. Create a fine-grained token for the `orders` repository with only these permissions:

- **Pull requests:** Read-only
- **Metadata:** Read-only

Store the token in the Argo CD namespace. `read -s` keeps the token out of your shell history:

```bash
read -rs TOKEN
kubectl -n argocd create secret generic github-token --from-literal=token="$TOKEN"
unset TOKEN
```

You can also use a GitHub App. Set `appSecretName` in the generator in place of `tokenRef`.

## 3. Create the AppProject and the ApplicationSet

A pod in `mirrord-previews` can use the `mirrord-ci` ServiceAccount. Create an Argo CD project that can deploy only the preview chart to `mirrord-previews`, and only ConfigMaps and Jobs:

```yaml
apiVersion: argoproj.io/v1alpha1
kind: AppProject
metadata:
  name: orders-previews
  namespace: argocd
spec:
  sourceRepos:
    - https://github.com/my-org/orders.git
  destinations:
    - server: https://kubernetes.default.svc
      namespace: mirrord-previews
  clusterResourceWhitelist: []
  namespaceResourceWhitelist:
    - group: ""
      kind: ConfigMap
    - group: batch
      kind: Job
```

Do not let other Argo CD projects or users deploy to `mirrord-previews`.

Then create the ApplicationSet:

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
      project: orders-previews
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

- **Trust.** The preview pod gets the ServiceAccount and secrets of the `orders` pod. See [What the mirrord-ci ServiceAccount can do](#what-the-mirrord-ci-serviceaccount-can-do).
- **Webhook.** Without webhooks, the controller polls every `requeueAfterSeconds`. To react at once, configure the ApplicationSet webhook, and enable the GitHub **Pull requests** event.
- **Slow image builds.** If the build takes longer than the retries, run `argocd app sync orders-pr-<number>` after the image is in the registry.
- **Cleanup.** When the pull request closes or loses the label, the ApplicationSet controller deletes the Application, and the `PostDelete` hook stops the preview.
- **Other providers.** The generator also supports GitLab, Gitea, Bitbucket Server, Bitbucket Cloud, and Azure DevOps. Replace the `github` block, the token Secret, and `repoURL`. Check that your provider gives `number`, `branch`, and `head_short_sha`. Bitbucket does not support the `labels` filter. For GitLab, set `pullRequestState: opened`, or the previews of merged and closed merge requests do not stop. See the [pull request generator](https://argo-cd.readthedocs.io/en/stable/operator-manual/applicationset/Generators-Pull-Request/).

## 4. Build the image and comment on the pull request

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
    # GITHUB_TOKEN cannot push packages for a pull request from a fork or from Dependabot.
    if: github.event.pull_request.head.repo.full_name == github.repository && github.actor != 'dependabot[bot]'
    steps:
      - uses: actions/checkout@v4
        with:
          ref: ${{ github.event.pull_request.head.sha }}

      - name: Build and push the image
        env:
          GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}
        run: |
          TAG="preview-pr-${PR}-${HEAD_SHA::8}"
          echo "$GH_TOKEN" | docker login ghcr.io -u "${{ github.actor }}" --password-stdin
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

          The preview stops 24 hours after the last commit. To start it again, sync \`orders-pr-${PR}\` in Argo CD.
          EOF
          )
          # --paginate reads all pages of comments. Keep the first comment of this workflow that it finds.
          IDS=$(gh api --paginate "repos/${{ github.repository }}/issues/${PR}/comments" \
            --jq '.[] | select(.user.login == "github-actions[bot]" and (.body | startswith("## mirrord Preview Environment"))) | .id')
          ID=${IDS%%$'\n'*}
          if [ -n "$ID" ]; then
            gh api -X PATCH "repos/${{ github.repository }}/issues/comments/${ID}" -f body="$BODY"
          else
            gh pr comment "$PR" --body "$BODY"
          fi
```

The workflow posts the comment when the image is in the registry. Argo CD starts the preview of the new commit later, after it finds the new commit and the `PostSync` hook ends. Until then, the header reaches the preview of the previous commit, or the deployed service on the first commit. Check the Application in Argo CD before you test a new commit.

Push the preview image to the registry and repository that `deployment/orders` already pulls from. The preview pod uses the pull credentials of the target, and by default the operator sets `imagePullPolicy: Always`. A new `ghcr.io` package that a workflow creates is private at first. Pull requests from forks get no image, so do not add the `preview` label to them. Only users with the Triage role or higher can add a label, so the label filter keeps fork pull requests out.

## Behavior and limits

- **The label is not an approval of each commit.** After a user adds the `preview` label, each later push to the pull request runs in a preview with the ServiceAccount and secrets of the target. This is the intended use for branches of the repository, because their authors already have write access.
- **Fork pull requests.** The key comes only from the branch name. A fork branch with the same name as an internal branch gets the same key, so its `PostSync` hook replaces the internal preview and its `PostDelete` hook stops it. Keep the `preview` label filter on a repository that takes pull requests from forks.
- **Two pull requests from one branch.** Two pull requests from the same branch, for example to two base branches, get the same key. They share one preview, and when one of them closes, its `PostDelete` hook stops the preview of the other.
- **Preview readiness.** Preview pods never become `Ready`, so the target's Service does not send unfiltered traffic to them. A Service with `publishNotReadyAddresses: true` sends traffic to them.
- **Close during the start.** If the pull request closes while the start Job runs, the `PostDelete` hook can run before the preview exists. Then the TTL stops the preview.
- **TTL.** The `ttl_mins` value stops a preview if the `PostDelete` hook does not run. It also stops the preview of a pull request with no new commits. Sync the Application again to start it again.

## Troubleshooting

| Symptom | Cause and fix |
|---------|---------------|
| The start Job log shows `ErrImagePull` for the preview pod | The image is not in the registry yet, or the cluster cannot pull it. Check the tag (8 characters of the head SHA). Push to the repository the target pulls from. After the retries end, run `argocd app sync`. |
| The Application of a closed pull request stays with `DeletionError` | The `PostDelete` hook failed. Read the Job logs with `kubectl -n mirrord-previews logs job/orders-pr-<number>-stop`. Check the `mirrord-ci` ServiceAccount and its binding. The hook also fails if `deployment/orders` no longer exists, because `-t` looks up the target. Then the TTL removes the preview. To delete the Application, remove its finalizer: `kubectl -n argocd patch application orders-pr-<number> --type json -p '[{"op":"remove","path":"/metadata/finalizers"}]'`. |
| The preview of a closed pull request stays for some minutes | The start Job failed and its sync is still in retry. Argo CD deletes the Application, and runs the `PostDelete` hook, only after the retries end. Run `argocd app terminate-op orders-pr-<number>` to stop the retries. |
| A new commit does not start a new preview | A sync of the earlier commit is still in retry. Wait for it to end, or run `argocd app terminate-op orders-pr-<number>`. |
| Requests with the header reach the normal `orders` pods | The header value must match the key exactly. Check `mirrord preview status -n staging`. Make sure the services between the caller and `orders` [propagate the header](preview-environments-in-ci.md#header-propagation-for-backend-testing). |

For other errors, see [Common Issues](https://metalbear.com/mirrord/docs/faq/troubleshooting/common-issues).

## Frequently asked questions

### Does Argo CD undo mirrord sessions in staging?

Not for preview environments, steal, or mirror. See [Does mirrord support clusters that Argo CD manages?](https://metalbear.com/mirrord/docs/faq/limitations#does-mirrord-support-clusters-that-argo-cd-manages)

### Can Argo CD create a mirrord preview environment for each pull request?

Yes. An ApplicationSet with the pull request generator creates one Application for each pull request. Hook Jobs in that Application run `mirrord preview start` and `mirrord preview stop`.

### Is there a container image with the mirrord CLI?

Yes. Each mirrord release publishes `ghcr.io/metalbear-co/mirrord-cli:<version>`. Pin the version that matches your operator.

### Why does the CI system build the image instead of Argo CD?

Argo CD deploys manifests and does not build images. The preview needs an image in a registry that the cluster can pull from.

### Does this work with GitLab or Bitbucket instead of GitHub?

Yes. Replace the `github` block in the ApplicationSet, and post the comment from your CI system. For GitLab, set `pullRequestState: opened`. Bitbucket does not support the `labels` filter.

## See also

- [mirrord for CI](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci)
- [Preview Environments](https://metalbear.com/mirrord/docs/use-cases/preview-environments)
- [Preview Environments in CI](preview-environments-in-ci.md)
- [Security](https://metalbear.com/mirrord/docs/managing-mirrord/security)
- [Filtering Incoming Traffic](https://metalbear.com/mirrord/docs/using-mirrord/incoming-traffic/filter-incoming-traffic)
- [Header Propagation](https://metalbear.com/mirrord/docs/sharing-the-cluster/header-propagation)
- [GitLab CI](gitlab-ci.md)
- [Jenkins](jenkins.md)
