# MirrordSplitConfig — Temporal reference

The `MirrordSplitConfig` links a target worker workload to the Temporal task queues it polls, so the operator knows what to split. The CRD type is defined in the cluster when the operator is installed with `operator.temporalSplitting: true` — verify with `kubectl get crd mirrordsplitconfigs.queues.mirrord.metalbear.co`.

- **API version:** `queues.mirrord.metalbear.co/v1`
- **Kind:** `MirrordSplitConfig`
- **Namespace:** must be the **same namespace as the target workload**.
- **Versions:** operator **3.170.0+**, CLI **3.221.0+**.

## Spec fields

### `spec.targetRef` (required)

Reference to the workload whose pods poll the task queue:

| Field | Description |
| --- | --- |
| `apiVersion` | API version of the workload, e.g. `apps/v1` |
| `kind` | `Deployment`, `StatefulSet`, or `Rollout` |
| `name` | Name of the workload |

### `spec.clientConfigs` (optional)

Sets a default `MirrordPropertyList` per queue kind, so individual queues don't need to repeat `clientConfig`:

```yaml crd
clientConfigs:
  temporal: temporal-config
```

### `spec.queues[]` (required)

One entry per Temporal task queue the worker consumes:

| Field | Required | Description |
| --- | :---: | --- |
| `id` | ✓ | Arbitrary queue ID that developers reference from mirrord.json `split_queues`. |
| `kind` | ✓ | Must be `temporal`. |
| `clientConfig` | No | Name of the `MirrordPropertyList` with the Temporal connection. Falls back to `spec.clientConfigs.temporal`. |
| `appConfig.taskQueue` | ✓ | How the worker discovers the task queue name. The operator patches this to a virtual task queue name. |
| `appConfig.temporalAddress` | No | Env var holding the Temporal frontend address. The operator patches it so the worker connects to the operator's proxy instead of the real frontend. |
| `appConfig.temporalNamespace` | No | Env var holding the Temporal namespace. |
| `queueConfig` | No | Name of a `MirrordPropertyList` with per-queue settings (`max_buffered_tasks` — see the property-list reference). |
| `keyJqFilter` | No | A jq program returning a task's session key, so a session with no `filter`/`message_filter`/`jq_filter` on this queue still gets only the tasks carrying its own `key` (a task with no key, or one the program errors on, goes to the deployed worker). An explicit filter the session sets itself — an empty `message_filter: {}` included — replaces it. Add `enforceFilter: true` next to it to refuse a session that sets its own filter on the queue. Same jq constraints as a session's own `jq_filter`. Requires mirrord **3.283.0+** and operator **3.230.0+**. |

### `appConfig` source structure

Each `appConfig` field is a **list of sources**, same structure as other queue services:

