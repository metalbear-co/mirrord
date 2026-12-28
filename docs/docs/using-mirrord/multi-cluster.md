---
title: Seamless Multi-Cluster Development
description: >-
  Multi-cluster mirrord lets developers intercept traffic from pods across
  several Kubernetes clusters at once, without switching kube contexts.
tags:
  - enterprise
---

# Seamless Multi-Cluster Development

Multi-cluster mirrord lets developers intercept traffic from pods running in multiple Kubernetes clusters at the same time, without switching kube contexts or managing multiple sessions. You run `mirrord exec` exactly like before, and the operator handles everything behind the scenes.

**When is this useful?**

1.  **Multi-region traffic testing**

    Your service receives traffic from multiple regions such as `us-east-1` and `eu-west-1`. You want to validate your local changes against live traffic from all regions simultaneously, without running separate mirrord sessions per cluster.
2.  **Centralized access**

    Your organization requires developers to connect through a management cluster, with no direct access to workload clusters. You need mirrord to coordinate traffic interception across the workload clusters that share the same target, while operating from the approved entry point.
3.  **Shared environments with multiple clusters**

    Your staging environment spans multiple clusters. You want mirrord to intercept traffic across all of them in a single session.

***

## How It Works

In single-cluster mirrord, the CLI connects to one operator, which creates one agent that intercepts traffic. In multi-cluster, a **Primary** cluster coordinates sessions across multiple **Workload** clusters.

The developer connects to the Primary cluster. The Primary operator creates child sessions on each workload cluster that has the target. Each of those clusters' operators spawns an agent locally. Traffic from all clusters flows back to the developer's local application through a single connection.

![Multi-cluster architecture: the CLI connects to the Primary cluster, which coordinates child sessions on all workload clusters](../.gitbook/assets/multi-cluster-architecture.svg)

From the developer's perspective, nothing changes. The same `mirrord exec` command, the same configuration file, the same workflow. The operator decides whether to use single-cluster or multi-cluster mode based on its installation configuration.

***

## Understanding Cluster Roles

Each cluster in a multi-cluster setup takes on one or more roles. A cluster can have multiple roles at the same time (e.g. Primary + Workload + Default).

| Role         | What it does                                                                                       | How many    |
| ------------ | -------------------------------------------------------------------------------------------------- | ----------- |
| **Primary**  | Entry point for developers. Orchestrates sessions across all other clusters.                       | Exactly one |
| **Workload** | Runs application pods. Agents intercept traffic here.                                              | One or more |
| **Default**  | Handles stateful operations like (env vars, files, DNS, outgoing connections, DB branching etc..). | Exactly one |

### Primary Cluster

The Primary cluster is the developer's entry point. When you run `mirrord exec`, your CLI talks to the Primary cluster's operator. The Primary then orchestrates sessions across all other clusters.

The Primary cluster can also run workloads (it can be both a coordinator and a workload cluster), or it can be configured as management-only if it has no application pods.

### Workload Clusters

Workload clusters are where your application pods run. Each workload cluster has its own mirrord operator that spawns agents and handles traffic interception locally, just like single-cluster mirrord.

### Default Cluster

Some operations need to return consistent data such as environment variables, file reads, outgoing connections, and database branching. These are called "stateful operations." The Default cluster is the one cluster designated to handle all of them.

When your app reads `DATABASE_URL` for example, the request goes to the Default cluster only. You get one answer, not different answers from different clusters. Traffic operations (mirror/steal) still go to every workload cluster that has the target.

When the Default cluster doesn't have the target, another cluster takes this part for that session, see [Targets That Run on Some Clusters](#targets-that-run-on-some-clusters).

The default cluster is chosen in the settings of the operator on the primary cluster. Any workload cluster can be set to be the default cluster, including the primary cluster, if it's also a workload cluster.

### Management-Only Mode

If the Primary cluster only orchestrates and doesn't run application workloads, set it to management-only mode (`managementOnly: true`). In this case, you must designate a different cluster as the Default, since stateful operations can't run on a cluster with no application pods.

In management-only mode, the Primary looks for the targets of previews on the workload clusters, doesn't run [preview environment](../use-cases/preview-environments.md) controllers, and doesn't get the RBAC it needs to tunnel to branch databases locally.

Set `managementOnly` to `false` if the Primary runs application workloads, even when most sessions run on other clusters. With `managementOnly: false`, sessions started with `multi_cluster: false` run on the Primary as regular single-cluster sessions, using its local queue splitting and database branching controllers. With `managementOnly: true`, `multi_cluster: false` is not supported.

***

## How Operations Are Routed

During a session, the Primary operator routes each operation based on its type. Operations that need one consistent answer go to the Default cluster; operations that depend on where traffic lands go to every workload cluster that has the target.

