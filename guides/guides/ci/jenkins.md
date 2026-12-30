---
title: Jenkins
description: Use mirrord in Jenkins to test each pull request against staging and to start a preview environment for each pull request.
tags:
  - enterprise
---

# Jenkins

Many teams test each pull request in its own environment: a copy of the services, queues, and databases that the change uses. Each copy takes time to spin up and costs money to run. With mirrord, all pull requests share your staging cluster. Only the changed service runs on its own: in the CI job for the tests, and in one preview pod for reviewers.

This guide shows how to use mirrord in a Jenkins Multibranch Pipeline. You get two flows, each with a declarative `Jenkinsfile` that you can copy:

1. Each pull request runs its tests against the real staging cluster, without a deploy.
2. Each pull request gets a preview environment that reviewers open with one header.

![Without mirrord, each pull request spins up its own copy of the stack. With mirrord, pull requests test against the shared staging cluster, and each gets one thin preview pod.](../.gitbook/assets/ci-jenkins-why.svg)

{% hint style="info" %}
The setup in this guide needs the mirrord operator. Flow 2 (preview environments) also needs the **Enterprise** plan.
{% endhint %}

## How it works

In flow 1, `mirrord ci start` runs the service on the Jenkins agent. It connects the service to the same service in staging, `orders`, which mirrord calls the target. The tests send requests to the staging service with the `baggage` header, and mirrord sends only those requests to the agent. All other requests continue to the staging pods. The service on the agent reads files, environment, and outgoing connections from the cluster, so it talks to the real staging dependencies.

![Jenkins flow 1: the tests send requests with the header, and mirrord sends them to the service on the Jenkins agent](../.gitbook/assets/ci-jenkins-flow-1.svg)

In flow 2, `mirrord preview start` asks the operator for a preview pod. The preview pod is a copy of the target pod spec with the new image. The pod stays after the build ends, and the operator sends it the requests whose `baggage` header has the key. The cleanup job and the TTL remove it.

![Jenkins flow 2: the pipeline starts a preview pod for each pull request, and the cleanup job removes it](../.gitbook/assets/ci-jenkins-flow-2.svg)

## Prerequisites

