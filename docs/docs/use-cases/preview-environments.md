---
title: Preview Environments
tags:
  - enterprise
lastmod: 2026-04-15T00:00:00.000Z
description: "Run new or changed services in short-lived preview environments inside your existing cluster."
---

# Preview Environments

Preview Environments let teams collaborate, validate, and review new code using real traffic, without affecting live services.

A Preview Environment runs **only the new or changed services** in isolated pods inside your Kubernetes cluster. All other dependencies (for example, databases, queues, and upstream services) continue to run in the main cluster, such as staging, and are accessed via mirrord.

Because Preview Environments are not tied to a developer's local process, they are well suited for:

* Product managers exploring new features before they're merged
* QA engineers testing changes against realistic traffic and dependencies
* Engineers collaborating on a feature in progress or requesting async feedback

This enables realistic validation workflows without cloning an entire environment and without blocking on a single mirrord session. This model becomes even more valuable as [AI coding agents](../using-mirrord-with-ai/) begin shipping features and fixes autonomously. Instead of reviewing Git diffs alone, teams can let an AI agent deploy its changes into a preview environment automatically. The result is the service modified by the agent running in the cluster in isolation, while still connecting to its real dependencies inside the cluster. This allows teams to observe the code running, test end-to-end workflows, and validate behavior before anything is merged.

{% hint style="info" %}
This feature is available to users on the Enterprise pricing plan.
{% endhint %}

## Prerequisites

