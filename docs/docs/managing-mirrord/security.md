---
title: Security
date: 2022-07-10T08:48:57.000Z
lastmod: 2026-10-02T00:00:00.000Z
draft: false
images: []
linktitle: Security
menu:
  docs:
    teams: null
weight: 510
toc: true
tags:
  - team
  - enterprise
description: "How mirrord for Teams handles your data, access control, and compliance, for security teams that evaluate it."
---

# Security

{% hint style="info" %}
This discussion is only relevant for users on the Team and Enterprise pricing plans.
{% endhint %}

Love using mirrord but need help getting your security team on board? Talk to one of our technical experts!

<a href="https://metalbear.com/contact/" class="button primary">Get Security Support</a>

You can also visit our [Trust Center](https://trust.metalbear.com) for an overview of MetalBear's security posture, certifications, and compliance documentation.

## I'm a Security Engineer evaluating mirrord for Teams, what do I need to know?

* mirrord for Teams is completely on-prem. The only data sent to our cloud is license verification and usage metrics (see [details below](#what-data-does-the-mirrord-operator-send-to-metalbear-cloud)), which can be customized or disabled upon request. Usage metrics include developer usernames and session targets when identity sharing is on. It's ticked by default when an admin creates a key at app.metalbear.com, and a key that `mirrord operator install` creates keeps the organization's earlier choice. Your organization can turn it off to keep the metrics anonymized.
* mirrord does not require root permissions on the user's machine.
* mirrord for Teams uses Kubernetes RBAC: a developer can only use mirrord on a target if you grant them access to it through the `targets` resource, on top of `get` on the workload. That grant gives them the target's environment variables, including secrets, its files and its traffic. See [What can a developer access through mirrord?](#what-can-a-developer-access-through-mirrord). With an Operator older than `3.245.0`, preview environments are the exception described in [Previews](#previews). So are multi-cluster previews from `3.248.0`: a workload cluster set to `creatorCheck: primary` runs a copy the Primary checked without asking for `get` on the workload, and so does a Primary that is also the Default cluster for its own copy. See [Previews](#previews) for which clusters still check.
* Communication between the mirrord client and the mirrord Operator takes place over your existing Kubernetes API. If you’ve configured your cluster to encrypt this communication (as is commonly done), then mirrord for Teams’ client-server communication is encrypted as well.
* mirrord for Teams defines a new CRD that can be used to limit access and use of mirrord, with plans of more fine-grained permissions in the future.
* The operator requires permissions to create a pod with the following capabilities in its Kubernetes namespace:
  * `CAP_NET_ADMIN` - for modifying routing tables
  * `CAP_SYS_PTRACE` - for reading the target pod's environment variables
  * `CAP_SYS_ADMIN` - for joining the target pod's network namespace
* The operator requires exclusions from the following gatekeeper policies:
  * `runAsNonRoot` - to access target pod's filesystem
  * `HostPath volume`/`Sharing the host namespace` - to access target pod's file system and networking
* With the alpha [MetalBear Cloud sessions-manager](../using-mirrord/beyond-kubernetes/metalbear-cloud.md), workloads outside Kubernetes authenticate with a MetalBear API key exchanged for short-lived tokens, developers with their MetalBear account through `mirrord login`, and every session is scoped to your organization. See [How do workloads outside Kubernetes authenticate to MetalBear Cloud?](#how-do-workloads-outside-kubernetes-authenticate-to-metalbear-cloud).
* On the Enterprise plan, with the alpha [Operator-hosted sessions-manager](../using-mirrord/beyond-kubernetes/operator-hosted.md), workloads outside Kubernetes, such as Amazon ECS tasks, reach the Operator through your EKS API server as Kubernetes identities mapped from their IAM roles, with no shared secrets. See [How do ECS workloads authenticate to the Operator?](#how-do-ecs-workloads-authenticate-to-the-operator).
* The Operator's own permissions are listed in [What can the Operator access in my cluster?](#what-can-the-operator-access-in-my-cluster), with how to limit it to some namespaces.
* What a developer can reach in a target through mirrord, and how to limit each part, is in [What can a developer access through mirrord?](#what-can-a-developer-access-through-mirrord).
* Operator activity is logged per session, including the Kubernetes user, the target, and the traffic filter in use. See [Auditing mirrord usage](#how-do-i-audit-mirrord-usage).
* On the Enterprise plan, mirrord can run in air-gapped clusters, and you can turn off usage telemetry. See [Air-gapped operation](#can-mirrord-run-air-gapped).
* Released container images and CLI binaries carry signed SLSA Build Level 2 provenance, so you can verify what you pulled before installing it. See [How is the Operator built and distributed](#how-is-the-operator-built-and-distributed).
* Missing anything? Feel free to ask us on [Slack](https://metalbear.com/slack) or hi@metalbear.com

## What can the Operator access in my cluster?

The Operator runs in the `mirrord` namespace with the `mirrord-operator` ClusterRole. By default, it can:

* Read nodes, and read pods, services and workloads (Deployments, StatefulSets, ReplicaSets, Jobs, CronJobs and Argo Rollouts) in every namespace.
* Create and delete pods and jobs, to run mirrord agents.
* Patch and scale Deployments, StatefulSets, ReplicaSets and Argo Rollouts, for features such as [copying a target](../using-mirrord/copy-target.md).
* Create `SubjectAccessReview`s, to check each developer's permissions.

It has no wildcard rules, and it can't impersonate users or change RBAC. It reads Secrets and ConfigMaps only if you turn on queue splitting or database branching. Other features, such as preview environments, add the permissions they need when you turn them on. For the full list, see the chart's [Operator rules](https://github.com/metalbear-co/charts/blob/main/mirrord-operator/templates/_operator-rules.tpl).

Developers can only use mirrord on targets their own RBAC lets them `get`. See [How do I configure Role Based Access Control for mirrord for Teams?](#how-do-i-configure-role-based-access-control-for-mirrord-for-teams). In [multi-cluster](../using-mirrord/multi-cluster.md#access-control) mode, this check doesn't apply to sessions: anyone who can reach the Primary cluster's Operator can target workloads on every connected cluster. Control who can reach it with RBAC on the Primary cluster, and use [policies](../sharing-the-cluster/policies.md) to block specific operations, such as stealing traffic, on particular targets. Previews are checked on each workload cluster from Operator `3.245.0` to `3.247.0`. From `3.248.0`, with `operator.multiCluster.preview.creatorCheck: primary`, the default, the Primary checks the creator's `targets` grant for previews, and a workload cluster checks the creator itself only where [Previews](#previews) says so, such as under `eachCluster`.

### Limiting the Operator to some namespaces

If you install with the Helm chart, set `namespaced: true` and list the namespaces in `allowedNamespaces`:

```yaml
namespaced: true
allowedNamespaces:
  - team-a
  - team-b
```

The `mirrord-operator` ClusterRole then keeps only the rules for cluster-scoped resources, such as nodes and `SubjectAccessReview`s. The rules for pods, workloads and Secrets move to a Role in each listed namespace and in the Operator's own namespace, and the Operator refuses sessions in any other namespace. The namespaces must exist before you install. If you set `agent.extraConfig.namespace`, `operator.applicationPauseAutoSync` or `operator.suspendFluxControllers`, also list the agent, Argo CD or Flux namespaces. This mode doesn't work with multi-cluster.

## What can a developer access through mirrord?

A developer who can use mirrord on a target gets what the target's process has: its environment variables, files, traffic and network. Each part below says how to limit it.

### Which targets a developer can use

Grant access through RBAC on the `targets` resource, per namespace or per target with `resourceNames` (see [How do I limit user access to a specific target?](#how-do-i-limit-user-access-to-a-specific-target)).

* In [multi-cluster](../using-mirrord/multi-cluster.md#access-control) mode, the Operator doesn't check `get` on the workload for sessions: `targets` access on the Primary cluster decides, and it covers that target on every connected cluster. To block operations on a specific cluster, use policies on that cluster. From Operator and chart `3.248.0` on the Primary and the workload clusters, the Primary also decides for a preview's copies on the other clusters, unless the chart of that cluster or of the Primary sets `operator.multiCluster.preview.creatorCheck` to `eachCluster` (see [Previews](#previews)).
* Label targets check `list` on pods instead of `get` on a workload, and a `label` grant covers every label selector in the namespace. When a label target runs on several clusters, from Operator `3.249.0` on the Primary, the `label` grant there decides alone, for the pods of every connected cluster.

### Targetless sessions

A targetless session needs access to the `targetless` target and `get` on the namespace, and the developer's outgoing traffic leaves from inside the cluster.

* To block targetless sessions, leave `targetless` out of the `targets` `resourceNames`.
* To limit where their traffic goes, use an [outgoing traffic policy](../sharing-the-cluster/outgoing-traffic-policies.md) whose `targetPath` is `targetless`.

### Previews

A preview's pods read every ConfigMap and Secret that the workload reads. From Operator `3.245.0`, the Operator records who created each preview, including one created directly with `kubectl` (under a chart older than `3.248.0`, not while the Operator can't answer, see [Previews and SSO](sso.md)), and builds it only when that user may start a mirrord session on the target and may `get` each of those ConfigMaps and Secrets. So `targets` limits previews the way it limits sessions, even though the per-target roles that the Helm chart creates grant `previewsessions` for the whole namespace. In multi-cluster mode, from Operator `3.248.0` with `operator.multiCluster.preview.creatorCheck: primary` on the Primary, the Primary checks the creator's `targets` access when the preview is created or an edit changes its creator, its target or the namespace of its workloads, and the workload clusters on Operator and chart `3.248.0` or later don't check the workload, ConfigMaps and Secrets of a preview it recorded, nor does a Primary that is also the Default cluster for its own copy. A workload cluster older than `3.248.0` still checks them, and so does every cluster for a preview created before the Primary's upgrade, until the Primary records its check at a later update it sees, such as a spec edit. The Primary checks the creator of every recorded preview again when it starts and 10 minutes after that, and removes the record when the creator fails, and keeps it while the check gets no answer, an authorizer that fails to decide included; each copy on a cluster set to `primary`, or on a Primary that is also the Default cluster, whose record goes starts again and checks the creator on its own cluster, where it fails unless the creator is bound there. A cluster set to `eachCluster` checks the creator against its own RBAC, ConfigMaps and Secrets included. Under a Primary set to `eachCluster` every cluster does too: that Primary removes every record on its previews, and each copy that trusted one starts again. See [Multi-cluster previews](sso.md#multi-cluster-previews) for the full list.

With an older Operator, `targets` doesn't limit previews: a developer who can create `previewsessions` in a namespace can preview any workload in it, including the Secrets it reads. The Operator checks `get` on the workload and on its ConfigMaps and Secrets only for a developer logged in through single sign-on. Grant `previewsessions` only to users who may read those Secrets, or upgrade.

On a multi-cluster Primary that is not the Default cluster, before Operator `3.247.0`, a developer who can create `previewsessions` in the operator's namespace can name any namespace for the preview, and the Operator creates, wakes and reads the logs of its copies there. See [Access Control](../using-mirrord/multi-cluster.md#access-control) for the grant `3.247.0` asks for.

### Incoming traffic

Developers can mirror requests to the target, or steal them with or without an HTTP filter.

* To stop either, block `mirror`, `steal` or `steal-without-filter` with a [policy](../sharing-the-cluster/policies.md#blockable-features).
* To make every steal filter by header, block `steal-without-filter` and require a header filter pattern, such as `^baggage: .+`, with a [network policy](../sharing-the-cluster/policies.md#network-policy). The pattern checks the filter's form, not whose requests it matches, and it doesn't apply to mirroring.

### Outgoing traffic and DNS

Connections from the developer's process leave from the target's network, and names resolve through it.

* To allow only the destinations developers need, add allow rules to an [outgoing traffic policy](../sharing-the-cluster/outgoing-traffic-policies.md): with no rules, every destination is allowed. Rules match TCP and UDP connections by CIDR, hostname and port.
* DNS lookups and Unix sockets aren't covered.

### Environment variables and files

Developers get the target's environment variables, including those set from Secrets, and its files, including mounted Secrets and the service account token. Files are read, and written if the developer's config allows it.

The [env policy](../sharing-the-cluster/policies.md#env-policy) excludes variables by name or pattern from the variables mirrord fetches. The [fs policy](../sharing-the-cluster/policies.md#fs-policy) makes paths read-only, local or not found. These policies should not be relied upon for security, and should instead be considered convenience policies: the Operator checks the fs policy only when a file is opened by its path, and it matches the path text that the application sends, so a path with `..` or one that goes through a symlink reaches a file that a rule names.

### Database branches and queues

Database branches can copy data from the source database, and split queues send matching messages to the developer. Limit them with the [db branching policy](../sharing-the-cluster/policies.md#db-branching-policy) and the [split queues policy](../sharing-the-cluster/policies.md#split-queues-policy).

### Copy targets

A policy's blocks and its env, fs, network and split queues rules skip copy-target sessions unless it sets `appliesToCopyTargets: true`. The `copy-target-scale-down` block and the db branching rules always apply. In multi-cluster mode, the policies on the connected clusters apply to copy-target sessions whatever `appliesToCopyTargets` says.

The `copy-target-scale-down` block refuses every copy target of a matching workload, including copies that don't scale it down. In multi-cluster mode, the Operator reads it from the Primary cluster.

### Where session data goes

Traffic, environment variables and files from a session reach the machine mirrord runs on. If your data loss prevention tools don't cover developer laptops, run mirrord on a machine they do cover, such as a cloud development environment or a remote desktop.

### Audit and credentials

Sessions through the Operator on Kubernetes targets are logged with the developer's Kubernetes user and the target, as JSON by default, so you can send them to your SIEM (see [How do I audit mirrord usage?](#how-do-i-audit-mirrord-usage)).

* To make sure every session goes through the Operator, see [How can I prevent users from using mirrord without going through the Operator?](#how-can-i-prevent-users-from-using-mirrord-without-going-through-the-operator).
* To keep cluster credentials off developer machines, set up [single sign-on](sso.md) (Enterprise): developers keep an Operator login token instead of a kubeconfig.

### Workloads outside Kubernetes

For [targets outside Kubernetes](../using-mirrord/beyond-kubernetes/README.md), such as Amazon ECS tasks (alpha):

* In the Operator-hosted mode, developers need `proxy` on `serverlessclientassignments` and `get` on `serverlessdataplanes`. The built-in mirrord user roles grant both, for every service, once sessions-manager is on (see [Developer access](../using-mirrord/beyond-kubernetes/operator-hosted.md#developer-access)). To limit developers to some services, set `operator.sessionsManagerUserRbac: false` in the Helm chart, then grant `proxy` on `serverlessclientassignments` with `resourceNames` listing each `<environment>.<service>` as lowercase slugs, such as `staging-eu.payments-api`, and `get` on `serverlessdataplanes`, through your own ClusterRole and a ClusterRoleBinding to those developers.
* Sessions on these targets aren't in the Operator's session logs. In the Operator-hosted mode, developers who connect with a kubeconfig go through your cluster's API server, so its audit log records their requests under their Kubernetes user when API server audit logging is on. Developers logged in with single sign-on connect to the Operator directly, so the API server audit log doesn't include them.
* In the MetalBear Cloud mode, any developer signed in to your organization with `mirrord login` can target any workload registered in it. Control access through your organization's members, and give the API key only to workloads you want developers to reach.
* In the MetalBear Cloud mode, session traffic is relayed through MetalBear's hosted sessions-manager. To keep it in your own infrastructure, use the Operator-hosted mode (Enterprise).
* Policies, including the env and fs policies, don't apply to these targets: developers can get every environment variable the application container starts with, including those the platform injects from secrets.

## How do I audit mirrord usage?

The Operator logs an event for every session at `INFO` level, which is the default log level. To get these in a form your logging or SIEM stack can ingest, set `operator.jsonLog` to `true` in the Operator Helm chart values.

See [Monitoring](monitoring.md) for the full field reference and for Prometheus, OpenTelemetry, DataDog, Grafana, and fluentd/Elasticsearch integration.

Logged events include `Session Start`, `Session End`, `Port Steal`, `Port Mirror`, `Port Release`, and `Copy Target`. Fields relevant to an audit trail include:

* `client_user` - the Kubernetes user of the client, resolved via Kubernetes RBAC
* `client_hostname`, `client_name`, `client_id` - identity of the machine and client certificate
* `target` - the session's target
* `session_id`, `session_duration` - correlation and length of each session
* `http_filter` - the client's configured HTTP filter

Together with the session start and end times, these fields let you attribute mirrord sessions to individual Kubernetes users and targets, including when several engineers are working against the same service concurrently.

### Audit log

On the Enterprise plan, Operators connected to a self-hosted [License Server](license-server.md) also keep an audit log there, which you can query by user, machine, session key, target, namespace, session, action, and time. It records session starts and stops, copied targets, stolen, mirrored, and released ports, queue splits, database branches, preview environments, policy denials, and conflicts between sessions over a port. You can also have it record every HTTP request, TCP connection, and queue message routed to a session. See [Getting the Audit Log from the License Server](license-server.md#getting-the-audit-log-from-the-license-server).

On the Team and Enterprise plans without a License Server, organizations with identity sharing enabled have the same audit log kept at app.metalbear.com, for 30 days on the Team plan and for one year on the Enterprise plan. On the Enterprise plan, turning off telemetry also turns it off. Without identity sharing, the Operator keeps no audit log and sends none of it to MetalBear.

The dashboard at app.metalbear.com will show this audit log to the organization's admins; it can't be read there yet.

## Can mirrord run air-gapped?

Yes, on the Enterprise plan. The Operator gets its license from a certificate file or from your own [License Server](license-server.md), and you can turn off usage telemetry. See [Air-gapped Clusters](air-gapped.md).

## How is the Operator built and distributed?

* The mirrord agent is [open source](https://github.com/metalbear-co/mirrord) and can be audited directly.
* The Operator is distributed as a versioned container image from `ghcr.io/metalbear-co/operator`, installed via our [public Helm charts](https://github.com/metalbear-co/charts). Each chart release pins a matching `appVersion`, so the chart and the images it deploys move together.
* Because you control when you bump the chart version, you control when a new Operator or agent image enters your cluster. Chart releases are public and can be reviewed before you upgrade.
* Released container images and CLI binaries are published with signed [SLSA](https://slsa.dev) Build Level 2 provenance. It is generated by our release pipeline on GitHub Actions, signed through Sigstore, and published alongside the artifact, so you can confirm that what you pulled was built by us from the source you expect.

### Verifying build provenance

Attestations are published to GHCR alongside each image, and to the GitHub release for CLI binaries, under the `metalbear-co` owner. Verify them with [`gh attestation verify`](https://cli.github.com/manual/gh_attestation_verify), for example:

```bash
gh attestation verify \
  oci://ghcr.io/metalbear-co/operator:<version> --owner metalbear-co
```

The same applies to `ghcr.io/metalbear-co/mirrord` and to CLI binaries downloaded from a release. Verification needs a GitHub token with the `read:packages` scope, but no access to MetalBear's organization or repositories.

For our vulnerability disclosure and customer notification process, see the [Trust Center](https://trust.metalbear.com).

## What data does the mirrord Operator send to MetalBear cloud?

mirrord for Teams is completely on-prem. The Operator communicates with MetalBear servers over an encrypted TLS connection only for license verification and usage metrics. What the usage metrics contain depends on your organization's identity sharing setting.

### Which plans require it

Team and Free licenses require telemetry. If the Operator can't reach the telemetry endpoint for more than one hour, new sessions are blocked until it can. Ongoing sessions keep running.

On the Enterprise plan, telemetry is optional. Turn it off with `operator.disableTelemetries: true`, for example in an [air-gapped cluster](air-gapped.md).

### Always sent (anonymized)

1. User ID (randomly generated hash, stored on user machine)
2. Duration of session
3. Organization name
4. mirrord License Hash (of organization)
5. instance_id (generated on runtime per Operator pod)
6. subscription_id (generated uuid)
7. organization_id (generated uuid)
8. cluster_id (the UID of the cluster's `default` namespace, used as a stable, anonymous per-cluster identifier)
9. kubernetes_version (the version of the Kubernetes cluster the Operator is running in)
10. Operator resource usage, from Operator 3.230.0 (memory and CPU usage, uptime, and the number of sessions, agents, copy targets, split sessions, split configs, database branches, and preview sessions the Operator is handling)

Operators older than 3.227.0 also send cluster_name (optional; set via the `operator.clusterName` Helm value) in this list. From 3.227.0 it is sent only with identity sharing enabled, see below.

None of these fields identify an individual developer or a workload in your cluster.

### Sent only with identity sharing enabled

Identity sharing is an organization-level setting. An organization admin chooses it when generating a [cloud API key](../getting-started/install-the-operator.md#cloud-api-key) at [app.metalbear.com](https://app.metalbear.com), where it is ticked by default, and can change it later for the current key on the same page. A key that `mirrord operator install` creates keeps the organization's earlier choice, and stays anonymized if the organization never made one. With it enabled, the Operator's events also carry, where applicable:

1. Kubernetes username of the client, as authenticated by your Kubernetes API server
2. Display name of the local account and hostname of the client machine
3. Namespace, kind, name, and container of the session's target
4. cluster_name, from Operator 3.227.0 (optional; only present if you set the `operator.clusterName` Helm value to give the cluster a recognizable label). It is shown in the Clusters view at app.metalbear.com. Without identity sharing, clusters are listed by `cluster_id` only. A self-hosted [License Server](license-server.md) receives it regardless, since that data never leaves your infrastructure.

These are what the usage dashboard at app.metalbear.com uses to show usernames and service names instead of hashes. Anonymized metrics go to `analytics.metalbear.com`; events that carry identity go to `app.metalbear.com`.

On the Team and Enterprise plans without a License Server, the Operator also sends its [audit log](#audit-log) to `app.metalbear.com`, never to `analytics.metalbear.com`. Each entry carries the Kubernetes username, the username on the client machine, the user ID, the machine ID the mirrord CLI keeps, the session key, the target and its namespace, and the session ID. The username on the client machine and the machine ID are what the mirrord CLI reports, which the Operator can't verify. With `operator.auditMessages` set to `true` in the Operator's Helm values, it also sends an entry for each message it routes to a session: the method and path of each HTTP request, the port of each TCP connection, and the queue of each queue message, with the same fields naming the user.

Identity is not sent when:

* The cloud API key was generated with identity sharing unticked, or the organization's key predates the setting and it was never turned on.
* `cloud.anonymizeData` is `true` in the Operator's Helm values. This overrides the key's setting.
* The Operator authenticates with a legacy license key instead of a cloud API key.
* The Operator authenticates against a self-hosted [License Server](license-server.md). A cloud API key is ignored in that configuration and usage metrics stay anonymized.

Changing the setting takes effect at the Operator's next cloud token refresh, without regenerating the key or restarting the Operator.

## Are you SOC2/ISO27001 compliant?

Yes, MetalBear is SOC2 Type II and ISO27001 certified.

## How do I configure Role Based Access Control for mirrord for Teams?

mirrord for Teams works on top of Kubernetes' built-in RBAC with the following resources, `mirrordoperators`, `mirrordoperators/certificate`, `targets`, and `targets/port-locks` under the `operator.metalbear.co` apiGroup. The first two resources are required at a cluster level, and the last two can be allowed at a namespace level.

On the Enterprise plan, with the alpha `operator.sessionsManager` enabled, which lets developers target [workloads outside Kubernetes](../using-mirrord/beyond-kubernetes/README.md) such as Amazon ECS tasks, the Operator also serves three cluster-scoped resources in the same apiGroup: `serverlessclientassignments` and `serverlessagentassignments`, with the `proxy` verb, and `serverlessdataplanes`, with the `get` verb. The developer's local mirrord registers on `serverlessclientassignments` (the **client** side) and the workload on `serverlessagentassignments` (the **agent** side), so RBAC decides which side of a session an identity may act as; both sides then connect to their session through `serverlessdataplanes`.

You can limit a user's ability to use mirrord on specific targets by limiting their access to the `target` resource. The specific verbs for rules to our resources can be copied from the examples below.

For your convenience, mirrord for Teams includes built-in ClusterRoles that control access to the Operator API:

- `mirrord-operator-user` for interactive users running mirrord locally.
- `mirrord-operator-ci` for machine sessions in CI runners, such as `mirrord ci` and `mirrord preview`.

Both roles grant access to the same Operator API resources by default, but keeping CI access in a separate role lets you bind and label machine identities independently from human users. To grant access to the Operator API, you can create a ClusterRoleBinding like this:

```yaml

apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: mirrord-operator-rolebinding
subjects:
- kind: User
  name: jim
  apiGroup: rbac.authorization.k8s.io
roleRef:
  kind: ClusterRole
  name: mirrord-operator-user
  apiGroup: rbac.authorization.k8s.io
```

For CI runners, bind the runner's ServiceAccount, Kubernetes group, or other authenticated identity to `mirrord-operator-ci` instead of `mirrord-operator-user`.

With `operator.sessionsManager` enabled, the built-in `mirrord-operator-user`, `mirrord-operator-ci` and `mirrord-operator-user-basic` roles also grant `proxy` on `serverlessclientassignments` and `get` on `serverlessdataplanes`, so developers bound to them can target workloads outside Kubernetes with no further RBAC changes, but can't register as a workload. The same access lets them replace the AWS Batch jobs that turn on admission, so that a developer's local process runs in place of the job's code; see [Who can replace jobs](../using-mirrord/beyond-kubernetes/aws-batch.md#who-can-replace-jobs) for how to limit it. Selecting AWS Batch jobs by their tags also needs `batch:DescribeJobs` on the Operator's IAM role, which lets the Operator read every job in the account, including each job's command and environment variables; see [Let the Operator read job tags](../using-mirrord/beyond-kubernetes/aws-batch.md#let-the-operator-read-job-tags). The chart then also creates the `mirrord-operator-sessions-manager-agent` ClusterRole for workloads, such as ECS tasks, that register with the Operator: it grants only `proxy` on `serverlessagentassignments` and `get` on `serverlessdataplanes`, and none of the user permissions. Bind it to the Kubernetes identity the workload authenticates as; see [Operator-Hosted Sessions-Manager](../using-mirrord/beyond-kubernetes/operator-hosted.md#connecting-workloads). Registrations are named `<environment>.<service>`, so you can limit a workload identity to specific services with `resourceNames`; see [Limiting a workload to specific services](../using-mirrord/beyond-kubernetes/operator-hosted.md#limiting-a-workload-to-specific-services).

In addition, the Operator verifies each caller's permissions with a Kubernetes `SubjectAccessReview` for the calling user's identity (user, groups and extra fields), and thus only operates on pods or deployments for which the user has `get` permissions. The Operator does not impersonate the user when making this check or when acting on their behalf.

From Operator `3.244.0`, the Operator also serves `branchdatabases` in the `operator.metalbear.co` apiGroup, which developers logged in through [SSO](sso.md) use to manage database branches. From mirrord CLI `3.300.0` with Operator `3.248.0`, every developer's CLI creates the branches of a session there, with a kubeconfig too, so that the Operator records who created each branch; there is no fallback to the direct path when the Operator refuses. The Operator serves a request only when RBAC allows the verb on `branchdatabases` in both `operator.metalbear.co` and `dbs.mirrord.metalbear.co`, then acts on the branch with its own account. With a kubeconfig, `mirrord db-branches status` and the TUI still list branches in `dbs.mirrord.metalbear.co` directly, and `mirrord db-branches destroy` still deletes them there. The chart's user roles grant both; a custom role for anyone who uses database branches needs both rules, as shown in [SSO](sso.md#granting-a-group-access-to-a-namespace), and a role that grants every resource in `operator.metalbear.co` gives no access to branches on its own.

To see the latest definition, we recommend checking our [Helm chart](https://github.com/metalbear-co/charts/blob/main/mirrord-operator/templates/cluster-role.yaml).

### How do I limit user access to a specific namespace?

Create a ClusterRoleBinding between the user and the `mirrord-operator-user-basic` role, then create a [namespaced role](https://github.com/metalbear-co/charts/blob/main/mirrord-operator/templates/namespaced-role.yaml) (easiest via Helm chart by specifying `roleNamespaces`) and bind create RoleBinding in the namespace.

### How do I limit user access to a specific target?

If the user doesn't have `get` access to the workloads, then they won't be able to target them with mirrord in single-cluster sessions on named workloads. However, if you want to allow `get` access to targets but disallow using mirrord on them, we recommend creating a new role based on the `mirrord-operator-user` namespaced role above, and adding a `resourceNames` field to the `targets` resource. This will limit the user to only using the Operator on the specified targets. Sessions connect with either `get` or `proxy` on `targets`, so limit both, and list a deployment under both `deployment.<name>` and `deploy.<name>`: copy target creation and previews check the second. Add `<type>.<name>.container.<container>` entries for containers developers select explicitly (label targets keep the name `label`), and keep the role's `copytargets` rules. For example:

```yaml
- apiGroups:
  - operator.metalbear.co
  resources:
  - targets
  resourceNames:
  - "deployment.my-deployment"
  - "deploy.my-deployment"
  - "pod.my-pod"
  - "rollout.my-argo-rollout"
  verbs:
  - get
  - proxy
```

The Helm chart creates these roles for you if you set `roleNamespaces` to a map of namespaces, target names and the users or groups to bind.

## How do ECS workloads authenticate to the Operator?

When developers target an Amazon ECS task as a [workload outside Kubernetes](../using-mirrord/beyond-kubernetes/README.md) in the Operator-hosted deployment mode, a mirrord component inside the ECS task connects to the Operator through your EKS API server, the same way developers do. It authenticates as a Kubernetes identity and is authorized by ordinary Kubernetes RBAC:

* The ECS task's IAM task role is mapped to a Kubernetes username and group with an [EKS access entry](https://docs.aws.amazon.com/eks/latest/userguide/access-entries.html). The entry has no access policy.
* The task signs the same token `aws eks get-token` produces, locally from its task role's credentials. Tokens are valid for 15 minutes and refreshed before they expire. The task role needs no IAM permissions.
* A ClusterRoleBinding grants that group the chart's `mirrord-operator-sessions-manager-agent` ClusterRole, which allows only registering for sessions and connecting to them. The task can't read, list or modify any other resource in the cluster.
* There are no shared secrets to create, distribute or rotate, and no AWS credentials are added to the task.
* Each data-plane connection is bound to its session by a single-use credential delivered with the session assignment, so an identity allowed to connect to sessions can't attach to another caller's session.
* The Operator isn't exposed outside the cluster: both sides only make outbound HTTPS connections to the EKS API server. Requests from the task appear in the cluster's audit log under the access entry's username.

To revoke access, delete the access entry or the ClusterRoleBinding. For the full setup and a step-by-step description of the token flow, see [Connecting ECS to the Operator](../using-mirrord/beyond-kubernetes/ecs-operator-hosted.md#how-ecs-tasks-authenticate). For how the Operator-hosted mode works overall, see [Operator-Hosted Sessions-Manager](../using-mirrord/beyond-kubernetes/operator-hosted.md#how-it-works).

## How do workloads outside Kubernetes authenticate to MetalBear Cloud?

When developers target a [workload outside Kubernetes](../using-mirrord/beyond-kubernetes/README.md) without the Operator, in the alpha MetalBear Cloud deployment mode, both the workload and the developer's local mirrord connect to a sessions-manager hosted by MetalBear:

* The workload holds a MetalBear serverless agent API key. Other MetalBear credentials, such as the Operator's license key, are refused.
* Before registering, the workload exchanges the key at `app.metalbear.com` for a short-lived token over HTTPS, and presents only the token to sessions-manager. Neither the key nor the tokens are logged.
* Developers authenticate with the token `mirrord login` stores when they sign in to their MetalBear account, which names them and their organization. They never handle the API key.
* Sessions-manager verifies both tokens against MetalBear's signing keys, and accepts each only for its own side: the workload's token can't start a developer session, and a developer's token can't register a workload.
* Every registration is scoped to the organization its token names, so workloads and developers are only paired within your organization.
* Each data-plane connection is bound to its session by a single-use credential delivered with the session assignment, so a caller can't attach to another caller's session.
* Both sides only make outbound HTTPS connections; nothing in your infrastructure accepts inbound connections.
* The key authenticates your organization, not a specific workload: anyone holding it can register a workload under any of your services and environments. Store it in a secret store, such as AWS Secrets Manager, and revoke it if it leaks.

For the full setup, see [MetalBear Cloud Sessions-Manager](../using-mirrord/beyond-kubernetes/metalbear-cloud.md).

## How can I prevent users in my team from stealing or mirroring traffic from a target?

You can define [policies](../sharing-the-cluster/policies.md) that prevent stealing (or only prevent stealing without setting a filter) and/or mirroring for selected targets. Let us know if there are more features you would like to be able to limit using policies.

## How can I prevent users from using mirrord without going through the Operator?

When the mirrord CLI starts, it checks if an Operator is installed in the cluster and uses it if it's available. However, if the user lacks access to the Operator or if the Operator doesn't exist, mirrord attempts to create an agent directly.

To prevent clients from attempting to create an agent without the Operator, you can add the [following key](https://metalbear.com/mirrord/docs/config#operator) to the mirrord configuration file:

```json
{
  "operator": true
}
```

To prevent mirrord clients from directly creating agents at the cluster level, we recommend disallowing the creation of pods with extra capabilities by using [Pod Admission Policies](https://kubernetes.io/tasks/configure-pod-container/enforce-standards-namespace-labels/). Apply a baseline or stricter policy to all namespaces while excluding the mirrord namespace.

Note: before adding a new Pod Admission Policy, you should make sure it doesn't limit any functionality required by your existing workloads.

By default the in-cluster traffic between the operator and its agents isn't encrypted nor authenticated. To ensure encryption and authentication you can enable TLS protocol for the operator–agent connections. You can do this in the operator [Helm chart](https://github.com/metalbear-co/charts/blob/main/mirrord-operator/values.yaml) by setting `agent.tls` to true or manually by setting `OPERATOR_AGENT_CONNECTION_TLS=true` in the operator container environment. TLS connections are supported from agent version 3.97.0.

## Security hardening with the mirrord operator

Here is a quick checklist you may wish to follow in order to improve the security posture of your cluster when using the operator:

### Enabling TLS

TLS can be enabled between the operator and mirrord agents to encrypt the traffic they send to each other. From the [section above](security.md#how-can-i-prevent-users-from-using-mirrord-without-going-through-the-operator):

> By default the in-cluster traffic between the operator and its agents isn’t encrypted nor authenticated. To ensure encryption and authentication you can enable TLS protocol for the operator–agent connections. You can do this in the operator [Helm chart](https://github.com/metalbear-co/charts/blob/main/mirrord-operator/values.yaml) by setting `agent.tls` to true or manually by setting `OPERATOR_AGENT_CONNECTION_TLS=true` in the operator container environment. TLS connections are supported from agent version 3.97.0.

### Reducing access to the mirrord namespace

Users have no need to access to the namespace where mirrord resources are created. By default, this is the `mirrord` namespace.

### Using a certificate for mirrord APIService

By using either your own certificate or one provided by a certificate manager, you can secure access to mirrord's APIService - you will need to set `insecureSkipTLSVerify` to `false` in the mirrord-operator Helm chart.

_NB: If you are using a certificate manager, make sure you set up reminders for certificate renewal._

### Set up network policies for communication

Access to the operator can be further restricted by setting up [network policies](https://kubernetes.io/concepts/services-networking/network-policies/) in the cluster to limit the operator to communicate only with mirrord agents (this is not possible if running agents in [ephemeral mode](https://metalbear.com/mirrord/docs/config#agent.ephemeral)).