- A Jenkins controller with these plugins:
  - [Pipeline](https://plugins.jenkins.io/workflow-aggregator/) and [Pipeline: Multibranch](https://plugins.jenkins.io/workflow-multibranch/).
  - [GitHub Branch Source](https://plugins.jenkins.io/github-branch-source/), for pull request discovery.
  - [Credentials Binding](https://plugins.jenkins.io/credentials-binding/), for `withCredentials`.
- A Linux agent (x86_64 or aarch64) with `curl`, `jq`, `git`, and, for flow 2, `docker`. The agent also needs the toolchain of your service. The example service is in Go, so the agent needs Go and a C compiler such as `gcc`.
- mirrord CLI `3.272.0` or later and mirrord operator `3.224.0` or later. These are the first versions that have all the features that this guide uses. This guide pins `3.288.0`. Change it to the [latest release](https://github.com/metalbear-co/mirrord/releases).
- A Multibranch Pipeline job that uses the GitHub Branch Source, with the **Discover pull requests from origin** behavior. Remove the **Discover pull requests from forks** behavior, which a new GitHub source adds by default. See step 4 in [Cluster access](#cluster-access).
- For flow 2: `operator.previewEnv` set to `true` in the Helm values. This is the default. See [Preview Environments](https://metalbear.com/mirrord/docs/use-cases/preview-environments).

Configure a GitHub webhook to Jenkins, or Jenkins finds new pull requests only when it scans the repository. See the [Multibranch Pipeline documentation](https://www.jenkins.io/doc/book/pipeline/multibranch/).

## Cluster access

The Jenkins job needs a kubeconfig. The mirrord operator Helm chart includes the `mirrord-operator-ci` ClusterRole for machine sessions in CI, such as `mirrord ci` and `mirrord preview`. See [Security](https://metalbear.com/mirrord/docs/managing-mirrord/security).

### 1. Create a ServiceAccount, bind the role, and get a token

Apply these objects to the staging cluster:

```yaml
# The identity that Jenkins authenticates as.
apiVersion: v1
kind: ServiceAccount
metadata:
  name: jenkins-ci
  namespace: staging
---
# Grants that identity the operator chart's CI role.
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: jenkins-ci-mirrord
subjects:
  - kind: ServiceAccount
    name: jenkins-ci
    namespace: staging
roleRef:
  kind: ClusterRole
  name: mirrord-operator-ci
  apiGroup: rbac.authorization.k8s.io
---
# The operator checks that the caller can get the target.
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: jenkins-ci-targets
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
  name: jenkins-ci-targets
  namespace: staging
subjects:
  - kind: ServiceAccount
    name: jenkins-ci
    namespace: staging
roleRef:
  kind: Role
  name: jenkins-ci-targets
  apiGroup: rbac.authorization.k8s.io
---
# A long-lived token for the ServiceAccount.
apiVersion: v1
kind: Secret
metadata:
  name: jenkins-ci-token
  namespace: staging
  annotations:
    kubernetes.io/service-account.name: jenkins-ci
type: kubernetes.io/service-account-token
```

### 2. Make a kubeconfig from the token

```bash
SERVER=$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}')
CA=$(kubectl -n staging get secret jenkins-ci-token -o jsonpath='{.data.ca\.crt}')
TOKEN=$(kubectl -n staging get secret jenkins-ci-token -o jsonpath='{.data.token}' | base64 -d)

cat > jenkins-ci.kubeconfig <<EOF
apiVersion: v1
kind: Config
clusters:
- name: staging
  cluster:
    server: ${SERVER}
    certificate-authority-data: ${CA}
users:
- name: jenkins-ci
  user:
    token: ${TOKEN}
contexts:
- name: jenkins-ci
  context:
    cluster: staging
    user: jenkins-ci
    namespace: staging
current-context: jenkins-ci
EOF
```

### 3. Store the credentials in Jenkins

Add each credential in **Manage Jenkins > Credentials > System > Global credentials (unrestricted) > Add Credentials**. Use the **ID** values below, because the `Jenkinsfile` refers to them. See [Using credentials](https://www.jenkins.io/doc/book/using/using-credentials/).

| ID | Kind | Value | Used by |
|----|------|-------|---------|
| `mirrord-ci-kubeconfig` | Secret file | The `jenkins-ci.kubeconfig` file | Both flows |
| `mirrord-ci-api-key` | Secret text | The output of `mirrord ci api-key` | Flow 1, with an Enterprise operator |
| `github-token` | Secret text | A GitHub token that can write pull request comments and read pull requests | Flow 2 |
| `registry` | Username with password | The login for your image registry | Flow 2 |

The `file` binding of `withCredentials` sets `KUBECONFIG` to a temporary copy of the Secret file, so you need no base64 step.

### The CI API key

With an Enterprise operator, `mirrord ci` commands need a CI API key. See [Using mirrord for CI on the Enterprise tier](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci#using-mirrord-for-ci-on-the-enterprise-tier). Generate the key and store it as the Secret text credential `mirrord-ci-api-key`:

```sh
# Run this in a terminal. In a script, it prints nothing unless you set MIRRORD_PROGRESS_MODE=simple.
mirrord ci api-key
```

On the Free and Team plans, `mirrord ci` uses the identity of the kubeconfig and needs no key. If you do not use a key, do not create the `mirrord-ci-api-key` credential. Then remove the `string(credentialsId: 'mirrord-ci-api-key', ...)` line from both `withCredentials` blocks in flow 1. Jenkins fails a binding to a credential that does not exist.

### 4. What the CI identity can do

The CI identity cannot edit or delete workloads. But `mirrord-operator-ci` has the rules of `mirrord-operator-user` in all namespaces, so it can steal traffic without a filter, stop the sessions of other users, and start or stop previews. Thus a build from a branch of the repository has the same access as a developer with staging access, which is the intended use.

Do not give the credentials to code from outside the repository. A new GitHub source adds the **Discover pull requests from forks** behavior by default, so remove it from the job. Its **Trust** setting selects only which `Jenkinsfile` a fork build uses, and the build still runs the code of the fork with the credentials. As a second safeguard, the stages in this guide skip a pull request from a fork: they run only when `CHANGE_FORK` is not set.

## Install the mirrord CLI in the job

The `Jenkinsfile` below installs a pinned version with the install script of the same release tag:

```bash
# To check the download against the release checksum, also set MIRRORD_VERIFY=1. This needs unzip on the agent.
curl -fsSL https://raw.githubusercontent.com/metalbear-co/mirrord/3.288.0/scripts/install.sh | VERSION=3.288.0 MIRRORD_INSTALL_DIR="$WORKSPACE_TMP/bin" sh
```

The script does not use `sudo`, so it works on agents that run as a user without `sudo`, such as `jenkins/inbound-agent`. Each `sh` step adds `$WORKSPACE_TMP/bin` to `PATH`. You can also put mirrord in the agent image.

## The session key

The pipelines make their keys from the name of the source branch. Commit this script as `scripts/branch-key.sh`, and make it executable with `chmod +x`:

```sh
#!/bin/sh
# Prints the mirrord key for a branch name: lowercase letters, digits, and dashes from the first 31 characters, then a dash and 8 characters of the SHA-1 hash of the full name.
# For example, feature/Login-Fix gives feature-login-fix-91a7d8e4. Use ASCII branch names, so that all CI systems make the same key.
NAME=$(printf '%s' "$1" | tr 'A-Z' 'a-z' | sed 's/[^a-z0-9]/-/g' | cut -c1-31 | sed 's/^-*//; s/-*$//')
# A key must not start with a dash. Use "branch" when the name has no letters or digits.
[ -n "$NAME" ] || NAME=branch
HASH=$(printf '%s' "$1" | sha1sum | cut -c1-8)
printf '%s-%s\n' "$NAME" "$HASH"
```

The hash keeps two long branch names apart when their first 31 characters are the same. A change that spans several repositories uses the same branch name in each, so one header reaches the previews of all its services.

## Flow 1: test each pull request against staging

In this flow, the pipeline starts the changed service on the Jenkins agent with `mirrord ci start`. mirrord connects the service to the `orders` Deployment in the `staging` namespace. The tests send requests to the staging service with a header that is unique to the build. mirrord steals only the requests with that header, so the shared staging service keeps all other traffic.

### The mirrord config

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

mirrord replaces `{{ key }}` with the value of `--key`. The pipeline uses `<branch key>-<build number>`, so each build steals only its own requests. The filter matches the whole `mirrord-session` member of the `baggage` header, so the key `fix-login-1` does not match `fix-login-12`. See [Filtering Incoming Traffic](https://metalbear.com/mirrord/docs/using-mirrord/incoming-traffic/filter-incoming-traffic).

### Where the tests send requests

The tests send requests to the deployed staging service, not to the agent. Use the in-cluster address if the agent runs in the cluster, for example `http://orders.staging.svc.cluster.local:8080`. Otherwise, use the staging ingress, for example `https://orders.staging.example.com`. Each request must include the header:

```bash
curl -H "baggage: mirrord-session=$MIRRORD_KEY" "$ORDERS_URL/api/orders"
```

The `Jenkinsfile` runs `./scripts/test-orders.sh`, which this guide does not supply. Replace it with your test command. The command must read `ORDERS_URL` and `MIRRORD_KEY` from the environment and send the header with each request.

### The Jenkinsfile

```groovy
pipeline {
  agent { label 'linux' }

  options {
    // One build for each pull request at a time. A new push aborts the build that runs now.
    disableConcurrentBuilds(abortPrevious: true)
  }

  environment {
    MIRRORD_VERSION = '3.288.0'
    ORDERS_URL      = 'https://orders.staging.example.com'
  }

  stages {
    stage('Install mirrord') {
      steps {
        sh '''
          set -eu
          export PATH="$WORKSPACE_TMP/bin:$PATH"
          curl -fsSL "https://raw.githubusercontent.com/metalbear-co/mirrord/${MIRRORD_VERSION}/scripts/install.sh" | VERSION="$MIRRORD_VERSION" MIRRORD_INSTALL_DIR="$WORKSPACE_TMP/bin" sh
          mirrord --version
        '''
      }
    }

    stage('Test against staging') {
      // Runs only for pull request builds, which set CHANGE_ID and CHANGE_BRANCH.
      // Skip pull requests from forks, so fork code never gets the credentials.
      when { allOf { changeRequest(); expression { env.CHANGE_FORK == null } } }
      steps {
        withCredentials([
          file(credentialsId: 'mirrord-ci-kubeconfig', variable: 'KUBECONFIG'),
          string(credentialsId: 'mirrord-ci-api-key', variable: 'MIRRORD_CI_API_KEY')
        ]) {
          // Single quotes: the shell expands the secrets, not Groovy.
          sh '''
            set -eu
            export PATH="$WORKSPACE_TMP/bin:$PATH"
            # Keep the mirrord ci state of this build apart from other builds on the same agent.
            export TMPDIR="$WORKSPACE_TMP"
            mkdir -p "$TMPDIR"
            export MIRRORD_KEY="$(./scripts/branch-key.sh "$CHANGE_BRANCH")-${BUILD_NUMBER}"

            # mirrord cannot load into a static binary. CGO_ENABLED=1 makes a dynamic binary,
            # and -s=false keeps the symbols that mirrord needs.
            CGO_ENABLED=1 go build -ldflags="-s=false" -o orders ./cmd/orders
            # The service output goes to a directory under $TMPDIR/mirrord. Set ci.output_dir to change it.
            mirrord ci start -f .mirrord/mirrord-ci.json --key "$MIRRORD_KEY" ./orders

            # mirrord ci start returns before the service listens. Until then, the deployed service answers
            # the requests with the header. Wait until the service answers on the agent.
            for i in $(seq 1 30); do
              if curl -fsS -o /dev/null "http://localhost:8080/healthz"; then
                break
              fi
              sleep 2
            done
            # Fail here if the service did not start.
            curl -fsS -o /dev/null "http://localhost:8080/healthz"

            ./scripts/test-orders.sh
          '''
        }
      }
      post {
        always {
          withCredentials([
            file(credentialsId: 'mirrord-ci-kubeconfig', variable: 'KUBECONFIG'),
            string(credentialsId: 'mirrord-ci-api-key', variable: 'MIRRORD_CI_API_KEY')
          ]) {
            sh 'PATH="$WORKSPACE_TMP/bin:$PATH" TMPDIR="$WORKSPACE_TMP" mirrord ci stop'
          }
        }
      }
    }
  }
}
```

Read these points before you change the `Jenkinsfile`:

- **Run the tests in the same `sh` step.** `mirrord ci start` starts the service in the background and returns. The `post` block runs `mirrord ci stop`, which stops the service and the session. See [Spawning processes from build](https://www.jenkins.io/doc/book/managing/spawning-processes/).
- **The Go build needs a C compiler.** mirrord loads into the service with the dynamic linker. Without a C compiler, the build fails. Do not remove `CGO_ENABLED=1`. Without it, Go can make a static binary, and then the build passes but tests nothing. See [mirrord has no effect](https://metalbear.com/mirrord/docs/faq/troubleshooting/common-issues).
- **Use the port and health path of your service** in the wait loop.
- **`TMPDIR="$WORKSPACE_TMP"`.** `mirrord ci stop` reads the process IDs of the session from a file in the temporary directory. With a shared `/tmp`, one `mirrord ci stop` stops the sessions of all builds on the agent. Builds on one agent also share its ports, and mirrord moves the service of a second build to a random port without an error. Use agents with one executor, or a container agent for each build.

## Flow 2: a preview environment for each pull request

In this flow, each push to a pull request builds and pushes an image. Then `mirrord preview start` creates a preview pod in staging with the key of the source branch. The pipeline then posts a comment on the pull request with the key and the header, or updates the comment if it exists. Reviewers send the header with the [mirrord Browser Extension](https://metalbear.com/mirrord/docs/using-mirrord/incoming-traffic/filter-incoming-traffic/debug-from-browser) or `curl`.

### The mirrord config

Commit this file as `.mirrord/mirrord-preview.json`:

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

`idle.sleep_after_secs` scales the preview pod to zero after 10 minutes without requests, and the next request with the header starts it again. Do not set `idle.start_idle`: with it, `mirrord preview start` returns before the pod runs, so a bad image does not fail the job. See [Auto Scaling Idle Mode](https://metalbear.com/mirrord/docs/use-cases/preview-environments#auto-scaling-idle-mode).

Do not write a fixed key in the filter, because all pull requests share this file. If the `orders` service calls other services, propagate the `baggage` header. See [Header Propagation](https://metalbear.com/mirrord/docs/sharing-the-cluster/header-propagation).

### The Jenkinsfile stage

Add this stage to the `stages` block of the same `Jenkinsfile`, after `Install mirrord`:

```groovy
    stage('Preview environment') {
      // Skip pull requests from forks, so fork code never gets the credentials.
      when { allOf { changeRequest(); expression { env.CHANGE_FORK == null } } }
      steps {
        withCredentials([
          file(credentialsId: 'mirrord-ci-kubeconfig', variable: 'KUBECONFIG'),
          string(credentialsId: 'github-token', variable: 'GITHUB_TOKEN'),
          usernamePassword(credentialsId: 'registry', usernameVariable: 'REGISTRY_USER', passwordVariable: 'REGISTRY_PASSWORD')
        ]) {
          // Groovy turns \\1 in the sed expression below into \1 for the shell.
          sh '''
            set -eu
            export PATH="$WORKSPACE_TMP/bin:$PATH"
            PREVIEW_KEY=$(./scripts/branch-key.sh "$CHANGE_BRANCH")
            SHORT_SHA=$(git rev-parse --short HEAD)
            IMAGE="registry.example.com/orders:preview-pr-${CHANGE_ID}-${SHORT_SHA}"

            # Build and push the image to the repository that the target already pulls from.
            echo "$REGISTRY_PASSWORD" | docker login registry.example.com -u "$REGISTRY_USER" --password-stdin
            docker build -t "$IMAGE" .
            docker push "$IMAGE"

            # Start the preview, or replace the preview of an earlier push.
            mirrord preview start \
              -f .mirrord/mirrord-preview.json \
              -i "$IMAGE" \
              -k "$PREVIEW_KEY" \
              --timeout 600

            # Post the comment, or update it if it exists.
            # For GitHub Enterprise Server, change the host in the sed expression, and set API to https://<host>/api/v3/repos/${REPO}.
            REPO=$(echo "$CHANGE_URL" | sed -E 's#^https://github.com/([^/]+/[^/]+)/pull/[0-9]+$#\\1#')
            API="https://api.github.com/repos/${REPO}"
            MARKER="<!-- mirrord-preview -->"
            BODY=$(printf '%s\n## mirrord Preview Environment\n\n| Field | Value |\n|-------|-------|\n| Preview URL | `https://orders.staging.example.com` |\n| Header | `baggage: mirrord-session=%s` |\n| Image | `%s` |\n\nSet the header with the mirrord Browser Extension, or run `curl -H "baggage: mirrord-session=%s" https://orders.staging.example.com/api/orders`.\n' \
              "$MARKER" "$PREVIEW_KEY" "$IMAGE" "$PREVIEW_KEY")
            PAYLOAD=$(jq -n --arg body "$BODY" '{body: $body}')

            # Read the comments page by page until the marker is found or a page is empty.
            COMMENT_ID=""
            PAGE=1
            while [ -z "$COMMENT_ID" ]; do
              COMMENTS=$(curl -fsSL \
                -H "Authorization: Bearer $GITHUB_TOKEN" \
                -H "Accept: application/vnd.github+json" \
                "${API}/issues/${CHANGE_ID}/comments?per_page=100&page=${PAGE}")
              [ "$(printf '%s' "$COMMENTS" | jq length)" -gt 0 ] || break
              COMMENT_ID=$(printf '%s' "$COMMENTS" | jq -r --arg m "$MARKER" '[.[] | select(.body | startswith($m))][0].id // empty')
              PAGE=$((PAGE + 1))
            done

            if [ -n "$COMMENT_ID" ]; then
              curl -fsSL -X PATCH \
                -H "Authorization: Bearer $GITHUB_TOKEN" \
                -H "Accept: application/vnd.github+json" \
                "${API}/issues/comments/${COMMENT_ID}" -d "$PAYLOAD" > /dev/null
            else
              curl -fsSL -X POST \
                -H "Authorization: Bearer $GITHUB_TOKEN" \
                -H "Accept: application/vnd.github+json" \
                "${API}/issues/${CHANGE_ID}/comments" -d "$PAYLOAD" > /dev/null
            fi
          '''
        }
      }
    }
```

Read these points before you change the stage:

- **The key.** Each push to a pull request has the same branch key, so each push replaces the preview of the earlier push. The image tag and the comment use the pull request number, because they belong to one repository.
- **The comment.** The stage uses the GitHub REST API because it works with each Multibranch Pipeline.
- **The image.** Push the preview image to the registry and repository that the target already pulls from. The preview pod uses the pull credentials of the target. See [Registry Authentication](preview-environments-in-ci.md#registry-authentication).

### Stop the preview when the pull request closes

Jenkins does not run a build when a pull request closes. Thus a scheduled job runs every 30 minutes and stops each preview of `deployment/orders` whose key is not the key of an open pull request. If the job does not run, the operator deletes the preview after the TTL of 24 hours.

Create a Pipeline job (not a Multibranch Pipeline) with the **Pipeline script from SCM** definition and the script path `jenkins/preview-cleanup.Jenkinsfile`. Commit this file:

```groovy
pipeline {
  agent { label 'linux' }

  triggers {
    cron('H/30 * * * *')
  }

  options {
    disableConcurrentBuilds()
  }

  environment {
    MIRRORD_VERSION = '3.288.0'
    GITHUB_REPO     = 'my-org/orders'
    TARGET          = 'deployment/orders'
  }

  stages {
    stage('Stop previews of closed pull requests') {
      steps {
        withCredentials([
          file(credentialsId: 'mirrord-ci-kubeconfig', variable: 'KUBECONFIG'),
          string(credentialsId: 'github-token', variable: 'GITHUB_TOKEN')
        ]) {
          sh '''
            set -eu
            export PATH="$WORKSPACE_TMP/bin:$PATH"
            curl -fsSL "https://raw.githubusercontent.com/metalbear-co/mirrord/${MIRRORD_VERSION}/scripts/install.sh" | VERSION="$MIRRORD_VERSION" MIRRORD_INSTALL_DIR="$WORKSPACE_TMP/bin" sh

            # The keys of the branches of all open pull requests, page by page.
            OPEN=""
            PAGE=1
            while :; do
              PULLS=$(curl -fsSL \
                -H "Authorization: Bearer $GITHUB_TOKEN" \
                -H "Accept: application/vnd.github+json" \
                "https://api.github.com/repos/${GITHUB_REPO}/pulls?state=open&per_page=100&page=${PAGE}")
              [ "$(printf '%s' "$PULLS" | jq length)" -gt 0 ] || break
              for BRANCH in $(printf '%s' "$PULLS" | jq -r '.[].head.ref'); do
                OPEN="$OPEN $(./scripts/branch-key.sh "$BRANCH")"
              done
              PAGE=$((PAGE + 1))
            done

            # MIRRORD_PROGRESS_MODE=off removes the progress output, so stdout holds only the table of sessions.
            # A separate assignment makes set -e fail the job if the status command fails.
            SESSIONS=$(MIRRORD_PROGRESS_MODE=off mirrord preview status -n staging)
            # Keep only the previews of this target (key in the first column, target in the third).
            # Other repositories can have previews with the same keys.
            KEYS=$(printf '%s\n' "$SESSIONS" \
              | awk -F'|' -v t="$TARGET" '{ k = $2; g = tolower($4); gsub(/ /, "", k); gsub(/ /, "", g) }
                  g == t || index(g, t "/container/") == 1 { print k }' | sort -u)

            for KEY in $KEYS; do
              case " $OPEN " in
                *" $KEY "*) continue ;;
              esac
              echo "No open pull request has the key ${KEY}. Stop its preview of ${TARGET}."
              STATUS=0
              # -t stops only the preview of this target. Without -n, the command uses the default namespace of the kubeconfig.
              OUT=$(mirrord preview stop -k "$KEY" -t "$TARGET" -n staging 2>&1) || STATUS=$?
              echo "$OUT"
              # Fail the job, except when the preview is already gone.
              [ "$STATUS" -eq 0 ] || echo "$OUT" | grep -q "No preview sessions found"
            done
          '''
        }
      }
    }
  }
}
```

The job runs on the default branch, so `scripts/branch-key.sh` must be there. Jenkins registers the `cron` trigger only after the job runs, so run the job one time by hand after you create it.

{% hint style="warning" %}
The job stops each preview of `deployment/orders` in `staging` whose key is not the key of an open pull request. Do not start other previews of this target in this namespace, for example a preview with a developer's own key.
{% endhint %}

## Behavior and limits

- **Concurrency.** Each pull request is its own job in a Multibranch Pipeline, so `disableConcurrentBuilds(abortPrevious: true)` aborts only the older build of the same pull request. The `post` block of an aborted build still runs `mirrord ci stop`.
- **Several services in one pull request.** Use the same key for each preview pod, or use `mirrord preview up` with a `mirrord-up.yaml`. See [Preview Environments in CI](preview-environments-in-ci.md).
- **TTL.** A preview on a pull request with no new push for 24 hours expires. Run the build again to start it again. With `"ttl_mins": "infinite"`, only the cleanup job removes previews.

## Troubleshooting

| Symptom | Cause and fix |
|---------|---------------|
| `` `MIRRORD_CI_API_KEY` is required `` | On the Enterprise plan, the stage has no key. Add the `mirrord-ci-api-key` credential to `withCredentials`. On the Free and Team plans, the operator is older than the [prerequisites](#prerequisites) require, so upgrade it. |
| `` mirrord operator ... is too old to start a mirrord CI session `` (mirrord `3.302.0` or later) | On the Enterprise plan, the stage has no key. Add the `mirrord-ci-api-key` credential to `withCredentials`. On the Free and Team plans, upgrade the operator. |
| `... is forbidden ...`, `does not have the permissions required for targeting deployment/orders`, or `cannot list resource "pods"` | The ServiceAccount has no binding to `mirrord-operator-ci`, it cannot get the target, or the kubeconfig uses a different identity. Apply the ClusterRoleBinding and the `jenkins-ci-targets` Role and RoleBinding. |
| The tests get responses from the staging service, not from the agent | The tests do not send the header, the value does not match `--key`, or the tests started before the service listened. Print `$MIRRORD_KEY`, check the header in the test requests, and check the wait loop. |
| ``... `targets` named ... on this cluster, the multi-cluster primary ...`` when the preview is created | From Operator `3.248.0`, the multi-cluster Primary checks that the CI identity may start a mirrord session on the target there. Bind `mirrord-operator-ci` to the identity with a RoleBinding in the target's namespace on the Primary, which has to exist there to hold it. If the refusal says the Operator ``could not ask the cluster``, run the build again, and read the Operator's log on the Primary when it keeps failing. |
| `ErrImagePull` on the preview pod, or the preview fails or times out | Push to the registry and repository that the target already pulls from. Read the pod output that `mirrord preview start` prints, or run `mirrord preview logs --key <key> -t deployment/orders -n staging`. From operator `3.245.0`, on a multi-cluster Primary that is not the Default cluster, both need `get` on `pods/log`: from operator `3.248.0` with `operator.multiCluster.preview.creatorCheck: primary`, on the Primary; on the workload clusters when the Primary sets `operator.multiCluster.preview.creatorCheck` to `eachCluster` or runs operator `3.245.0` to `3.247.0`, see [Cluster Access for CI](preview-environments-in-ci.md#cluster-access-for-ci). |

For other errors, see [Common Issues](https://metalbear.com/mirrord/docs/faq/troubleshooting/common-issues).

## Frequently asked questions

### How do I run mirrord in a Jenkins pipeline?

Install the mirrord CLI in a stage, and give the stage a kubeconfig with `withCredentials`. Then run `mirrord ci start` with your service and run your tests in the same `sh` step. Run `mirrord ci stop` in a `post { always { ... } }` block.

### Can Jenkins test a pull request against staging without a deploy?

Yes. `mirrord ci start` runs the changed service on the Jenkins agent and connects it to the staging target. The tests send requests to staging with a header, and mirrord sends those requests to the agent. mirrord deploys nothing to the cluster.

### How do I clean up a preview environment when a pull request closes in Jenkins?

Jenkins does not build on a closed pull request. Run a scheduled job that lists the previews of the target with `mirrord preview status`. The job stops each preview whose key is not the key of an open pull request. Set `ttl_mins` in the preview config as a backstop.

### Does each Jenkins build take a mirrord seat?

No. CI sessions and previews are machine sessions. They take no seats. On the Enterprise plan, they count toward the concurrent machine sessions of your [plan](https://metalbear.com/mirrord/pricing/).

### Do I need the mirrord operator for Jenkins?

Not for one CI session at a time with open-source mirrord. Then the CLI creates the agent Job itself, so the CI identity needs permissions to create Jobs and to port-forward to pods. You need the operator for concurrent sessions on the same service and for preview environments. Preview environments also need an Enterprise plan.

## See also

- [mirrord for CI](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci)
- [Preview Environments](https://metalbear.com/mirrord/docs/use-cases/preview-environments)
- [Preview Environments in CI](preview-environments-in-ci.md)
- [Security](https://metalbear.com/mirrord/docs/managing-mirrord/security)
- [Filtering Incoming Traffic](https://metalbear.com/mirrord/docs/using-mirrord/incoming-traffic/filter-incoming-traffic)
- [Header Propagation](https://metalbear.com/mirrord/docs/sharing-the-cluster/header-propagation)