* **An Enterprise license.** A [free trial](https://app.metalbear.com/account/sign-up) is minted as an Enterprise one, so preview environments work for its duration. An AI agent on a cluster with no license can provision that trial itself, without waiting for a person: see [Agent-Started Trials](../using-mirrord-with-ai/agent-started-trials.md).
* **Operator 3.142.0 or later** — the feature was introduced in this version.
* **CLI 3.189.0 or later** — the `mirrord preview` subcommand was introduced in this version.
* **Permissions on what the preview copies.** From Operator 3.245.0, the user who creates a preview needs `get` and `proxy` on the target in the `targets` resource of the `operator.metalbear.co` group, `get` on the target workload, and `get` on every ConfigMap and Secret the target's pods read. The chart's `mirrord-operator-user` role grants only the first; the other two come from your own roles. With multi-cluster from Operator 3.248.0 and `operator.multiCluster.preview.creatorCheck` at `primary` on the Primary, the default, the first is checked on the Primary, and the other two only where a cluster checks the creator itself: a cluster that sets `creatorCheck` to `eachCluster` or runs an Operator older than 3.248.0 or a chart older than 3.248.0, and every cluster for a preview created before the Primary's upgrade, until the Primary records its check at a later update it sees, such as a spec edit. With a Primary set to `eachCluster`, every workload cluster checks all three, and the Primary checks them only for the pods it runs itself as the Default cluster. See [Preview environments](../managing-mirrord/sso.md#preview-environments) for the details.
*   **Helm flag** — `operator.previewEnv` must be `true` in your Helm values. It defaults to `true`, but older chart versions default to `false`, so set it explicitly when installing one of those:

    ```yaml
    operator:
      # Has to be set to `true` in order to use the preview environments feature.
      previewEnv: true
    ```

## What Is a Preview Environment?

Today, mirrord sessions are tightly coupled to a developer's local process. When that process stops, the testing environment disappears. Preview Environments solve this by allowing you to spin up isolated, temporary pods in the cluster that:

* Run **user-provided container images**
* Match the **configuration and traffic behavior** of an existing mirrord target
* Receive **filtered or duplicated staging traffic** using an environment key
* Stay alive for a **fixed TTL**, independent of any local machine or process

{% hint style="info" %}
With [multi-cluster](../using-mirrord/multi-cluster.md) mirrord, previews can run replicas on every workload cluster that has the target, so traffic is served wherever it enters. See [Preview Environments in Multi-Cluster](../using-mirrord/multi-cluster.md#preview-environments-in-multi-cluster).
{% endhint %}

***

### Environment Key

Each Preview Environment is identified by an **environment key**. The key is used to:

* Scope HTTP and queue traffic filtering
* Scope database branches
* Associate multiple preview pods into a single environment
* Share access to the same environment with other developers

If no key is provided, mirrord generates one automatically

***

## Starting a Preview Environment

Create a new Preview Environment using a mirrord configuration file and a container image:

```bash
mirrord preview start -f <mirrord.json> -i <image> -k <key>
```

Example output:

```
  ✓ mirrord preview start
    ✓ configuration loaded
    ✓ connected to operator
    ✓ preview session resource created
    ✓ preview session is ready
  info:
    * key: <key>
    * namespace: <namespace>
    * session: <target>-<key>-<id>
    * preview URL: https://<service>--<key>-<random>.<shareDomain>
    * global URL: https://<key>-<random>.<shareDomain>
```

* If `-k` is omitted, mirrord generates a new key and prints it in the output.
* The image must be pullable from inside the cluster. The preview pod is a copy of the target's pod spec with the image swapped, so it pulls with the same credentials as the target — use a registry and repository the target already pulls from, otherwise the preview fails with `ErrImagePull`.
* The `preview URL` line (and `global URL` when the session holds the key's global link) only appears when [sharing via a link](#sharing-a-preview-via-a-link) is configured.

***

### Managing Preview Environments

1. **Status:** Check the current state of Preview Environments, including which environments are active, which preview pods they contain, and how long they will remain available.

```bash
mirrord preview status
```

Add `--failed` to list the environments that failed instead of the active ones.

On operator `3.252.0` or later, an environment keeps running while one of its [database branches](../sharing-the-cluster/db-branching.md) is unavailable, and the status shows it as `degraded`, with the name of the `BranchDatabase` and the reason. In a [multi-cluster](../using-mirrord/multi-cluster.md) setup, the Primary needs that version. Scripts can read the same from the `BranchesReady` condition of the environment's `PreviewSession`, which is `False` while a branch is unavailable:

```bash
kubectl get previewsessions.preview.mirrord.metalbear.co <session> -n <namespace> \
  -o jsonpath='{.status.conditions[?(@.type=="BranchesReady")]}'
```

`<session>` is the session name that `mirrord preview start` prints. In a multi-cluster setup, run the command on the Primary. If the Primary is not the Default cluster, `<namespace>` is the operator's, here and in the table below: the environment and its branches are both stored there.

| Reason | What happened | What to do |
| --- | --- | --- |
| `BranchPending` | The branch is being rebuilt. | Nothing. The condition is `True` again once every branch is ready. |
| `BranchFailed` | The branch failed for good. | Destroy it with `mirrord db-branches -n <namespace> destroy <name>`, then start every environment that uses it again. |
| `BranchDeleted` | The branch is gone. | Start every environment that uses it again. An environment left without its branch fails when the operator restarts. |

The operator checks every few seconds, so a shorter outage may not show.

2. **Logs:** Print what a Preview Environment's pods have written. This is normally where the
reason for a failure lives — a missing config file, a failed connection, a stack trace from the
application itself:

```bash
mirrord preview logs --key <environment-key>
```

Pass `-t <target>` to read a single environment when several share a key. Failed environments are
included, and are retained for a short inspection window before they are cleaned up, so this
works for a while after a failure but not indefinitely. `mirrord preview start` prints the same
output at the moment it gives up, when the caller may read it.

`mirrord preview logs` requires mirrord `3.255.0` or later, and mirrord operator `3.205.0` or
later with operator Helm chart `3.205.0` or later. The operator serves the output, so an earlier
one cannot answer the command.
From operator `3.245.0`, on a multi-cluster Primary that is not the Default cluster (always the
case with `managementOnly: true`, the chart default), `mirrord preview logs` needs `get` on
`pods/log` in the target's namespace on the Primary, or on every workload cluster that holds a copy
of the preview when the Primary sets `operator.multiCluster.preview.creatorCheck` to `eachCluster`
or runs operator `3.245.0` to `3.247.0`;
without it, `mirrord preview start` prints no pod output when it gives up. See
[Preview environments in the SSO guide](../managing-mirrord/sso.md#preview-environments).

3. **Stop:** Manually remove a Preview Environment and its associated preview pods when it is no longer needed.

```bash
mirrord preview stop --key <environment-key>
```

4. **Replace:** Re-run `mirrord preview start` with the same key and target (for example, after changing the image). From CLI 3.233.0, the new start replaces the existing preview. On CLI 3.194.0 to 3.232.x, add `--force`. In later versions, `--force` is deprecated and has no effect.

```bash
mirrord preview start -f <mirrord.json> -i <image> -k <key>
```

### GitHub Action

We also provide the [`metalbear-co/mirrord-preview` GitHub Action](https://github.com/metalbear-co/mirrord-preview) for managing preview environments from your GitHub Actions pipeline. This can be used to, for example, automatically start a preview environment when a PR is opened and stop it when the PR is closed.

```yaml
name: Preview Environment
on:
  pull_request:
    types: [opened, synchronize, reopened, closed]

jobs:
  preview-start:
    if: github.event.action != 'closed'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      # ... configure kubeconfig for your cluster ...
      - uses: metalbear-co/mirrord-preview@main
        with:
          action: start
          target: deployment/my-app
          namespace: staging
          image: myrepo/myapp:${{ github.sha }}
          filter: 'baggage: mirrord-session={{ key }}'
          key: pr-${{ github.event.repository.name }}-${{ github.event.pull_request.number }}

  preview-stop:
    if: github.event.action == 'closed'
    runs-on: ubuntu-latest
    steps:
      # ... configure kubeconfig for your cluster ...
      - uses: metalbear-co/mirrord-preview@main
        with:
          action: stop
          key: pr-${{ github.event.repository.name }}-${{ github.event.pull_request.number }}
```

Each PR gets an isolated preview keyed by its number. The `{{ key }}` template in the filter is replaced by mirrord with the session key at runtime, routing only matching traffic to the preview pod. When the PR is closed, the session is stopped and the preview pod is cleaned up. For the full list of inputs and configuration options, see the [action documentation](https://github.com/metalbear-co/mirrord-preview).

## Previewing Several Services

`mirrord preview up` starts a preview for every service in a [`mirrord-up.yaml`](../using-mirrord/multiple-concurrent-sessions.md) that has an image, all under one key. It reads the same file as `mirrord up`, so services already defined there need no separate `mirrord.json`. `mirrord preview down` stops them again. To preview your local code without building images, see [Sync Your Local Code to a Preview Environment](preview-environments-code-sync.md).

{% hint style="info" %}
`mirrord preview up` and `mirrord preview down` require mirrord `3.279.0` or later.
{% endhint %}

```yaml
services:
  user-auth-service:
    run:
      command: ["python", "-m", "http.server"]
  stage-user-dashboard-app:
    run:
      command: ["node", "app.js"]
```

```bash
mirrord preview up \
  --image user-auth-service=ghcr.io/org/user-auth-service:preview-pr-123-abc1234 \
  --image stage-user-dashboard-app=ghcr.io/org/stage-user-dashboard-app:preview-pr-123-abc1234 \
  -k pr-123
```

This starts two previews under the key `pr-123`, one per `--image`. The previews start in parallel, and the command returns once every preview is ready, idle or failed. Each preview reports its key, namespace, session and preview URL as `mirrord preview start` does, with every line prefixed by the service name.

Use `-f` to read a file other than `mirrord-up.yaml`. The file is [rendered](../using-mirrord/multiple-concurrent-sessions.md#templating) as it is for `mirrord up`, with the preview's key as `{{ key }}`.

### Images

A service's image comes from the first of these two that is set:

1. `--image <service>=<image ref>`, repeated once per service. Everything after the first `=` is the image ref.
2. The `MIRRORD_<SERVICE>_IMAGE` environment variable. `<SERVICE>` is the service name in upper case, with every character that isn't a letter or digit turned into `_`, so `user-auth-service` reads `MIRRORD_USER_AUTH_SERVICE_IMAGE`.

If a service has no image, `mirrord preview up` skips it. It ignores [`sync`](preview-environments-code-sync.md), so a service with `sync` and an image gets a regular preview.

### Key

Without `--key` (`-k`) or `MIRRORD_KEY`, `mirrord preview up` uses the branch name as the key: `GITHUB_HEAD_REF` in a GitHub pull request, otherwise the current git branch. On `main` or `master`, or with no branch checked out, it generates a random key. The output prints the key.

### How Each Preview Is Set Up

Each preview is created as `mirrord preview start` would create it for the service's target, in `split` mode.

| Service field | In `mirrord preview up` |
|---|---|
| `target`, `context`, `ignore_ports`, `config_patch` | Used as in `mirrord up` |
| `http_filter` | Replaces the default `baggage: mirrord-session=<key>` filter, as in [`split` mode](../using-mirrord/multiple-concurrent-sessions.md#service-modes) |
| `migrations` | Replaces the [migrations](../sharing-the-cluster/db-branching/migrations.md) of the [`dbBranches` entries](../sharing-the-cluster/db-branching.md#branches-defined-on-the-workload) it names, as in `mirrord up`. Requires mirrord CLI `3.295.0` or later |
| `default_mode`, `env`, `run`, `skip` | Ignored |
| `sync` | Ignored. Used by [`mirrord preview sync`](preview-environments-code-sync.md) |

* `config_patch` can set any `mirrord.json` option except `feature.preview.image`, which is rejected.
* To build a service's preview from its manifests or Helm chart instead of the target's live spec, set `feature.preview.spec_resources` or `feature.preview.helm` in its `config_patch`. See [Building a Preview From Your Manifests](#with-mirrord-preview-up).
* Queues are [split by the key](../using-mirrord/multiple-concurrent-sessions.md#queue-splitting), as in `mirrord up`'s `split` mode. This only applies to deployment, rollout and statefulset targets.
* When the target is a single workload, not a label selector, the preview uses the [database branches defined on its `MirrordSplitConfig`](../sharing-the-cluster/db-branching.md#branches-defined-on-the-workload).
* To change either default, set `feature.split_queues` or `feature.db_branches` in `config_patch`. Set it to `[]` to turn it off.
* If the operator can't split a queue or branch a database, the preview starts without it and prints a warning. Default queue splitting requires mirrord operator `3.225.0` or later.
* `--ttl <minutes>` (or `infinite`) and `--timeout <seconds>` set every preview's TTL and how long to wait for it to become ready, overriding a `config_patch`. `--context` applies to every service, following the [`mirrord up` context precedence](../using-mirrord/multiple-concurrent-sessions.md#context-precedence).

A request reaches a second previewed service only when the first one forwards the `baggage` header on its outgoing calls. See [Header Propagation](https://metalbear.com/mirrord/docs/guides/ci-and-preview-environments/preview-environments-in-ci#header-propagation-for-backend-testing).

### Checks Before Anything Starts

Every service is checked first. If any check fails, the command exits non-zero and changes nothing in the cluster. Among the checks, the command fails when:

* `--image` names a service that isn't in the file, names one service twice, or isn't in the `<service>=<image ref>` form
* no service has an image
* a `MIRRORD_<SERVICE>_IMAGE` variable maps to two services, for example `user-auth-service` and `user_auth_service`
* a previewed service has `target: none`, or a target that can't be found. `mirrord preview up` never prompts for one.
* two previewed services have the same target in the same namespace
* two previewed services share a [database branch](../sharing-the-cluster/db-branching.md#branches-defined-on-the-workload) and ask for it with different copy modes (mirrord `3.295.0` or later)
* a `config_patch` is invalid, or requests a feature the operator doesn't support
* a key of `migrations` names no `dbBranches` entry of the workload, or an entry whose database runs no migrations, or the workload has no `dbBranches` at all
* `migrations` has no entry id and the workload doesn't have [exactly one SQL entry](../sharing-the-cluster/db-branching.md#branches-defined-on-the-workload), not counting a ClickHouse entry next to other SQL entries
* `migrations` names an entry that sets no database `name` on the `MirrordSplitConfig`
* `migrations` of a branched entry has nothing to run, such as `flavor: flyway` without `path` or `locations`, or its `path` is missing or over the upload limit, also when a `config_patch` sets it

### Results

The command exits with `0` when every preview is ready or idle. If a preview fails to start, the command exits non-zero and names the failed services. Previews that did start keep running.

Running `mirrord preview up` again with the same key replaces each previewed service's session and keeps its preview URL. The old session goes before the new one is ready, so a service whose new preview fails is left with no preview. Services that get no image on a rerun keep their earlier preview until its TTL runs out or you stop it. This also replaces a preview that `mirrord preview sync` started.

### Sharing Previews via a Link

As with `mirrord preview start`, each service gets its own per-service preview URL (`<service>--<key>-<random>.<shareDomain>`, or `<service>--<key>.<shareDomain>` with [stable share hosts](#stable-share-hosts), where `<service>` is the target workload's sanitized `metadata.name`) when [sharing via a link](#sharing-a-preview-via-a-link) is set up. This works with `operator.shareIngress.stableSlugs` enabled as well, because each workload name produces a distinct host. Whichever service starts first under the key also receives the key's global URL (`<key>-<random>.<shareDomain>` or `<key>.<shareDomain>`), printed as `global URL`.

### Stopping

```bash
mirrord preview down -k pr-123
```

`mirrord preview down` stops every preview under the key in all namespaces, like `mirrord preview stop -k <key> -A`. It finds the key the way `mirrord preview up` and `mirrord preview sync` do. On `main` or `master`, or with no branch checked out, pass the key with `--key` or `MIRRORD_KEY`, since the random key that they generated there can't be found again.

When `mirrord-up.yaml` (or the file passed with `-f`) exists, `mirrord preview down` stops the previews in every kube context its services use. It exits with `0` when there is nothing to stop.

## Sharing a Preview via a Link

By default, opening a Preview Environment as a recipient requires the mirrord browser extension, which injects the `baggage: mirrord-session=<key>` header the operator routes on. That works for developers, but it's a non-starter for sharing a preview with a non-technical stakeholder.

`mirrord-share-ingress` moves that header injection off the client and onto a server-side component, so a plain HTTPS link works on its own with nothing to install on the recipient's side. Each shareable preview is reachable at its own per-service host, `<service>--<key>-<random>.<shareDomain>` (where `<service>` is the target workload's sanitized `metadata.name`), printed by `mirrord preview start` as the `preview URL`.

The service and key make the link recognizable and the random suffix makes it unguessable; [stable share hosts](#stable-share-hosts) drop the suffix to mint `<service>--<key>.<shareDomain>`. The first shareable preview started under a key also receives the key-level global link (`<key>-<random>.<shareDomain>` with the same random suffix, or `<key>.<shareDomain>` with `stableSlugs: true`), printed as `global URL`, for its lifetime. When starting several services concurrently with `mirrord preview up`, whichever service starts first holds that global link; if it stops or expires while other sessions under the key remain live, existing siblings (even when replaced) do not take it over, and the next brand-new session started under the key without a carried host claims the global link.

Running `mirrord preview start` (or `mirrord preview up`) again with the same key and target (for example on every push to a PR) replaces the session while keeping its host(s), so a link already posted keeps working with the new image. Once the session is gone, after `mirrord preview stop` or an expired TTL, the next start gets a new suffix. When the session's TTL expires the host stops resolving, and the link falls through to a "preview not found" page. By default that page redirects to your app domain after a few seconds; with `shareIngress.notFound.redirect: false` it is a plain 404 (see [Setup](#setup)).

Keeping a random-suffix host across a replacement requires mirrord `3.274.0` or later and mirrord operator `3.221.0` or later; with an older operator or CLI every start gets a new suffix unless `operator.shareIngress.stableSlugs` is enabled.

{% hint style="info" %}
The preview URL works with any HTTP filter. A preview with a custom filter (a path filter, a different header, composed filters) additionally routes requests carrying the share link's injected baggage header, so its own filter keeps working for regular traffic while the link always reaches the preview. This requires mirrord `3.232.0` or later and mirrord operator `3.198.0` or later. Earlier operators give no preview URL to a preview with a custom filter.
{% endhint %}

### How it works

`mirrord-share-ingress` runs as its own Deployment and Service. It watches Preview Environments and, on each request, matches the request host to a live preview, injects `baggage: mirrord-session=<key>`, and forwards in-cluster to the Service named after the preview's target. The operator's filtered steal at the target then routes the request to the preview pod, exactly as the browser extension's header would - the operator matches the injected header in addition to the session's own filter.

Share-ingress uses the Service port whose `targetPort` is a port the preview steals on, preferring the first port in `feature.network.incoming.ports`, or Service port `80` when it is unset. For a headless Service, it uses the stolen port itself. This requires mirrord operator and the share-ingress chart `3.230.0` or later. Earlier versions use the first port in `feature.network.incoming.ports`, or `80` when it is unset. A target without such a Service can't be reached through its link. When share-ingress can't connect to the target within five seconds, the link returns a 502. To log where each request is forwarded, set the share-ingress chart's `server.logLevel` to `share_ingress=debug,mirrord=info,warn`.

TLS and the public-facing ingress are owned by your platform team. You put an Ingress (or equivalent gateway) in front of the share-ingress Service that terminates TLS with a wildcard `*.<shareDomain>` certificate, preserves the `Host` header, and routes to the Service. Access control to the link is your responsibility as part of configuring that ingress.

Share-ingress replaces the `Host` header with the in-cluster Service address, so an app that builds redirects, OAuth callbacks, or other absolute URLs should read the share host from `X-Forwarded-Host`. Share-ingress sets these forwarding headers, which requires mirrord operator and the share-ingress chart `3.245.0` or later:

* `X-Forwarded-Host` is the share host the visitor opened, with its port if the visitor's URL had one. It replaces any incoming value.
* `X-Forwarded-For` joins the incoming values into one header line and appends the address that share-ingress received the request from, which is your ingress.
* `X-Forwarded-Proto` and `X-Forwarded-Port` keep the values from your ingress when it sends `X-Forwarded-Proto`. Share-ingress reads `X-Forwarded-Proto` as a list and uses its first entry. When your ingress sends no `X-Forwarded-Proto`, share-ingress sets it to `https` and sets `X-Forwarded-Port` to `443`, replacing any port your ingress sent.
* A missing `X-Forwarded-Port` becomes the port of the share host if the visitor's URL had one, otherwise `80` when `X-Forwarded-Proto` is `http`, and `443` for any other value.
* When the request carries an RFC 7239 `Forwarded` header, share-ingress sets `host=` to the share host and `proto=` to the same protocol as `X-Forwarded-Proto` in every element, so frameworks that read `Forwarded` before `X-Forwarded-*`, such as Spring, also see the share host. Share-ingress doesn't add a `Forwarded` header when the request has none.

### Setup

1.  Configure the operator with the domain share hosts are minted under. This must match the `shareDomain` you give the share-ingress chart:

    ```yaml
    operator:
      previewEnv: true
      shareIngress:
        # Minted hosts look like <slug>.<shareDomain>. Enter without "*.".
        shareDomain: preview.example.com
    ```

2.  Install the `mirrord-share-ingress` chart. Install it **before** the first preview, since your ingress, DNS, and certificate point at its Service:

    ```bash
    helm install mirrord-share-ingress metalbear/mirrord-operator-share-ingress \
      --set shareIngress.shareDomain=preview.example.com \
      --set shareIngress.appDomain=example.com
    ```

    `appDomain` is where visitors land when a share link no longer resolves. A host with no live preview, such as an expired link or a mistyped host, gets a 404 page that redirects there after five seconds.

    To handle missing previews yourself instead, turn the redirect off (share-ingress chart 3.215.0 or later). The 404 page then only says "Preview not found", with no redirect, refresh, or JavaScript, and `appDomain` is not needed:

    ```bash
    helm install mirrord-share-ingress metalbear/mirrord-operator-share-ingress \
      --set shareIngress.shareDomain=preview.example.com \
      --set shareIngress.notFound.redirect=false
    ```

3.  Point a wildcard DNS record `*.preview.example.com` at your ingress, and create an Ingress with a wildcard certificate that routes to the share-ingress Service. A reference manifest (NGINX Ingress preserves the `Host` header by default):

    ```yaml
    apiVersion: networking.k8s.io/v1
    kind: Ingress
    metadata:
      name: mirrord-share-ingress
      namespace: mirrord
    spec:
      ingressClassName: nginx
      tls:
        - hosts:
            - "*.preview.example.com"
          secretName: share-ingress-tls
      rules:
        - host: "*.preview.example.com"
          http:
            paths:
              - path: /
                pathType: Prefix
                backend:
                  service:
                    name: mirrord-share-ingress
                    port:
                      number: 80
    ```

4.  Create the wildcard TLS secret the Ingress references, unless cert-manager (or your platform) already issues it:

    ```bash
    kubectl create secret tls share-ingress-tls \
      --cert=wildcard.crt --key=wildcard.key -n mirrord
    ```

### Stable share hosts

By default the slug carries a random suffix, so the link only exists once `mirrord preview start` prints it (replacing the session with a new image keeps it, stopping the session does not). Set `operator.shareIngress.stableSlugs` when you need the link before that - for example when a PR bot posts the preview URL built from the service name and PR number:

```yaml
operator:
  previewEnv: true
  shareIngress:
    shareDomain: preview.example.com
    stableSlugs: true
```

The per-service host is then `<service>--<key>.<shareDomain>`, where `<service>` is the target workload's sanitized `metadata.name` and `<key>` is the sanitized environment key: each part is lowercased, runs of other characters are collapsed to a single `-`, and leading or trailing `-` characters are trimmed. Because `--` cannot appear inside either sanitized part, it unambiguously separates the service name from the key. A preview of `deployment/web` with key `pr-myrepo-42` is reachable at `web--pr-myrepo-42.preview.example.com`, and if it is the first shareable session under that key it is also reachable at the global link `pr-myrepo-42.preview.example.com`.

DNS labels are capped at 63 characters. Short names stay `<service>--<key>.<shareDomain>`. When `<service>--<key>` exceeds 63 characters with `stableSlugs: true`, the operator shortens both names and adds a deterministic hash, so links for names over the limit can't be built in advance and should be read from the `preview URL` in the CLI output.

Since anyone who knows the service name and key can build the link, it is guessable. Only enable this when the ingress in front of `mirrord-share-ingress` authenticates every request.

A cluster allows one live session per host. Starting a second session under the same key for a workload with the same `metadata.name` (for example `web` in two namespaces, or a Deployment and a Rollout both named `web`), or with two keys that sanitize to the same value, fails right away with `share host <host> is already held by live preview session <namespace>/<name>`; stop that session, pick a different key, or leave `stableSlugs` set to `false`. Failed sessions and sessions being deleted do not hold their service host, so restarting the same service under the same key reuses the same link. A `Failed` session still keeps the key-level global link reserved for its own service until the session is deleted, so a new service cannot take the global link while the first session is `Failed`. Sessions that already have a host keep it when you turn the option on or off.

## Auto Scaling Idle Mode

Preview Environments can scale down to **zero pods while they receive no traffic**, then scale back up automatically when matching traffic arrives - without dropping that traffic. This makes long-lived
previews (for example, one per open PR) essentially free until someone actually uses them.

Enable it in the mirrord configuration:

```json
{
  "feature": {
    "preview": {
      "idle": {
        "start_idle": true,
        "sleep_after_secs": 300,
        "wake_timeout_secs": 90
      }
    }
  }
}
```

* `start_idle` - create the Preview Environment with zero pods. The first matching request or
  queue message starts the preview pods. `mirrord preview start` returns success as soon as the environment
  is ready to receive traffic, without waiting for a pod to run.
* `sleep_after_secs` - scale the preview pods to zero after this many seconds without traffic
  (minimum 30). When unset, the environment never idles automatically.
* `wake_timeout_secs` - How long an incoming request is held while the preview pods start before the request fails (default: 90 seconds).
  It also gives the image pull of a waking pod that long to succeed: a failed pull is retried
  instead of ending the environment, and only a pull still failing after `wake_timeout_secs`
  does. Raise it when your registry is slow or the image is large.

### Idle Behavior

An idle Preview Environment keeps listening: the traffic interception on the target and any
queue splits stay active even though the preview's pods are gone. When a request carrying the
environment's filter arrives, it is **held** while the pods start and answered by the preview
once ready - the caller just sees a slower first response. Queue messages don't need holding at
all: they wait in the environment's split queue/topic until the preview consumes them, so
nothing is lost either way. Temporal tasks for the preview wait in the operator, up to the
[task buffer cap](../sharing-the-cluster/queue-splitting/temporal.md#task-buffer-cap) on
operator `3.241.0` or later, and their Temporal timeouts keep running while the preview is idle.
On operator `3.248.0` or later, once the preview's queue is at the cap, the operator drops the
preview's new tasks of that kind, and the target's deployed worker keeps getting its own tasks.
Operators `3.241.0` to `3.247.0` instead stop polling that task queue for that task kind, so the
deployed worker gets none of those tasks either until the preview takes tasks again or ends.
With [Kafka branching](../sharing-the-cluster/queue-splitting/kafka.md#kafka-branching),
a message waiting on a branch topic the preview consumes starts the preview pods.

While idle, `mirrord preview status` shows the environment as `idle (waiting for traffic)`,
and the session's TTL keeps counting. Idle mode requires a wake source - incoming traffic
enabled, queues split, or Kafka branching enabled for a target that consumes Kafka queues - since
otherwise nothing could ever wake the environment.

Cluster administrators can cap how much traffic a waking environment may hold with these Helm
chart values (defaults: 512 protocol messages, 8 MiB of payload):

```yaml
operator:
  preview:
    idleHoldBufferMessages: 512
    idleHoldBufferBytes: 8388608
```

### Waking Idle Previews

```bash
mirrord preview wake -k pr-123
```

`mirrord preview wake` wakes every preview under the key in all namespaces, and waits until each one's pods are ready. Run it before tests that call an idle preview, so the first requests don't wait for its pods to start. A preview that is already running counts as ready. It finds the kube contexts the way [`mirrord preview down`](#stopping) does.

While the command runs, no preview under the key idles, and the `sleep_after_secs` countdown of each one starts over when it ends. A preview that a `mirrord exec` session pauses is skipped with a warning.

All flags are optional:

* `-k <key>` - the key of the previews to wake. Without it, the command finds the key the way [`mirrord preview down`](#stopping) does.
* `--timeout <secs>` - how long to wait for every preview to be ready. The default is the longest [`wake_timeout_secs`](#auto-scaling-idle-mode) of the previews under the key, counting 90 seconds for a preview that doesn't set it.
* `--no-wait` - return once the operator starts waking every preview, without waiting for its pods.

The command fails when a preview fails or isn't ready in time, and exits with `0` when there is nothing to wake.

With [multi-cluster](../using-mirrord/multi-cluster.md#preview-environments-in-multi-cluster) mirrord, run the command in the Primary cluster's context:

* With `replicas`, it also wakes the preview's replicas on the other workload clusters, and waits for them.
* A replica on a cluster whose operator can't be reached or is too old to wake previews, or that a `mirrord exec` session pauses, only gives a warning. A preview that fails on any cluster fails the command.
* In another cluster's context, the command doesn't wake the copies of previews that the Primary cluster runs, and names them in a warning.

`mirrord preview wake` requires mirrord `3.292.0` or later, and mirrord operator `3.239.0` or later with operator Helm chart `3.239.0` or later.

***

## Autoscaling Like the Target

Requires operator 3.240.0 or later and CLI 3.292.0 or later.

A Preview Environment runs a fixed number of pods by default: 1, or `feature.preview.replicas`.
When the target is scaled by a `HorizontalPodAutoscaler`, the preview can scale the same way: the
operator copies the target's autoscaler (its metrics, thresholds, and scaling behavior) onto the
preview's pods.

Autoscaling is off by default. Turn it on in the mirrord configuration:

```json
{
  "feature": {
    "preview": {
      "autoscale": { "min": 4, "max": 12 }
    }
  }
}
```

* `"autoscale": true` copies the target's autoscaler, scaling from 1 pod up to the target's
  maximum.
* `{ "min": 4, "max": 12 }`, or `{ "max": 12 }`, copies it within these bounds. `min` is 1 when
  unset, `max` is the target's maximum when unset, and `1 <= min <= max` must hold.
* `autoscale` and `replicas` can't both be set.

The copy keeps the target's `Resource`, `ContainerResource`, and `Pods` metrics, which measure the
preview's own pods. `Object` and `External` metrics measure something outside the preview and are
left out; a target whose autoscaler has only those counts as having none. Preview pods are never
`Ready`, which the autoscaler treats as still starting for CPU utilization, so a CPU-based
autoscaler doesn't scale the preview yet; memory and custom pod metrics do.

The preview's autoscaler is created with the environment and deleted with it. A target without
an autoscaler fails the environment, with the error naming the target. `mirrord preview start`
prints the preview's bounds once it is ready:

```
    * autoscale 4-12
```

When the target autoscales but the preview doesn't, `mirrord preview start` says so, so the
difference isn't a surprise:

```
    * deployment/apisvc autoscales in the cluster (2-10 pods). Its preview runs 1 pod. To match,
      set `feature.preview.autoscale` in mirrord.json.
```

With [idle mode](#auto-scaling-idle-mode), an idle environment still scales to zero pods, which
puts its autoscaler to sleep. A woken environment starts at `min` pods, and the autoscaler takes
over from there.

`mirrord preview up` has the same setting in `mirrord-up.yaml`, for every service under `common`
and per service under `services`. See
[`preview`](../using-mirrord/multiple-concurrent-sessions.md#preview) in the `mirrord up`
reference.

***

## Targeting Scaled-to-Zero Services

A Preview Environment that only splits queues can target a workload (Deployment, Argo Rollout,
or StatefulSet) with **no running pods**. (A [CronJob target](#targeting-cronjobs) never needs
running pods either.) This is useful when your consumers are auto-scaled on
queue lag (for example with KEDA) and sit at zero replicas until messages arrive. The split needs nothing from a live pod: topic and
consumer group are read from the workload's spec, and messages flow through the queue itself.
Matching messages reach the preview pod right away; unmatched ones wait on the target's
temporary queue and are consumed when the service scales back up, whose new pods start with the
split configuration already applied. For Temporal, unmatched tasks wait in operator memory
instead, and once they reach the
[task buffer cap](../sharing-the-cluster/queue-splitting/temporal.md#task-buffer-cap)
(operator `3.241.0` or later) the split stops polling that task queue for that task kind, the
preview's matching tasks included, until the target takes tasks; another split on the same task
queue keeps polling. With
`operator.manageKedaScaledObjects` set, the split keeps the target at one replica.

See [Autoscaled Targets with KEDA](../sharing-the-cluster/queue-splitting.md#autoscaled-targets-with-keda)
to see how KEDA autoscaling works with queue splitting.

A preview that also uses HTTP filtering or DB branching still needs a running target pod:
traffic is intercepted at the target's pods, and branch overrides are built from the env values
the running container sees. Such a session is rejected at creation with
`no Pod is ready to be a session target` - nothing partial is created. Idle mode (above) scales
the *preview's* pods to zero; this is about the *target's* pods, and the two combine freely.

***

## Targeting CronJobs

A Preview Environment can target a CronJob, so a flow that depends on a scheduled job (a
nightly scan, a report generator, a cleanup) can be previewed with your image too:

```bash
mirrord preview start -t cronjob/nightly-scan -i myrepo/scan:pr-4821 -k pr-4821 -f mirrord.json
```

Instead of a Deployment, the operator creates an isolated CronJob named after the session. It
copies the source CronJob's job settings (concurrency policy, history limits, deadlines, time
zone) and pod spec, swaps in your image, and applies the same environment overrides, database
branches, and file mounts any other preview gets. The copy is never suspended, even when the
source is, and the source CronJob is not modified. Kubernetes caps CronJob names at 52
characters, so when the session name is longer (a long source CronJob name pushes it there),
the preview CronJob gets a shortened name: the start of the session name plus the first 8
characters of the session's uid. Find it by its `preview.metalbear.co/session-uid` label; both
the session and its CronJob live in the target's namespace:

```bash
kubectl get cronjobs -n <namespace> -l preview.metalbear.co/session-uid=$(kubectl get previewsession <session> -n <namespace> -o jsonpath='{.metadata.uid}')
```

Right after creating it, the operator triggers the CronJob once, so you see a run immediately
instead of waiting for the next scheduled time. The run is a Job named `<cronjob>-start`,
marked with the `cronjob.kubernetes.io/instantiate: manual` annotation like a
`kubectl create job --from=cronjob/...` run. After that, the CronJob keeps running on its
schedule until the session ends, and every Job and pod it created is deleted with the session.

Set `feature.preview.cronjob.trigger_on_start` to `false` to skip that immediate run, for jobs
whose timing matters (a report that must only run in its window, a job that assumes the
previous scheduled run finished). The preview then runs on its schedule alone.

The schedule is inherited from the source CronJob. Override it with
`feature.preview.cronjob.schedule`, in Kubernetes CronJob syntax:

```json
{
  "target": "cronjob/nightly-scan",
  "feature": {
    "preview": {
      "image": "myrepo/scan:pr-4821",
      "cronjob": {
        "schedule": "*/30 * * * *",
        "trigger_on_start": true
      }
    }
  }
}
```

Omit `cronjob` (or set `schedule` to `null`) to keep the source schedule. A schedule that is
not five fields or a `@hourly`-style macro is rejected before anything is created; the API
server validates the field contents when the CronJob is created, and its message becomes the
session's failure message.

A CronJob preview has no long-running pod, so `feature.network.incoming` is ignored (with a
warning), `feature.preview.idle` is rejected, and `feature.preview.replicas` does not apply.
Database branch parameters with a `value_pattern` need a running target pod to read the
runtime value from, which a CronJob does not have, so they are rejected as well; plain
variable parameters work.

[Code sync](preview-environments-code-sync.md) doesn't support CronJob targets.

Requires operator 3.205.0 or later and CLI 3.256.0 or later, plus `create`, `delete`, and
`patch` on `batch/cronjobs` and `create` on `batch/jobs` for the operator, which the Helm chart
grants when `operator.previewEnv` is enabled.

***

## Building a Preview From Your Manifests

By default the preview pod is a copy of the target's live pod spec. Pass `--resource` to build
it from the Kubernetes manifests you already keep for the service instead. This is useful when
a pull request changes the Deployment or its ConfigMaps along with the code, and the preview
should run with those changes before they are deployed:

```bash
mirrord preview start -t deployment/app -i myrepo/app:pr-123 -k pr-123 --resource ./k8s/
```

`--resource` takes a file or a directory (only the `*.yaml` and `*.yml` files directly in it
are read) and can be repeated. The same list can live in the config as
`feature.preview.spec_resources`:

```json
{
  "target": "deployment/app",
  "key": "pr-123",
  "feature": {
    "preview": {
      "image": "myrepo/app:pr-123",
      "spec_resources": ["./k8s/app-deployment.yaml", "./k8s/configmap.yaml"]
    }
  }
}
```

mirrord only takes what can affect the preview pod from the files:

1. **The target itself.** Its pod template becomes the preview pod's spec, with your image.
   When the files do not define the target, the live one is used.
2. **The ConfigMaps and Secrets the pod uses**, through `env`, `envFrom`, or volumes.

Everything else in the files, such as an Ingress or another Deployment, is skipped, even when
it changed. Objects that are identical to what is live are skipped too:

```
Using deployment/app from ./k8s/app-deployment.yaml as the preview pod spec.
Applying 2 of 3 in-scope resources from ./k8s/ (1 unchanged, skipped):
deployment/app changed
configmap/app-config new
secret/app-tls unchanged, skipped
```

Live objects are never changed. A changed or new ConfigMap or Secret is created as a copy that
belongs to the preview, the preview pod uses the copy, and the copy is deleted when the preview
ends. The real app keeps using the originals. Secret values are sent to the operator the same
way as `secret_mounts`: they are stored in a Secret owned by the session, never on the
`PreviewSession` resource.

Before creating anything, mirrord checks the files:

* A file that is not valid YAML fails with its line and column, before the cluster is contacted.
* Every changed object is validated by the cluster with a dry run, which creates nothing. If
  the cluster rejects one, the command stops with the API server's reason and nothing is
  created. A preview that is already running with the same key is left as it is.

The comparison and the dry runs use your own credentials, not the operator's, so the operator
reads none of your Secrets for them. (A running preview is different: when the target's split
config reads queue names from a `secret` volume, the operator reads that Secret of the pod and
copies it for the preview.) For the full check you need:

* `get` on the target and on the ConfigMaps and Secrets its pod uses, to compare them.
* `create` on the target's kind, ConfigMaps, and Secrets, for the dry runs (they create
  nothing).

A CI identity that deploys the service usually has both. The `mirrord-operator-user` role alone
has neither. The comparison and dry runs still go ahead without them: mirrord says which objects
it could not read or validate, uses the version from your files for those, and an object the
cluster rejects fails the preview when the operator creates it, instead of before anything is
created. From Operator 3.245.0 the preview itself still needs the reads in
[Prerequisites](#prerequisites): `get` on the target workload and on every ConfigMap and Secret
the target's pods read that your files do not supply. Three features read the live objects
even when your files supply a copy, so they need `get` on those too:

- A database branch `value_pattern` override reads everything the live container's env reads,
  in the target's template and in every running target pod.
- A queue split that rewrites the target's env reads the ConfigMaps that env reads.
- A queue split that fills a file your copy lacks reads the target's volume.

In multi-cluster from Operator `3.248.0`, these reads are checked only where a cluster checks the creator itself, see
[Access Control](../using-mirrord/multi-cluster.md#access-control).

Running `mirrord preview start` again with the same key replaces the preview, built from the
current files.

### Comparing Your Manifests With the Cluster

`mirrord preview diff` runs the same checks and prints what differs for each object, without
creating anything:

```bash
mirrord preview diff -t deployment/app --resource ./k8s/
```

```
deployment/app from ./k8s/app-deployment.yaml: changed
  ~ spec.template.spec.containers[app].env[LOG_LEVEL].value
      - "info"
      + "debug"
configmap/app-config from ./k8s/configmap.yaml: new
  + data.FEATURE_FLAG: "on"
secret/app-tls from ./k8s/secret.yaml: changed
  ~ data.tls.key: (value hidden, changed)
ingress/web from ./k8s/ingress.yaml: outside the target's scope, skipped
```

Secret values are never printed, only whether each one changed.

#### Building a Preview From a Helm Chart

If the service is deployed with Helm, pass the chart instead of plain manifests. mirrord renders
it with `helm template` on your machine and then handles the rendered objects exactly like
`--resource`: only the target and the ConfigMaps and Secrets its pod uses, only where they differ
from what is live. This is useful when a pull request changes the chart or its values along with
the code:

```bash
mirrord preview start -t deployment/app -i myrepo/app:pr-123 -k pr-123 \
  --chart ./chart --values ./values-qa.yaml
```

`--values` can be repeated and is applied in order, like `helm template -f`. Without it the chart
is rendered with its own `values.yaml`, and mirrord says so, because that may not match what is
deployed:

```
Rendering ./chart with its default values.yaml only (no --values given).
This may not match what is deployed in your environment.
```

The chart is rendered under the target's namespace and, by default, the target's name as the
release name. Charts usually build object names from the release name, so when your release is
not named after the target, pass `--release-name <name>`. Otherwise the rendered Deployment comes
out under another name, falls outside the target's scope, and the preview runs the live spec;
mirrord points this out when a chart defines no object matching the target.

`--chart` can be combined with `--resource`, and works with `mirrord preview diff` the same way.
The same settings can live in the config as `feature.preview.helm`:

```json
{
  "target": "deployment/app",
  "key": "pr-123",
  "feature": {
    "preview": {
      "image": "myrepo/app:pr-123",
      "helm": {
        "chart": "./chart",
        "values": ["./values-qa.yaml"]
      }
    }
  }
}
```

Rendering needs the `helm` binary on your `PATH`, and `--chart` takes a local chart directory or
packaged `.tgz`; charts from a repository or `oci://` registry are not fetched, so `helm pull`
them first. Without `helm`, or with a chart `helm template` rejects, the command stops before
anything is created and quotes Helm's error. Running `helm template` yourself and passing the
output with `--resource` gives the same result.

`--resource` and `--chart` are not supported with a management-only multi-cluster operator yet,
because the target lives in another cluster than the one the CLI talks to. `--resource` requires
CLI 3.271.0 or later and `--chart` CLI 3.275.0 or later, both with operator 3.218.0 or later;
with an older operator the CLI refuses them instead of starting a preview from the live spec.

#### With `mirrord preview up`

`mirrord preview up` has no `--resource` or `--chart` flags. Set `feature.preview.spec_resources`
or `feature.preview.helm` in each service's `config_patch` instead:

```yaml
services:
  api:
    target:
      path: deployment/api
    run:
      command: ["node", "server.js"]
    config_patch:
      feature:
        preview:
          spec_resources: ["./api/k8s/"]
  web:
    target:
      path: deployment/web
    run:
      command: ["npm", "start"]
    config_patch:
      feature:
        preview:
          helm:
            chart: "./web/chart"
            values: ["./web/values-qa.yaml"]
```

`run` is required in `mirrord-up.yaml` even though `mirrord preview up` ignores it. Each
service's preview is then built from its own files, with the same checks as
`mirrord preview start`. A service without either setting gets a copy of its target's live
spec. Relative paths are read from the directory `mirrord preview up` runs in, not from the
directory of the `mirrord-up.yaml`.

***

## Preview Environment Workflow

![Preview Environment Creation Workflow](../.gitbook/assets/create-env.svg)

![Preview Environment Modification Workflow](../.gitbook/assets/modify-env.svg)

***

## Details

### Readiness

Pods created by Preview Environments will never be in the "Ready" state, this is intentional. mirrord inserts a [`readinessGate`](https://kubernetes.io/docs/concepts/workloads/pods/pod-lifecycle/#pod-readiness-gate) in the created pod that will never evaluate to `"True"` to prevent the target's `Service` from routing traffic to it, since that requires the pod to be ready. This allows the preview pod to copy all the labels/annotations present in the target's pod spec without worrying about the `Service`'s selector(s).

### Service Meshes

On mesh-injected targets the preview pod gets a sidecar like any other pod, and the sidecar would normally capture the operator's incoming connections - the ones delivering the session's matched requests - and reject them (for example under `STRICT` mTLS). The operator therefore annotates the preview pod with [`traffic.sidecar.istio.io/excludeInboundPorts`](https://istio.io/latest/docs/reference/config/annotations/) (Istio) and [`config.linkerd.io/skip-inbound-ports`](https://linkerd.io/2/reference/proxy-configuration/) (Linkerd) for the session's subscribed ports. The sidecar stays in the pod, so the preview app's outgoing traffic still goes through the mesh, and ports already excluded on the target's template are preserved.

Only Istio and Linkerd are handled automatically. On another mesh (for example Kuma), the preview pod's sidecar still captures the operator's incoming connections and preview-matched requests fail. If you run a mesh we don't handle yet, please [reach out](https://metalbear.com/slack) so we can add support for it. In the meantime, if your mesh has an inbound-port-exclusion annotation, a cluster administrator can set it for all preview pods through the operator's preview pod configuration, pointing it at the ports your previews serve.

### Pod Labels and Annotations

Preview pods start from the target's pod template, so they keep its labels and annotations. Cluster admins can add their own to every preview pod with `operator.preview.labels` and `operator.preview.annotations` in the operator's Helm values. This is useful when a cluster-wide tool reads pod metadata - for example Karpenter, which otherwise deletes a preview pod while it consolidates an underutilized node:

```yaml
operator:
  preview:
    annotations:
      karpenter.sh/do-not-disrupt: "true"
    labels:
      team: platform
```

A value set here wins over the same key from the target's template. Previews started after the change pick them up; the operator reads these values when it starts, so restart it after changing them. Database branches a preview creates take their metadata from the branch config instead - see [Branch Pod Labels and Annotations](../sharing-the-cluster/db-branching.md#branch-pod-labels-and-annotations).

### Resources

Preview Environments consist of a Deployment, to manage and maintain the underlying pods, and a [Headless Service](https://kubernetes.io/docs/concepts/services-networking/service/#headless-services), to route traffic to the dynamic set of pods. Because the Service doesn't have a Cluster IP, exhaustion of IP addresses when deploying a large number of Preview Environments is not a concern.

A preview of a [CronJob target](#targeting-cronjobs) consists of a CronJob and the Jobs it creates instead, with no Service.

Preview pods count against the namespace's ResourceQuota like any other pod. With operator `3.247.1` or newer, what happens when the quota refuses a preview pod depends on whether waiting can help:

- **The quota can never admit the pod.** Either the pod asks for more than the quota allows the whole namespace, or a container lacks requests or limits that the quota asks for. A third case: the cluster admits a resource or a scope, such as a PriorityClass, only under a quota, and no quota in the namespace covers it. The preview fails at once, and `mirrord preview start` or `mirrord preview up` prints the reason. A preview that wakes from idle or resumes from a pause fails the same way, and its status shows the reason. For example:

  ```text
  Preview session failed: the ResourceQuota check of namespace `<namespace>` refuses the preview pod for good: <the API server's message>; the quota asks for requests or limits that a container of the pod does not set, so ask an admin to add a LimitRange that sets defaults for them
  ```

  The sync containers of a [code sync](preview-environments-code-sync.md#operator-setup) preview take their requests and limits from `operator.preview.codeSync.sidecarResources` in the operator chart of each cluster that runs preview pods.

- **The quota is full.** The preview waits until other pods of the namespace end, and its Ready condition shows the refusal meanwhile. If `feature.preview.creation_timeout_secs` runs out first, mirrord `3.300.0` or newer prints the refusal with the timeout, and older CLIs print the timeout alone. `mirrord preview wake` gives up after its `--timeout`, by default the preview's `wake_timeout_secs`.

The preview reads a refusal only while it has no pod at all. Once one pod exists, the preview is ready when every pod it has is ready.

A pod the quota refuses after that shows only on the preview's Deployment, which is named after the session the CLI prints: `kubectl describe deployment <session> -n <namespace>`. That covers a second or later pod of `feature.preview.replicas`, even while the first still starts, a scale-up, and a replacement. The `mirrord-operator-user` role cannot read Deployments, so ask an admin if your own roles don't either.

The preview reads the first refusal the namespace gives its pod and keeps it. Two cases make it wait as for a full quota, even when the pod can never fit:

- A quota created moments before the preview starts first answers that its usage is not counted yet.
- Two quotas refuse the pod, one full and one it can never fit, and the API server names the full one first. Which one comes first varies.

In a multi-cluster setup, the operator of each cluster that runs preview pods needs `3.247.1` or newer. A quota that can never admit the pod on one cluster fails the preview on every cluster.

In the multi-cluster [`replicas`](../using-mirrord/multi-cluster.md#preview-environments-in-multi-cluster) preview mode, a full quota on a cluster other than the [Default cluster](../using-mirrord/multi-cluster.md#default-cluster) does not fail the preview start. The CLI waits about a minute for that cluster, prints ``some clusters are not serving the preview yet: <cluster> (Waiting). The operator continues bringing them up; run `mirrord preview status` to re-check``, and succeeds without the reason. The refusal is on the Ready condition of the preview's copy on that cluster, and its pods start once the quota there has room.

A CronJob preview does not wait for its Jobs' pods, so a refused Job pod does not fail it.

Operators older than `3.247.1` wait until `feature.preview.creation_timeout_secs` runs out and fail with a timeout.

### Interaction with `mirrord exec`

If you start a local `mirrord exec` session against the same target and with the same Environment Key as an active Preview Environment, the local session takes precedence.

In that case, mirrord temporarily pauses the conflicting Preview Environment so the local session can receive the matching traffic. `mirrord preview status` then shows it as `paused`. An operator older than `3.250.0` keeps showing the status from before the pause. When the local session ends, the Preview Environment is resumed automatically.

This happens when both sessions steal traffic, and either the local one has no `http_filter` or both have a `header_filter` that selects the requests of that key. An operator older than `3.249.1` compares the text of the filters, so with such an operator, give both sessions the same `header_filter`. In a multi-cluster setup, the operator of the cluster that runs the preview's pods decides.
