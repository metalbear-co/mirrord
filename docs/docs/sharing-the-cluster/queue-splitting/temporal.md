---
title: Temporal
tags:
  - team
  - enterprise
---

This page covers queue splitting for [Temporal](https://temporal.io). For the general concepts and the message filter reference shared by all queue services, see the [Queue Splitting overview](../queue-splitting.md).

For a walkthrough with a sample app, see the [tutorial](https://metalbear.com/mirrord/docs/guides/queue-guides/how-to-test-temporal-workers).

The word "queue" on this page refers to a Temporal task queue.

{% hint style="info" %}
Queue splitting for Temporal requires mirrord operator `3.170.0` or later and mirrord CLI `3.221.0` or later.
{% endhint %}

## How It Works

Temporal has no native way to "split" a task queue, so the mirrord operator does it with a small gRPC proxy and a set of virtual task queues.

![Temporal queue splitting full system flow](../../.gitbook/assets/temporal-full-flow.svg)

When a Temporal splitting session starts, the operator starts polling the real task queue itself, buffering the tasks it receives in memory. It then patches the deployed worker to poll a **main virtual task queue** instead of the real one, and to talk to an operator-hosted Temporal proxy instead of the real Temporal frontend. The proxy serves polls for the virtual queues from the buffered tasks, while forwarding everything else (task completions, heartbeats, and so on) to the real frontend.

Each user who starts a session gets their own **session virtual task queue**. The operator evaluates the user's filter against each task and routes matching tasks to that user's session queue; everything else goes to the main virtual queue that the deployed worker reads. If a session ends with tasks still buffered for it, those tasks move to the main queue for the deployed worker. A split resumed after an operator restart routes a session's matching tasks to the main queue until the session re-attaches.

If two users' filters both match the same task, only one of them gets it: the task goes to whichever of those sessions started most recently.

An app whose Temporal client reads the same address and task queue settings as its worker sends its workflow starts, schedules, standalone activities and activity option updates through the proxy, with its virtual queue in them. With mirrord operator `3.242.0` or later, the proxy puts the real task queue in place of a running split's virtual queue in those requests, so the work runs on the real task queue and the filters route it like any other task. Such a workflow start does not use eager start: its first task goes through the filters too. With an earlier operator, have your client name the real task queue in those requests.

Schedules, workflows and activities that were put on a virtual task queue (a `mirrord-` name, or one rendered from `tmpNameTemplate`) stay on it. An earlier operator leaves them there. So can an update sent right after the operator restarts, before the split is back. So can an update from a pod that outlives its split, once the operator stops relaying for it (see [Keeping the split after the last session](#keeping-the-split-after-the-last-session)). Update those schedules and activity options to the real task queue by hand, and terminate those workflows and start them again.

The operator applies the filter to each task, not to each workflow. A `workflow_id` filter matches the workflow tasks and the activity tasks of a workflow, because both carry the workflow ID. An `activity_type` filter matches activity tasks only, so the workflow tasks of the same workflow go to the deployed worker.

![Temporal queue splitting detailed system flow](../../.gitbook/assets/temporal-detailed-flow.svg)

## Enabling Temporal Splitting in Your Cluster

{% stepper %}
{% step %}
#### Enable Temporal splitting in the Helm chart

Enable the `operator.temporalSplitting` setting in the [mirrord-operator Helm chart](https://github.com/metalbear-co/charts/blob/main/mirrord-operator/values.yaml).

When enabled, the operator runs a Temporal proxy that deployed workers connect to. Its port defaults to `7233` and can be changed with the `operator.temporalProxy.port` helm value.
{% endstep %}

{% step %}
#### Create a MirrordPropertyList

The operator needs to connect to your Temporal frontend to poll the real task queue. Define the connection in a `MirrordPropertyList` ([`CustomResource`](https://kubernetes.io/docs/concepts/extend-kubernetes/api-extension/custom-resources/)) in the same namespace as the target workload (and the `MirrordSplitConfig`), or in the operator's namespace to share it across namespaces - see [Sharing Property Lists Across Namespaces](../queue-splitting.md#sharing-property-lists-across-namespaces).

```yaml
apiVersion: mirrord.metalbear.co/v1
kind: MirrordPropertyList
metadata:
  name: temporal-config
  namespace: workflows
spec:
  properties:
    - name: address
      value: temporal-frontend.temporal.svc.cluster.local:7233
    - name: namespace
      value: default
```

Supported properties:

| Property        |                                                       Description                                                       | Required | Default |
| --------------- | :---------------------------------------------------------------------------------------------------------------------: | :------: | :-----: |
| `address`       | Temporal frontend address (`host:port` or a full URL). A bare `host:port` gets its scheme from the `tls` setting.       |     ✓    |         |
| `namespace`     |                                          Temporal namespace the operator polls.                                         |     ✓    |         |
| `tls`           |          Set to `"true"` to connect over TLS. Implied when any of the `tls*` properties below are set.                  |    No    | `false` |
| `apiKey`        |                                                 Temporal Cloud API key.                                                 |    No    |         |
| `tlsCaCert`     |      PEM CA bundle used to verify the frontend's certificate when it is not signed by a publicly trusted root.          |    No    |         |
| `tlsClientCert` |             PEM client certificate presented to a frontend that requires mutual TLS. Requires `tlsClientKey`.           |    No    |         |
| `tlsClientKey`  |                     PEM private key for `tlsClientCert`. Requires `tlsClientCert`.                                      |    No    |         |
| `tlsServerName` |  Overrides the domain name the frontend's certificate is verified against, when the dial address does not match it.     |    No    |         |

#### TLS and mutual TLS

A frontend behind regular TLS only needs `tls: "true"`. For example, Temporal Cloud with an API key — its certificate is signed by a publicly trusted CA, so nothing else is required:

```yaml
spec:
  properties:
    - name: address
      value: my-namespace.a1b2c.tmprl.cloud:7233
    - name: namespace
      value: my-namespace.a1b2c
    - name: tls
      value: "true"
    - name: apiKey
      valueFrom:
        secretKeyRef:
          name: temporal-cloud-api-key
          key: apiKey
```

If the frontend's certificate is signed by a private CA instead (common for self-hosted clusters), also set `tlsCaCert` to a PEM CA bundle that can verify it.

If the frontend requires **mutual TLS** (the client must present a certificate, as with Temporal Cloud's mTLS authentication or an mTLS-protected self-hosted cluster), the operator needs its own certificate: set `tlsClientCert` to the client certificate and `tlsClientKey` to that certificate's private key — the two always go together. Keep certificate material in a Kubernetes `Secret` and reference it with `secretKeyRef` rather than inlining it:

```yaml
spec:
  properties:
    - name: address
      value: temporal-frontend.mycompany.internal:7233
    - name: namespace
      value: production
    - name: tlsCaCert
      valueFrom:
        secretKeyRef:
          name: temporal-client-tls
          key: ca.crt
    - name: tlsClientCert
      valueFrom:
        secretKeyRef:
          name: temporal-client-tls
          key: tls.crt
    - name: tlsClientKey
      valueFrom:
        secretKeyRef:
          name: temporal-client-tls
          key: tls.key
```

Setting any `tls*` property implies `tls: "true"`, and setting only one of `tlsClientCert`/`tlsClientKey` fails with an error when the split starts. The operator reads the connection settings when a split starts, so rotated certificates are picked up by the next split, not by ones already running.

{% hint style="info" %}
TLS applies to the connection between the **operator** and the Temporal frontend. Deployed workers patched into a split connect to the operator's in-cluster Temporal proxy over plaintext gRPC.
{% endhint %}

{% hint style="warning" %}
Operator `3.205.0` and later accept gzip and deflate compressed gRPC requests from workers. Earlier operators do not support gRPC compression. Python's `temporalio` SDK enables gzip by default, which fails on those operators with `grpc compression not supported`. On an operator earlier than `3.205.0`, disable compression on the worker client, for example `grpc_compression=GrpcCompression.NONE` on `Client.connect`.
{% endhint %}
{% endstep %}

{% step %}
#### Create a MirrordSplitConfig

On operator installation with `operator.temporalSplitting` enabled, a new [`CustomResource`](https://kubernetes.io/docs/concepts/extend-kubernetes/api-extension/custom-resources/) type is defined in your cluster - `MirrordSplitConfig`. Users with permissions to get CRDs can verify its existence with `kubectl get crd mirrordsplitconfigs.queues.mirrord.metalbear.co`.

Create a `MirrordSplitConfig` for the target worker. Temporal uses `kind: temporal` in queue entries.

```yaml
apiVersion: queues.mirrord.metalbear.co/v1
kind: MirrordSplitConfig
metadata:
  name: temporal-worker-split
  namespace: workflows
spec:
  targetRef:
    apiVersion: apps/v1
    kind: Deployment
    name: temporal-worker
  clientConfigs:
    temporal: temporal-config
  queues:
    - id: orders-task-queue
      kind: temporal
      appConfig:
        taskQueue:
          - env: TEMPORAL_TASK_QUEUE
        temporalAddress:
          - env: TEMPORAL_ADDRESS
        temporalNamespace:
          - env: TEMPORAL_NAMESPACE
```

The `MirrordSplitConfig` above says that:

1. It targets the deployment `temporal-worker` in namespace `workflows`.
2. The Temporal connection comes from the `temporal-config` `MirrordPropertyList`.
3. The worker reads its task queue name from environment variable `TEMPORAL_TASK_QUEUE`.
4. The operator patches `TEMPORAL_ADDRESS` so the worker connects to the operator's Temporal proxy, and reads the Temporal namespace from `TEMPORAL_NAMESPACE`.
5. The task queue can be referenced in a mirrord config under ID `orders-task-queue`.

#### Link the config to the deployed worker

The `MirrordSplitConfig` is a namespaced resource. The target workload reference is specified with `spec.targetRef`:

* `apiVersion` - API version of the Kubernetes workload (e.g. `apps/v1`).
* `kind` - type of the workload. Supported: `Deployment`, `StatefulSet`, `Rollout`.
* `name` - name of the workload.

#### Describe consumed task queues

Each entry in the `spec.queues` list describes a Temporal task queue consumed by the worker. Each `appConfig` field uses the same structure as other queue services (`env`, `envLike`, `volume`, `fallback`, `valueSelector`, `valuePattern`, `containerNames`):

* `id` - arbitrary queue ID that developers [reference](temporal.md#setting-a-filter) from their mirrord config.
* `kind` - must be `temporal`.
* `clientConfig` (optional) - name of a `MirrordPropertyList` with the Temporal connection. Can also be set once for all Temporal queues with `spec.clientConfigs.temporal`.
* `appConfig.taskQueue` (required) - how the worker discovers the task queue name. The operator patches this to a virtual task queue name.
* `appConfig.temporalAddress` (optional) - the environment variable holding the Temporal frontend address. The operator patches it so the worker connects to the operator's proxy instead of the real frontend.
* `appConfig.temporalNamespace` (optional) - the environment variable holding the Temporal namespace.
* `queueConfig` (optional) - name of a `MirrordPropertyList` with per-queue settings (see below).

#### Per-queue options

Temporal-specific options live in a `MirrordPropertyList` referenced by the queue's `queueConfig`:

* `max_buffered_tasks` - the maximum number of workflow tasks and, separately, activity tasks the operator buffers per virtual task queue. Operator `3.241.0` or later buffers 128 of each when the key is omitted, and when the queue has no `queueConfig` at all, as in the example above. Set a positive integer to raise or lower the cap, or `0` to turn it off. The operator reads it when a split starts or resumes after an operator restart, so a change applies from then on. [Task buffer cap](#task-buffer-cap) says what a full buffer does.

```yaml
apiVersion: mirrord.metalbear.co/v1
kind: MirrordPropertyList
metadata:
  name: temporal-queue-settings
  namespace: workflows
spec:
  properties:
    - name: max_buffered_tasks
      value: "256"
```

{% hint style="warning" %}
The mirrord operator can only read consumer's environment variables if they are either:

1. defined directly in the workload's pod template, with the value defined in `value` or in `valueFrom` via config map reference; or
2. loaded from config maps using `envFrom`.
{% endhint %}
{% endstep %}
{% endstepper %}

## Task buffer cap

On operator `3.241.0` or later, the operator keeps at most `max_buffered_tasks` (128 by default) workflow tasks and, separately, activity tasks in memory per virtual task queue.

* **A full main queue pauses that split's polls.** While the main virtual task queue of a split is full for a task kind, the split stops polling that original task queue for that kind until the deployed worker brings it below the cap again. Sessions on the split get no new tasks of that kind meanwhile. Another split polling the same task queue keeps polling.
* **A full session queue drops what it gets.** On operator `3.249.0` or later, a task routed to a session whose queue is full is dropped, and the split keeps polling for the main queue and the other sessions. Temporal dispatches a dropped task again once its timeout is over, as far as its retries allow, so a dropped activity spends an attempt, and a dropped query fails at its caller's deadline. From a workflow task's fourth attempt on, Temporal adds a backoff to its timeout that doubles from 5 seconds up to 10 minutes by default, so after a long pause a dropped workflow task can take minutes to come back. The session queue keeps the tasks it already holds.
* **Timed-out tasks leave the buffer.** On operator `3.249.0` or later, a buffered task whose timeout is over is removed when a worker polls its queue, when a new task is routed to its session queue, or when its session's tasks move to the main queue, so it never reaches a worker. A main queue keeps timed-out tasks until the deployed worker polls, and they count against its cap until then. For an activity that is the soonest of its StartToClose timeout, its heartbeat timeout and what is left of its ScheduleToClose timeout; for a workflow task, the workflow task timeout with Temporal's backoff from the fourth attempt on. A workflow task past its third attempt whose history is too long for one page stays until a worker takes it or the next workflow task of its run reaches the same session queue, since its timeout is not in the part of the history the task carries.
* **A main queue no worker polls stays full.** It holds the split's polls until a worker polls it or the split goes away, for example while the target is scaled to zero. After a session ends, the main queue can sit above the cap until the deployed worker brings it below.
* **Restarts and drains drop tasks.** A split that ends drops the tasks its drain left (see [Keeping the split after the last session](#keeping-the-split-after-the-last-session)), and an operator restart drops every buffered task. Temporal dispatches them again when their timeouts run out.
* **Timeouts keep running.** A buffered task's Temporal timeouts keep running while it waits, a query or a Workflow Update held past its caller's deadline fails, and an activity left waiting in Temporal through a long pause can hit its ScheduleToStart timeout.
* **The operator log shows holds and drops.** The warning `Virtual queue buffer is full, pausing polls of the original task queue` names the virtual queue, task queue and task kind, and how long the hold has lasted. It is logged once a hold lasts a second and again every minute while the queue stays held. A new hold for a task kind warned about less than a minute ago is logged once that minute is up, if the hold lasts until then. The warning `Session virtual queue buffer is full, dropping the tasks routed to it` names the session's virtual queue, task queue and task kind, and how many tasks it dropped since the last such warning. It is logged at the first drop and at most once a minute after that. Drops that no warning counted yet are logged as `Session virtual queue buffer has room again, after dropping tasks routed to it` with the first task routed to the queue that fits a minute or more after the last of these warnings for that queue and task kind, or as `Session virtual queue removed after its full buffer dropped tasks routed to it` when the session ends. An operator restart drops that count.
* **Size the operator's memory for it.** Set `operator.limits.memory` for the cap, times two task kinds, times the virtual task queues (the main one plus one per session), times the size of a task, summed over the split workloads and their task queues. At 200 KB per task, one workload with one task queue and one session comes to about 100 MB, about a quarter of the chart's default limit of 384Mi (half of 200Mi before operator `3.247.0`), and the `256` in the [per-queue options](#per-queue-options) example doubles that.
* **Earlier operators**: operators `3.241.0` to `3.248.0` also pause the split's polls while a session's queue is full, a session queue no worker polls holds them until the session ends, nothing is dropped while the split runs, and timed-out tasks stay in the buffer. Operators before `3.241.0` buffer without a limit when the key is omitted; with a cap set, they drop new tasks at a full main queue and send a session's tasks to the main queue when the session queue is full.

## Keeping the split after the last session

When the last session against a target ends, tasks that are still buffered for a session go to the main virtual task queue. Once `spec.ttl` runs out, the operator drains the split, as described below, restarts the deployed worker back onto the real task queue, and removes the split.

To keep the split for a time so that a new session reuses it with no restart, set `spec.ttl` on the `MirrordSplitConfig`:

| `spec.ttl`  | Behavior                                                                                   |
| ----------- | ------------------------------------------------------------------------------------------ |
| `N`         | Keep the split for up to `N` seconds. A session that starts in that time reuses it.        |
| `0` / unset | Start the drain as soon as the last session ends.                                          |

After `spec.ttl`, the operator drains the split. It stops polling the real task queue and waits for the deployed worker to take the tasks it holds in the main virtual task queue. The deployed worker gets no new tasks from the task queue during the drain. A session that starts during the drain reuses the split, and the operator polls the task queue again. `spec.drainTimeout` caps the drain:

| `spec.drainTimeout` | Behavior |
| ------------------- | -------- |
| `N`                 | Wait up to `N` seconds for the deployed worker to take the held tasks. The drain ends early once it took them all. |
| `0`                 | Remove the split at once. Tasks the operator holds are dropped. |
| unset               | Wait up to 60 seconds. |

Unlike the other queue types, an unset `spec.drainTimeout` on a Temporal split is a 60 second cap, not an unlimited wait. In a `MirrordSplitConfig` that also splits another queue type, the split waits for that queue up to `spec.drainTimeout`, or with no cap when it is unset. Meanwhile, the operator polls the Temporal task queue again and holds its tasks for the deployed worker. It does so 60 seconds after polling stopped when `spec.drainTimeout` is unset. With a `spec.drainTimeout` over 60 seconds, it does so once the deployed worker took the held tasks, and no sooner than 60 seconds after polling stopped. With a `spec.drainTimeout` of 60 seconds or less, the split ends first. Tasks the deployed worker has not taken when the split ends are dropped, as described below.

The drain also waits for the operator's polls in flight on the task queue to end, which takes up to about 30 seconds. So a split that holds no task still stays for up to about 30 seconds after `spec.ttl`, or for `spec.drainTimeout` when that is shorter.

The restart can take minutes. The operator waits for it for up to 10 minutes, so a patched pod can also outlive the split. With mirrord operator `3.245.0` or later, a patched pod keeps getting tasks from the real task queue until it is replaced:

* **During the worker restart**, the proxy answers its polls of the main virtual task queue from the real task queue whenever the split holds no task of that kind.
* **After the split is removed**, the proxy keeps doing so. It stops after 10 minutes with no poll from the pod and no reply or heartbeat sent through the operator in its Temporal namespace. That can happen when long activities that send no heartbeat hold all of the worker's slots. The pod then gets no tasks until it is replaced.
* **After an operator restart**, the pod gets no tasks until the restarted operator finishes removing the split. That takes up to about 15 minutes: up to 10 for the worker restart, then up to 5 to rebuild the split. The relay then comes back only if the restarted operator could rebuild the split. It can't, for example, when the split's queues in the `MirrordSplitConfig` changed or the config was removed while the operator was down, or when the operator can't connect to Temporal in time. Nothing relays either when the split was already removed before the operator restart. When the relay doesn't come back, the pod gets no tasks until it is replaced, so delete it.

Earlier operators give a patched pod no tasks from the start of the restart until the pod is replaced. Delete the pod to get its replacement onto the real task queue.

When the split is removed with tasks still held, the operator logs a warning with the task queue and the number of tasks it drops. This holds with `spec.drainTimeout: 0` too. A poll still in flight when the split is removed can still take a task, which then reaches no worker until it times out. That happens only when the split is removed before its drain ends, or after the operator polled the task queue again while another queue of the split drained. Temporal schedules a dropped workflow task again once its timeout runs out, and a dropped activity task once its timeout runs out if its retry policy allows another attempt.

{% hint style="info" %}
`spec.ttl` requires mirrord operator `3.194.0` or later. The drain requires mirrord operator `3.243.0` or later. Earlier operators remove the split without a drain, drop the tasks the split holds, and ignore `spec.drainTimeout` on a Temporal split.
{% endhint %}

## Queue mode

Temporal supports `steal` only. Temporal hands each task to exactly one worker poll, so there is no way to deliver one task to both your local worker and the deployed one.

A `mirror` request - `queue_mode: mirror` on a Temporal queue, or `mirrord up` in mirror mode - runs as `steal`: matching tasks go to your local worker and the deployed worker does not see them. When the session starts, mirrord prints a warning naming each Temporal queue it does this for.

## Setting a filter

For the full filter reference (`queue_type`, `message_filter`, `jq_filter`), see the [overview](../queue-splitting.md#setting-a-filter-for-a-mirrord-run). Temporal uses `queue_type: Temporal`.

`message_filter` matches regexes against task metadata. The supported keys are:

* `workflow_id` - the workflow ID.
* `workflow_type` - the workflow type name.
* `activity_type` - the activity type name.
* `header.<name>` - a Temporal header value (e.g. `header.x-user`).
* any other key - matched against a [search attribute](https://docs.temporal.io/visibility#search-attribute) of that name.

Filtering on the workflow ID:

```json
{
  "operator": true,
  "target": "deployment/temporal-worker",
  "feature": {
    "split_queues": {
      "orders-task-queue": {
        "queue_type": "Temporal",
        "message_filter": {
          "workflow_id": "^test-local-"
        }
      }
    }
  }
}
```

In the example above, the local worker will receive only tasks whose workflow ID starts with `test-local-`.

Filtering on a Temporal header:

```json
{
  "operator": true,
  "target": "deployment/temporal-worker",
  "feature": {
    "split_queues": {
      "orders-task-queue": {
        "queue_type": "Temporal",
        "message_filter": {
          "header.x-user": "^alice$"
        }
      }
    }
  }
}
```

### Filtering with jq

`jq_filter` runs against a JSON document the operator builds for each task. Every document has a `task_type` field, set to either `"activity"` or `"workflow"`.

* **Activity tasks** include: `workflow_namespace`, `workflow_id`, `run_id`, `workflow_type`, `activity_type`, `activity_id`, `attempt`, `header`, and `input` (an array of decoded payloads).
* **Workflow tasks** include: `workflow_id`, `run_id`, `workflow_type`, `attempt`, `task_queue`, `cron_schedule`, `identity`, `first_execution_run_id`, `header`, `search_attributes`, `memo`, and `input`.

```json
{
  "operator": true,
  "target": "deployment/temporal-worker",
  "feature": {
    "split_queues": {
      "orders-task-queue": {
        "queue_type": "Temporal",
        "jq_filter": "(.input[0] | startswith(\"test-jq-\"))"
      }
    }
  }
}
```

In the example above, the local worker will receive only tasks whose first input argument starts with `test-jq-`.

For compatibility with older operator releases and the legacy `containers` spelling, see [Selecting Containers](../queue-splitting.md#selecting-containers).