| Key | Description |
| --- | --- |
| `env` | Exact env var name holding the value. |
| `envLike` | Regex over env var names, for when the exact name varies. |
| `volume` | Read the value from a file mounted from a `configMap` volume (`volume.name` for the pod-spec volume, `volume.file` for the path within it), instead of an environment variable. Requires operator **3.198.0+**. `env`/`envLike` takes precedence if also set on the same entry; `fallback` and `containerNames` don't apply to it — the file is shared by every container that mounts the volume. The operator serves your local worker a copy of the file carrying its own session queue names, in-flight over the session; the original ConfigMap is never modified. |
| `podFile` | Read the value from a file that exists only inside the running pods, with no ConfigMap/Secret behind it (e.g. rendered by `vault-agent-injector` or a secrets-store CSI driver). `podFile.path` is the absolute in-container path; `podFile.container` is the container to read it from, defaulting to a `vault-agent` sidecar if present, else the pod's first application container. Requires operator **3.201.0+**. The other source wins if `env`/`envLike`/`volume` is also set on the same entry, and `podFile` is ignored; `fallback` doesn't apply to it. The operator reads the file via `pods/exec` (`cat`) in a running target pod, then mounts a Secret with the substituted content over the same path — the same kind of restart env var injection causes. |
| `fallback` | Literal value used when no env var matches. |
| `valueSelector` | A selector over nested keys and `.[]` (to iterate arrays or object values) for JSON-valued env vars — not a full jq expression; pipes and functions are not supported. |
| `valuePattern` | Regex to swap a name embedded inside a larger value. |
| `containerNames` | Container names the source applies to (omit for all containers). For `podFile`, this limits which containers get the overriding mount; without one, every application container gets it. Legacy spelling: `containers` (still supported; don't set both on the same entry). |

The operator can only read env vars that are either defined directly in the pod template (`value`, or `valueFrom` via ConfigMap reference) or loaded from ConfigMaps via `envFrom`. Env vars injected at runtime (e.g. by Vault sidecars) are invisible to it this way — use a `podFile` source instead.

### `spec.drainTimeout` (optional)

After the last session against a target ends (and after `spec.ttl`), the operator drains the split: it stops polling the real task queue and waits for the deployed worker to take the tasks held in the main virtual task queue, then tears the split down. The deployed worker gets no new tasks from the task queue during the drain. A session that starts during the drain reuses the split. Requires operator **3.243.0+**; earlier operators tear down without a drain and ignore `drainTimeout` on a Temporal split.

The teardown restarts the worker to remove the patch and waits up to 10 minutes for it, so a patched pod can outlive the split. Operator **3.245.0+** relays such a pod's polls to the real task queue until it is replaced; see the "deployed worker stopped getting tasks" scenario in `SKILL.md` for when that stops.

| `drainTimeout` (seconds) | Behavior |
| --- | --- |
| unset | Wait up to 60 seconds (a cap, unlike the other queue types, where unset means no cap). |
| `0` | Tear down immediately. Held tasks are dropped. |
| `N` | Wait up to `N` seconds; ends early once the deployed worker took every held task. |

In a config that also splits another queue type, the split waits for that queue up to `drainTimeout`, or with no cap when unset. Temporal polling resumes 60 seconds after it stopped when `drainTimeout` is unset; with `drainTimeout` over 60, once the deployed worker took the held tasks and no sooner than 60 seconds after the stop; with 60 or less the split ends first. Tasks the deployed worker has not taken when the split ends are dropped.

The drain also waits up to about 30 seconds for the operator's polls in flight to end, so an idle split still stays that long after `spec.ttl` (or `drainTimeout`, if shorter). A poll still in flight when the split is removed before its drain ends, or after polling resumed for another queue type, can still take a task that no worker gets until it times out. Tasks still held when the split is removed are dropped with a warning in the operator log naming the task queue, `drainTimeout: 0` included; Temporal schedules a dropped workflow task again when its timeout runs out, and a dropped activity task only if its retry policy allows another attempt.

## Full example

```yaml crd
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

This says: target the deployment `temporal-worker` in `workflows`; the Temporal connection comes from the `temporal-config` property list; the worker reads its task queue name from `TEMPORAL_TASK_QUEUE`; the operator patches `TEMPORAL_ADDRESS` to point the worker at its proxy and reads the Temporal namespace from `TEMPORAL_NAMESPACE`; developers reference this queue as `orders-task-queue` in mirrord.json.

## Filter semantics (developer side)

mirrord.json entries for these queues use `queue_type: "Temporal"`.

- `message_filter` keys: `workflow_id`, `workflow_type`, `activity_type`, `header.<name>`, or any other key (matched against a Temporal search attribute of that name). All entries must match. Empty `message_filter` with no `jq_filter` = match-none.
- `jq_filter` runs over a per-task JSON doc with `task_type` (`"activity"` or `"workflow"`):
  - activity tasks: `workflow_namespace`, `workflow_id`, `run_id`, `workflow_type`, `activity_type`, `activity_id`, `attempt`, `header`, `input` (array of decoded payloads)
  - workflow tasks: `workflow_id`, `run_id`, `workflow_type`, `attempt`, `task_queue`, `cron_schedule`, `identity`, `first_execution_run_id`, `header`, `search_attributes`, `memo`, `input`
- Both filters set = both must match.
- `queue_mode: "mirror"` is **not supported** for Temporal (steal-only).
- If two sessions' filters match the same task, the most recently started session gets it.
- With `operator.injectSessionKeyHeader` enabled, only **activity** tasks routed to a session carry the `mirrord-key` header; workflow tasks are never stamped (their header lives in replayed workflow history).

## Observing splits

With operator + CLI **3.223.0+**, splitting status is live-queryable:

```bash
mirrord queues status            # one row per active split (alias: mirrord qs status)
mirrord qs status -A             # all namespaces
mirrord qs status <name>         # detail: filters, resolved queues, patched pods
kubectl get queuesplits -A       # same data via a read-only Kubernetes-style API
```