| Operation                                        | Routed to                                                             |
| ------------------------------------------------ | --------------------------------------------------------------------- |
| Incoming traffic (mirror / steal)                | **All** workload clusters that have the target                         |
| Environment variables                            | Default cluster only                                                   |
| File operations                                  | Default cluster only                                                   |
| DNS resolution                                   | Default cluster only                                                   |
| Outgoing traffic (TCP / UDP)                     | Default cluster only                                                   |
| [Database branching](#database-branching-in-multi-cluster) | Default cluster only (the branch is created once) \*\* |
| [Kafka branching](#kafka-branching-in-multi-cluster) | Default cluster only (the broker is created once)                   |
| [Queue splitting](#queue-splitting-in-multi-cluster) | **All** workload clusters that have the target \* (each filters messages locally) |

\* One cluster only, when the split config names a [consumer cluster](#splitting-from-one-cluster).

\*\* A cluster that has the target, with [`dbBranches.location`](#where-branches-are-built) set to `target-cluster`.

For a target that the Default cluster doesn't have, see [Targets That Run on Some Clusters](#targets-that-run-on-some-clusters).

Responses from all clusters are merged into the single connection back to your local application, so wherever a request or message lands, it reaches your local process the same way.

***

## Access Control

In multi-cluster mode, users only need access to the operator API on the **Primary cluster** to start sessions. The Primary operator connects to downstream clusters using its own credentials, so users don't need any RBAC on downstream clusters for sessions. The per-target permission check of sessions does not apply in multi-cluster — if a user can reach the Primary operator, they can target workloads on any connected cluster.

From Operator and chart `3.248.0`, with the chart's `operator.multiCluster.preview.creatorCheck` at `primary`, the default, the Primary checks a preview's creator per target: it refuses a preview unless its creator may `get` and `proxy` the target in `targets` on the Primary, and every cluster that runs its pods, the Primary included when it is the [Default cluster](#default-cluster), runs it without checking the creator. To read a preview's pod output, `mirrord preview logs` checks `get` on `pods/log` in the target's namespace on the Primary. A workload cluster with `creatorCheck: eachCluster` checks the creator against its own RBAC, so the creator's user name or group needs the permissions in [Multi-cluster previews](../managing-mirrord/sso.md#multi-cluster-previews) there; so does a workload cluster that runs Operator `3.245.0` to `3.247.0`, or Operator `3.248.0` under an older chart, and every workload cluster when the Primary runs `eachCluster` or an Operator older than `3.248.0`. A Primary on `primary` checks the creator of every recorded preview again when it starts and 10 minutes after that, and removes the record when the creator fails, as for one a developer wrote through a Primary older than `3.248.0`. A Primary set to `eachCluster` removes every record on its previews. Each copy on a cluster set to `primary` whose record goes starts again and checks the creator on its own cluster, where it fails unless the creator is bound there, see [Multi-cluster previews](../managing-mirrord/sso.md#multi-cluster-previews). A Primary set to `eachCluster` or running an Operator older than `3.248.0` has `mirrord preview logs` check `pods/log` on every workload cluster that holds a copy of the preview. The `pods/log` check covers users logged in through SSO on any Primary, and from Operator `3.245.0` also users with a kubeconfig and CI jobs on a Primary that is not the [Default cluster](#default-cluster).

When the Primary runs operator `3.247.0` or later and is not the [Default cluster](#default-cluster), as with `managementOnly: true`, the chart default, a [preview environment](../use-cases/preview-environments.md) needs its creator to hold `create` on `previewsessions` (`preview.mirrord.metalbear.co`) in the target's namespace on the Primary. The chart's `mirrord-operator-user` and `mirrord-operator-ci` ClusterRoles grant it, so a ClusterRoleBinding of either is enough. A developer or CI job bound with a RoleBinding in the operator's namespace alone also needs a RoleBinding in the target's namespace on the Primary, and that namespace has to exist on the Primary to hold one. Without the grant, `mirrord preview start` fails with `` `<user>` may not create PreviewSessions in namespace `<namespace>` ``. The check also covers a `PreviewSession` created with `kubectl`, and an edit that changes its creator. It runs only then, so a preview created before the upgrade, or before a grant was revoked, keeps running. Its `mirrord.metalbear.co/target-namespace` annotation is set when it is created: to preview a target in another namespace, start a new preview. When `mirrord preview start` runs again without the grant and replaces the running preview of the same key and target, it stops that preview before the new one is refused. A `--sync` rerun that reuses the running preview creates nothing, so nothing is checked.

To restrict what users can do per target, use [MirrordPolicy](../sharing-the-cluster/policies.md) resources on each cluster.

{% hint style="warning" %}
Access to the Primary operator API grants the ability to target workloads across all connected clusters. Use `MirrordPolicy` to limit operations per target.
{% endhint %}

***

## Session Lifecycle

When the developer runs `mirrord exec`, the CLI connects to the Primary cluster and creates a single parent session. The Primary operator then creates child sessions on each workload cluster that has the target. From the perspective of each of those clusters, each child session behaves like a regular single-cluster session: the operator resolves the target, spawns an agent, and handles the traffic interception. Two things differ. With a [consumer cluster](#splitting-from-one-cluster) set, a cluster other than the consumer checks the session against its queue splitting policy and then runs it without a split. With [Kafka branching](#kafka-branching-in-multi-cluster), only the Default cluster, or the cluster that [takes its part](#targets-that-run-on-some-clusters), runs the session's Kafka queues. The others run the session without them, and their policies leave Kafka out.

Once all child sessions are ready, the CLI establishes a unified WebSocket connection to the Primary cluster. Messages are routed automatically based on the type of operation (see [How Operations Are Routed](#how-operations-are-routed)).

***

## Targets That Run on Some Clusters

A target doesn't have to run on every workload cluster. This is useful when your clusters run different services, for example `orders` on one cluster and `scanner` on another. It needs operator `3.249.0` or later on the Primary.

When a session starts, the Primary asks every connected workload cluster for the target and starts the session only on the clusters that have it. A session with `copy_target` runs on one cluster only: the Default cluster when it has the target. If the Default cluster has the target, it handles environment variables, files, DNS and outgoing traffic as usual. If it doesn't, the first cluster by name that has the target handles them for that session. A session with a database branch uses the cluster that [built the branch](#where-branches-are-built) for them instead.

For a session without `copy_target`:

| The Primary finds | The session |
| --- | --- |
| the target on every workload cluster | runs on all of them |
| the target on some workload clusters | runs on those only |
| the target on no workload cluster | fails, and the error names the clusters that were asked |
| a Service or a [label target](targeting-pods-by-label.md) that matches no pod on a cluster | leaves that cluster out |
| a target that it can't use on a cluster, such as a label target whose pods there all fail to start | fails, and the error names that cluster |
| a workload cluster that doesn't answer within 10 seconds or refuses the read | fails, and the error names that cluster |

The clusters are picked when the session starts. If you deploy the target to another cluster later, start a new session to include it.

To see the clusters of each running session, list the sessions on the Primary. `STATEFUL` is the cluster that handles environment variables, files, DNS and outgoing traffic. The chart's user roles don't grant this read, so it takes an admin:

```bash
kubectl get mirrordmulticlustersessions.operator.metalbear.co \
  -o custom-columns='USER:.spec.owner.username,TARGET:.spec.targetAlias,CLUSTERS:.spec.clusters,STATEFUL:.spec.defaultCluster'
```

For a target that the Default cluster doesn't have:

* [Queue splitting](#queue-splitting-in-multi-cluster) works. The cluster that takes the Default cluster's part creates the temporary resources that the Default cluster creates otherwise. While a session splits the target's queues, later sessions that split queues of the same target use the same cluster for that part, also when the target reaches the Default cluster in the meantime.
* `copy_target` makes the copy on the cluster that takes the Default cluster's part, and the session runs on that cluster alone. With `scale_down`, the target is scaled down on every cluster that has it. To copy a Job or CronJob, that cluster needs the `3.249.0` chart or later too.
* [Database branching](#where-branches-are-built) needs `dbBranches.location` set to `target-cluster`. Otherwise the session doesn't start. A preview can also use a branch that [another cluster built](#previews-with-a-branch-on-another-cluster).
* [Preview environments](#previews-of-targets-that-run-on-some-clusters) run on the clusters that have the target.
* [Kafka branching](#kafka-branching-in-multi-cluster) works through a relay. That section lists what each cluster needs.

***

## Database Branching in Multi-Cluster

[Database branching](../sharing-the-cluster/db-branching.md) in multi-cluster mode behaves the same from the developer’s perspective, but may execute on a different cluster internally. The developer connects to the Primary cluster, but the branch is created on the Default cluster, unless the Primary's chart says [otherwise](#where-branches-are-built).

If the branch is created on another cluster than the Primary, a synchronization controller (`DbBranchSyncController`) on the Primary mirrors the branch resource to that cluster and syncs the branch status back to the Primary. The CLI waits for the branch to be ready, then passes the branch name via connection parameters when creating the session, same flow as single-cluster.

If the branch is created on the Primary cluster itself, no synchronization is required. The branching controllers operate locally on the Primary, and the flow is identical to single-cluster behavior.

### Where Branches Are Built

From operator `3.249.0`, `operator.multiCluster.dbBranches.location` in the Primary's chart decides which cluster builds a branch:

| Value | The branch is built on |
| --- | --- |
| `default-cluster` (the default) | The Default cluster |
| `target-cluster` | The Default cluster when it has the branch's target, otherwise the first cluster by name that has it |

With `target-cluster`, turn on the branching value of the database's engine, such as `operator.pgBranching`, in the chart of the Primary, of the Default cluster and of every cluster that can build branches. The cluster that builds a branch must be able to reach the source database. When a branch's connection values are written literally in the config, the target's namespace must exist on the Default cluster too, which receives those values first.

A session reads and writes its branch from the cluster that built it, so that cluster must have the session's target too. The Primary refuses a session whose target doesn't run there, and one whose branches are on different clusters. A preview with a target doesn't have this limit, see [Previews With a Branch on Another Cluster](#previews-with-a-branch-on-another-cluster). A branch stays on its cluster after the value changes.

With `default-cluster`, from operator `3.251.0`, a new branch whose target runs only on other clusters fails at once, and the error says what to change. Set `target-cluster`, or deploy the target to the Default cluster too. A preview can also share the branch of a service that runs on the Default cluster: start that service first, with the same branch `id`. The failed branch keeps the `id` for a minute: wait that long, or delete it with the command in the error.

A Primary that runs workloads and isn't the Default cluster can't build a branch. When the branch would be built there, it fails, and the error says to deploy the target to the Default cluster too.

Clusters that aren't connected can share a branch through a Service of your own in front of the branch pod. See [Reaching a Branch From Another Cluster](../sharing-the-cluster/db-branching.md#reaching-a-branch-from-another-cluster).

***

## Kafka Branching in Multi-Cluster

With [Kafka branching](../sharing-the-cluster/queue-splitting/kafka.md#kafka-branching) in multi-cluster mode, the session key's branch broker runs once, on the Default cluster, and the local application gets that broker's address. The other workload clusters start no broker, and the workload deployed on each of them keeps reading its cluster's Kafka.

It needs:

* mirrord CLI `3.300.0` or later
* mirrord operator `3.248.0` or later on the Primary
* mirrord operator `3.222.0` or later on the Default cluster, with `operator.kafkaSplitting` and `operator.kafkaBranching` turned on in that cluster's chart, and a license there that includes Kafka branching. A session whose other queues split on a `consumerCluster` that isn't the Default cluster needs `3.248.0` or later on the Default cluster

A Primary that is not the Default cluster needs no Kafka values for a session, unless it is the cluster that takes the Default cluster's part. A Primary that is also the Default cluster runs the broker, so it needs the Default cluster's values above. When the Default cluster's operator can't run Kafka branching, the Primary refuses the session before it starts, with an error such as `the mirrord operator in cluster <default> does not support Kafka branching: ...` that says what to change.

Sessions and previews with the same key share the broker, also when they run on different workload clusters. A message that one of them produces on the branch reaches the others on every cluster. The operator of a cluster other than the Default starts a relay pod in its own namespace, behind a Service with the broker's address, and the traffic goes from there through the Primary to the broker. The workload clusters need no route to each other.

That is what happens for a session whose target [doesn't run on the Default cluster](#targets-that-run-on-some-clusters), and for preview pods on another cluster. It needs mirrord operator and Helm chart `3.249.0` or later on the Primary, on the Default cluster and on the cluster with the target, with `operator.kafkaSplitting` and `operator.kafkaBranching` turned on in the charts of the last two. The Primary refuses the session, or fails a preview that runs off the Default cluster, when one of them can't share the branch, and names the cluster and what to change.

* The operator has to be installed in a namespace of the same name on both clusters.
* The relay pod runs the operator's image, takes the `labels` and `annotations` of `operator.kafkaBranchConfig.brokerPod` in its cluster's chart, and is deleted with the last session or preview that uses the branch on that cluster.
* While the Primary is down, clients on the other clusters can't reach the broker, and reconnect once it is back. The Default cluster keeps the broker for up to an hour without the Primary, then deletes it if nothing on the Default cluster uses it.
* Use one key either through the Primary or directly on a workload cluster, not both at once. A cluster other than the Default refuses the second one, or starts a separate broker for it.

When the session runs from the Default cluster, the other workload clusters run none of its Kafka queues, so [`split_queues` policies](../sharing-the-cluster/policies.md) don't ask the session to split Kafka there, `requireFilter` included. An operator older than `3.248.0` on such a cluster still asks, and refuses the session when its target has Kafka queues in a `MirrordSplitConfig` there. Upgrade that cluster's operator, or remove `requireFilter` from its policy.

A session that copies its target can't use Kafka branching in multi-cluster mode. A session runs in a copy when it sets `copy_target` (`mirrord up` sets it for a `replace` service), when its target is a Job or CronJob, or when it splits a queue that the Primary can split only on a copy. The CLI refuses it before the session starts and names the cause. Turn off `copy_target`, drop the queue split, or, for a Job or CronJob target, run the session without `feature.kafka_branch`.

A [preview environment](../use-cases/preview-environments.md) with Kafka branching needs mirrord operator `3.248.0` or later on the Primary, `operator.kafkaSplitting` and `operator.kafkaBranching` on the Primary's chart too. With `operator.multiCluster.preview.mode: default-cluster`, the default, its pods run on one cluster, and its copies on the other clusters split only its other queues. With `mode: replicas`, its pods on every cluster read the same branch. That needs mirrord operator and Helm chart `3.249.0` or later on the Primary, on the Default cluster, and on every other cluster that runs its pods. On a `3.248.0` Primary the preview fails. A cluster that can't share the branch gets no pods, its copy splits only the preview's other queues, and the `operator.metalbear.co/preview-replicas-degraded` annotation of the preview's `PreviewSession` on the Primary says why.

Clusters that aren't connected can share a Kafka branch through the broker's external listener. See [Reaching the broker from another cluster](../sharing-the-cluster/queue-splitting/kafka.md#reaching-the-broker-from-another-cluster).

***

## Queue Splitting in Multi-Cluster

[Queue splitting](../sharing-the-cluster/queue-splitting.md) works in multi-cluster mode for **every supported queue service** — Amazon SQS, Kafka, RabbitMQ, Google Cloud Pub/Sub, Azure Service Bus, NATS (JetStream and core pub/sub), Redis Pub/Sub, Temporal, and BullMQ. A single session can even split several queue services at once, across all clusters. See the [Feature Support Matrix](../reference/feature-matrix.md) for maturity levels.

The flow is the same as single-cluster, applied in every cluster (or in [one cluster](#splitting-from-one-cluster), when the config names it):

1. **One config, synced everywhere.** You create your `MirrordSplitConfig` (and any `MirrordPropertyList` client configs) on the **Primary cluster** only. The operator automatically syncs them to all Workload clusters.
2. **One filter, applied everywhere.** When you start a session with [`feature.split_queues`](../sharing-the-cluster/queue-splitting.md#setting-a-filter-for-a-mirrord-run), the Primary pushes your message filter to every child session, so every cluster applies the exact same filter.
3. **Messages are filtered where they land.** In each cluster, that cluster's operator splits the queue locally, just like single-cluster: the deployed workload is patched to read from a temporary queue, and the operator evaluates your filter on every incoming message.
4. **Matches go to your session, the rest flows on.** Messages that match your filter are routed to the temporary session queue that your local application (or preview environment) reads from. Everything that doesn't match keeps flowing to the deployed consumers. (For Temporal, a session queue that reaches the [task buffer cap](../sharing-the-cluster/queue-splitting/temporal.md#task-buffer-cap) drops the session's new tasks on operator `3.248.0` or later, while the deployed worker keeps getting its own. On operators `3.241.0` to `3.247.0` it instead stops that cluster's split from polling the task queue for that task kind, so the deployed worker it serves waits too, until the session's worker takes tasks or the session ends. A local session's worker and a `default-cluster` preview read the session queue on the Default cluster only, or on the cluster that [takes its part](#targets-that-run-on-some-clusters) for the session, so on any other cluster that splits the queue, their matched tasks wait there, and Temporal dispatches them again once their timeout is over; at the cap that cluster drops them (`3.248.0` or later) or holds its polls until the session ends (`3.241.0` to `3.247.0`).)

![Multi-cluster queue splitting: each cluster's operator filters messages locally and routes matches to the session queue your local app reads from](../.gitbook/assets/multi-cluster-queue-splitting.svg)

The key property: **messages never travel cluster-to-cluster to reach you**. Wherever a message lands, that cluster's operator catches it and routes it to your session.

{% hint style="info" %}
Create your `MirrordSplitConfig` resources on the **Primary cluster**. The operator automatically syncs them to all Workload clusters — you don't need to create them on each cluster manually.
{% endhint %}

{% hint style="warning" %}
Each Workload cluster that splits needs its own credentials for the queue service (for example, AWS credentials with SQS permissions). This is independent of the multi-cluster authentication method — even if a cluster connects via bearer token, its operator still needs queue-service credentials to create temporary queues. With a [consumer cluster](#splitting-from-one-cluster) set, only that cluster needs the credentials, but the queue service's splitting still has to be switched on in every cluster's operator (`operator.sqsSplitting` and the other `*Splitting` chart values): the other clusters receive the session's queues for their policy check, and an operator with the feature off refuses the whole session.
{% endhint %}

To monitor active splits across all clusters, run `mirrord queues status -A` (or `kubectl get queuesplits -A`) against the Primary cluster — it [aggregates the view from every connected cluster](../sharing-the-cluster/queue-splitting/status.md#multi-cluster).

### Splitting From One Cluster

When only one cluster's copy of the workload consumes the queue, set `spec.consumerCluster` on the `MirrordSplitConfig` to that cluster's name. Only that cluster's operator then splits the queue for sessions going through the Primary (`mirrord exec`, `mirrord up`, `mirrord ci`, the IDE extensions): it runs the forwarder, creates the temporary queues and patches its copy of the workload. The other clusters' child sessions leave their copy of the workload and its queues untouched.

The consumer cluster can be any cluster the session spans. Your local application still reads its environment variables and files from the session's stateful cluster: the [Default cluster](#default-cluster) when it has the target, otherwise the one that [takes its part](#targets-that-run-on-some-clusters).

When the consumer is another cluster than the stateful one:

* The Primary connects to the consumer first and copies the split queue names its operator produced onto the stateful cluster's child session. The stateful cluster's operator writes them into the environment variables and files it serves, as it does for a split of its own.
* Only the split queue names come from the consumer. Every other environment variable and file (broker endpoint, region, credentials, reply queues) comes from the stateful cluster's copy of the workload, and DNS and outgoing traffic use the stateful cluster too.
* The stateful cluster's copy of the workload has to point at the same broker with the same settings as the consumer's copy, and its network has to reach the queues the consumer splits.

Each `MirrordSplitConfig` names its own consumer, so two workloads can consume their queues in two different clusters.

[`MirrordPolicy`](../sharing-the-cluster/policies.md) rules for queue splitting still apply on every cluster: each child session is checked against its own cluster's `splitQueues` policy with the filter you asked for, and only then does a cluster that is not the consumer run a plain session. Keep a policy on each cluster, as [above](#access-control).

{% hint style="warning" %}
`consumerCluster` does not apply to preview environments. Previews still split on every cluster that has the target. A multi-cluster copy target session spans only the cluster that runs the copy: the Default cluster, or the one that [takes its part](#targets-that-run-on-some-clusters). When it splits queues, a `consumerCluster` that names another cluster makes the Primary refuse it.
{% endhint %}

```yaml
apiVersion: queues.mirrord.metalbear.co/v1
kind: MirrordSplitConfig
metadata:
  name: orders-consumer
  namespace: staging
spec:
  targetRef:
    apiVersion: apps/v1
    kind: Deployment
    name: orders-consumer
  consumerCluster: eu-west-1
  queues:
    - id: orders
      kind: sqs
      appConfig:
        queue:
          - env: ORDERS_QUEUE_NAME
```

The name is one of the keys of the Primary's `operator.multiCluster.clusters`, or the Primary's own `operator.multiCluster.clusterName` when it runs workloads. A session that splits queues is refused when the name matches none of the clusters it spans; the error lists them. A session that splits no queues never looks at the name.

If the workload's queues still come from a `MirrordWorkloadQueueRegistry` or a `MirrordKafkaTopicsConsumer`, use a `targetSelector` config that sets only `consumerCluster`. A config with `targetRef` replaces both, so the session would lose their queues.

Leave `consumerCluster` unset to keep splitting on every workload cluster. `consumerCluster` needs operator `3.233.0` or later on every cluster; the Primary refuses the session and names the cluster whose operator is older, or whose license does not include the feature.

### Per-Service Details

Most services behave identically everywhere, with small differences in where temporary resources are created. The list below describes a session without a [consumer cluster](#splitting-from-one-cluster). With one set, only that cluster creates temporary resources and patches its workload, for every service.

* **[Amazon SQS](../sharing-the-cluster/queue-splitting/sqs.md)** — each Workload cluster creates its own temporary queues and patches the target workload locally. Session queue names are shared between clusters so matched messages from every cluster reach your session.
* **[GCP Pub/Sub](../sharing-the-cluster/queue-splitting/gcp-pubsub.md)** — each Workload cluster creates its own fallback topic and subscription (what the deployed workload reads from). The per-session topic and subscription are created once on the Default cluster, and their names are shared with the other clusters for reuse.
* **[`mirrord subscribe`](subscribe.md#multi-cluster)** — one subscription against the Primary streams the events of every cluster, each naming the cluster that intercepted it.

***

## Preview Environments in Multi-Cluster

`operator.multiCluster.preview.mode` decides where a [preview environment](../use-cases/preview-environments.md)'s pods run:

| | `default-cluster` (the default) | `replicas` |
| --- | --- | --- |
| Preview pods run on | The Default cluster | Every workload cluster that has the target |
| HTTP reaches the preview from | The Default cluster only | Every cluster |
| Queue messages reach the preview from | Every cluster (Temporal tasks: the Default cluster only) | Every cluster |
| [Kafka branching](#kafka-branching-in-multi-cluster) | The preview's pods read the branch | Every replica reads the same branch (operator and Helm chart `3.249.0` or later on the Primary, on the Default cluster, and on every other cluster that runs its pods) |

With `default-cluster`, a Temporal task matched on another cluster waits in that cluster's operator, and once the preview's session queue there reaches the [task buffer cap](../sharing-the-cluster/queue-splitting/temporal.md#task-buffer-cap), that cluster drops the preview's new matched tasks on operator `3.248.0` or later, while its deployed worker keeps getting its own. On operators `3.241.0` to `3.247.0`, that cluster's split instead stops polling the task queue for that task kind, its deployed worker included, until the preview ends. Everything else behaves the same in both modes. Previews do not read [`consumerCluster`](#splitting-from-one-cluster): they split on every cluster either way. With `replicas`, each cluster serves its own traffic and idles on it independently, and all replicas share one [branch database](../sharing-the-cluster/db-branching.md) - a write from any cluster is visible to all of them, and nothing reaches the source database.

Replicas on other clusters than the branch's reach the branch database through a tunnel between the operators, initiated by the Primary. Workload clusters need no route to the branch's cluster, and no cluster credentials are ever placed in your namespaces.

![Preview replicas: every workload cluster serves its own traffic, and replicas reach the shared branch database through the operator tunnel](../.gitbook/assets/preview-h2.svg)

Use `replicas` when preview traffic enters through a load balancer spanning your clusters or when previews should survive a cluster outage. Stay on `default-cluster` when traffic enters one cluster anyway (share links, steered requests) or when queue splitting is the main feature and none of the split queues is Temporal - for other queues its coverage is identical in both modes. Setup: [Preview Environment Replicas](multi-cluster-setup.md#preview-environment-replicas).

### Previews of Targets That Run on Some Clusters

From operator `3.249.0` on the Primary, a preview's target doesn't have to run on every workload cluster. The preview's pods, copies and queue splits go only to the clusters that have the target.

When the Default cluster doesn't have the target, the first cluster by name that has it takes the Default cluster's part for that preview. Wherever this page says that something of a preview happens on the Default cluster, such as running its pod or receiving its synced code, it happens there instead. The `mirrord preview` commands still go to the Primary, which reaches that cluster for you.

* The cluster is picked when the preview starts and doesn't change. The `operator.metalbear.co/preview-home-cluster` annotation of the preview's `PreviewSession` on the Primary names it.
* `operator.previewEnv` has to be on in the chart of every cluster that has the target.
* A Primary that runs workloads and isn't the Default cluster can't run a preview. When the preview would run there, it fails, and the error says to deploy the target to the Default cluster too.
* A preview with database branches runs on the cluster that built them when that cluster has the target. When it doesn't, the preview runs where it would without branches, and needs operator `3.251.0` or later, see [Previews With a Branch on Another Cluster](#previews-with-a-branch-on-another-cluster).
* A preview with [Kafka branching](#kafka-branching-in-multi-cluster) still has its broker on the Default cluster and reaches it from there, so both clusters' charts need the Kafka values.

### Previews With a Branch on Another Cluster

From operator `3.251.0`, a preview can use a [branch database](../sharing-the-cluster/db-branching.md) that another cluster built, in both preview modes. Say `orders` runs only on cluster A, which is the Default cluster, `billing` runs only on cluster B, both in the namespace `shop`, and both should work on the same data. Start `orders` with a branch `id` of `checkout`, as a session or a preview, then preview `billing` with the same `id`. The branch stays on cluster A, the preview runs on cluster B, and both read and write the same database.

The Primary carries the preview's connections to the branch, so the clusters need no route to each other and the branch needs no load balancer. A preview only reaches the branches that its config names.

* mirrord CLI `3.269.0` or later, and operator and Helm chart `3.251.0` or later on the Primary and on the cluster that runs the preview. When the preview's cluster is older, the preview fails and the error names that cluster.
* The preview's cluster has to meet the [requirements](multi-cluster-setup.md#preview-environment-replicas) of a cluster that runs replicas.
* Both targets have to be in namespaces of the same name, and both configs need the same branch `type`, `id` and, for PostgreSQL, `additional_databases`. Otherwise each service gets a branch of its own.
* With [`dbBranches.location`](#where-branches-are-built) set to `default-cluster`, the service that runs on the Default cluster has to create the branch. Start it first, and don't start both with one `mirrord preview up`.
* With `target-cluster`, two previews can start in any order. A local session has to start before the previews, because it can only use a branch on its own target's cluster.
* A preview can use several branches that are on different clusters.
* A preview without a target, which runs no pods and just keeps its branches up, can use only branches on the Default cluster, where the ones it creates are built. With a branch on another cluster, it fails.
* The branch stays up while such a preview uses it. After the preview ends, the branch expires after its own time-to-live, unless something else uses it.
* While the Primary is down, the preview can't reach the branch, and reconnects once it is back. If the Primary stays down for longer than about 7 minutes, the branch can expire and its data is gone. A branch with a time-to-live over 15 minutes lasts at least half of it.
* [Policies](../sharing-the-cluster/policies.md#db-branching-policy) of the cluster that builds the branch apply when it is created. Policies of the preview's cluster apply when the preview starts. With `replicas`, that is the cluster in the `operator.metalbear.co/preview-home-cluster` annotation.
* A Redis branch with `"cluster": true` works only when the preview runs on the cluster that built all of its branches. Otherwise the preview fails when it starts, and the error says what to change.
* S3 and turbopuffer branches aren't in a cluster, so the preview connects to them directly, and its cluster needs access to them.

### Code Sync in Multi-Cluster

A preview with [code sync](../use-cases/preview-environments-code-sync.md) gets its code on the Default cluster. With `replicas`, the preview's pods on the other workload clusters fetch the code from that pod, and start once the first sync has landed there.

Code sync to replicas needs mirrord operator `3.244.0` or later, with operator Helm chart `3.244.0` or later, on the Primary and on every workload cluster. Every workload cluster also meets the code sync [Requirements](../use-cases/preview-environments-code-sync.md#requirements), such as Kubernetes `1.29`: one that doesn't fails its replica, and with it the preview. A value that you set under `operator.preview.codeSync` on the Default cluster, such as `storageClassName`, goes on every workload cluster's chart too.

In some cases a preview with code sync runs its pods on the Default cluster only, in `replicas` mode too, so HTTP that enters another cluster doesn't reach it. The `operator.metalbear.co/preview-replicas-degraded` annotation of the preview's `PreviewSession` on the Primary names the reason:

* before the first sync, the code hasn't reached the Default cluster yet
* a workload cluster runs an operator that is too old
* the target's pods use `hostNetwork` (see [Limitations](#limitations))

If the annotation looks stale, the Primary operator's log names any workload cluster that it can't read.

***

## Limitations

* [Targetless mode](targetless.md) is not supported in multi-cluster sessions — a target is required so the operator can resolve it on each Workload cluster.
* Multi-cluster sessions only start when connecting to the Primary cluster. Connecting directly to a downstream cluster starts a regular single-cluster session there.
* With a Primary older than operator `3.249.0`, every workload cluster must run the target, and a session fails if one of them doesn't. From `3.249.0`, some features still need the target on the Default cluster, see [Targets That Run on Some Clusters](#targets-that-run-on-some-clusters).
* `multi_cluster: false` is not supported with `managementOnly: true`. See [Management-Only Mode](#management-only-mode).
* [Kafka branching](#kafka-branching-in-multi-cluster) is not supported in sessions that copy their target (`copy_target`, Job and CronJob targets, queue splits the Primary runs only on a copy) or while logged in to the operator.
* The per-target RBAC check does not apply to sessions, only to preview environments on a cluster that checks their creator itself — see [Access Control](#access-control) and use [MirrordPolicy](../sharing-the-cluster/policies.md) to restrict operations per target.
* With `replicas` and code sync, a replica woken by traffic to its own cluster, while the Default cluster's pod is idle, keeps its old code until that pod wakes too. [`mirrord preview wake`](../use-cases/preview-environments.md#waking-idle-previews) wakes the preview on every cluster at once.
* In replicas mode, a preview with code sync on a `hostNetwork` target runs its pods on the Default cluster only: such a pod can't serve the code to other clusters. To run it on every cluster, preview it without code sync, with `mirrord preview up`.
* With `replicas` and code sync, a replica's synced directories match the Default cluster's pod, including files that the Default cluster's app wrote there. Files that the replica's own app wrote there are deleted, unless the sync [ignores](../use-cases/preview-environments-code-sync.md#what-gets-synced) them.
* With `replicas` and code sync, a file in a synced directory that the Default cluster's app keeps rewriting stops the syncs to the replicas, and the preview's status doesn't say why. On the Default cluster, `kubectl logs <pod> -c mirrord-sync` names the file: add it to your `.gitignore` or to the entry's `ignore` list, and sync again.

***

## What's Next?

To set up multi-cluster, see the [Multi-Cluster Setup](multi-cluster-setup.md) guide, which covers authentication methods, Helm configuration, and RBAC.

{% content-ref url="multi-cluster-setup.md" %}
[multi-cluster-setup.md](multi-cluster-setup.md)
{% endcontent-ref %}

For which features are supported in multi-cluster mode and at what maturity level, see the [Feature Support Matrix](../reference/feature-matrix.md).
