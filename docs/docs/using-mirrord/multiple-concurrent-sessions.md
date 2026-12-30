---
title: "Running Several Services with mirrord up"
tags:
  - oss
  - team
  - enterprise
description: "Use mirrord up to run several mirrord sessions together from one config file."
date: 2026-04-014T16:25:00+04:00
lastmod: 2026-04-014T16:25:00+04:00
draft: false
menu:
  docs:
    parent: "using-mirrord"
weight: 140
toc: true
---

# Running Several Services with mirrord up

## Introduction

`mirrord up` allows creating and running multiple mirrord sessions based on configuration defined in a single file — think `docker compose` but for mirrord. This can be useful for cases when you need to debug multiple related microservices and would like to manage their lifecycle together.

Each service in the file is typically a *different* application with its own target, command, and configuration; this is for debugging several distinct applications together and managing their lifecycle as one unit, not for targeting multiple pods of the same application. For that, see [Targeting Pods by Label](targeting-pods-by-label.md).

## Getting started

The fastest way to get a valid `mirrord-up.yaml` is the interactive wizard:

```sh
mirrord up init
```

It walks you through one or more services, picking each one's target from your cluster, then writes the file (default: `./mirrord-up.yaml`). The generated file contains only the values you set; everything left at its default is omitted. To answer the same questions in your browser, run `mirrord wizard`. See [`mirrord up init`](#mirrord-up-init) below for details.

To write the file by hand instead, start with:

```yaml
services:
  user-auth-service:
    run:
      command: ["python", "-m", "http.server"]

  stage-user-dashboard-app:
    target:
      path: pod/nginx
    run:
      command: ["node", "app.js"]
```

This file is the single source of configuration for all running sessions. Each entry in `services` defines a `mirrord` process that will run as part of the `mirrord up` session. You can leave out `target.path` (or the whole `target`) and `mirrord up` will infer it from the service id — see the `services.*.target` section below.

Now, in the same directory of the `mirrord-up.yaml` file, run

```sh
mirrord up
```

This will start all defined services, and they will run in parallel. The `mirrord up` session will be stopped once it's interrupted (`ctrl-c`) or one of the running mirrord sessions shuts down.

Services default to `split` mode, which steals incoming traffic matching an `http_filter`. When no filter is provided, mirrord generates one from the session key that matches requests whose `baggage` header has the entry `mirrord-session={key}`, among any other entries. In mirrord older than `3.300.1`, this filter also matches longer keys that start with yours: the key `pr-1` also gets the requests of `pr-12`. For requests to reach every service in the session, each service has to forward the `baggage` header to the next one. The [`mirrord-header-propagation`](https://github.com/metalbear-co/skills/tree/main/skills/mirrord-header-propagation) skill sets this up across your services.

If you'd rather have your local process take over a service completely, use `replace` mode — see [Service modes](#service-modes).

## Configuration

### Service modes

Service modes are set per service with `default_mode` in the config file, or for a whole run with the `--mode` flag.

The following config file sets `replace` mode for `user-auth-service`, while leaving `stage-user-dashboard-app` in the default `split` mode.

```yaml
services:
  user-auth-service:
    default_mode: replace
    run:
      command: ["python", "-m", "http.server"]

  stage-user-dashboard-app:
    target:
      path: pod/nginx
    run:
      command: ["node", "app.js"]
```

To override the mode for every service in a run, use `mirrord up --mode replace`.

#### `split`

If none is given, every service uses `split` mode by default. Your local process and the deployed service both keep serving traffic, and only requests matching the service's `http_filter` are stolen to your machine. When no filter is provided, mirrord generates one from the session key that matches requests whose `baggage` header has the entry `mirrord-session={key}`.

#### `replace`

Your local process takes over the service entirely. mirrord creates a copy of the target workload and scales the original down to zero for the duration of the session, so every request that would have reached the deployed service reaches your machine instead.

{% hint style="warning" %}
`replace` scales the deployed workload down to zero while your session runs, so *everyone* hitting that service reaches your local process — not just you. On a shared cluster, prefer `split`.

The original workload is restored when the session ends.
{% endhint %}

`replace` requires the targeted workload to be a deployment, statefulset, or replicaset. It can't be used with a [serverless target](#serverless-targets).

Any `http_filter` set on a service in `replace` mode is ignored.

#### `mirror`

{% hint style="info" %}
This feature requires at least mirrord version 3.258.0.
{% endhint %}

Traffic is mirrored to your local process, and the deployed service runs uninterrupted. Only requests matching the service's `http_filter` are mirrored to your machine. When no filter is provided, mirrord generates one from the session key that matches requests whose `baggage` header has the entry `mirrord-session={key}`.

#### Custom modes

{% hint style="info" %}
This feature requires at least mirrord version 3.284.0.
{% endhint %}

Define your own modes under `modes`, then select one by name with `default_mode` or `--mode`, the same way you select a built-in mode. A custom mode sets how the service handles incoming traffic, its queues, and its DB branches.

```yaml
modes:
  shared-db:
    incoming: split
    db_branching: off
  qa:
    incoming: mirror
    queues: split
    db_branching: schema

services:
  checkout:
    default_mode: shared-db
    run:
      command: ["node", "app.js"]
```

* `incoming`: `split`, `replace`, or `mirror`, handled as in the built-in mode of the same name. Defaults to `split`.
* `queues`: with `split`, messages matching the session go only to your local service. With `mirror`, they go to both your local service and the deployed one. When not set, queues are mirrored with `incoming: mirror` and split otherwise. Ignored with `incoming: replace`.
* `db_branching`: `empty`, `schema`, or `all` branches every database defined on the workload with that copy mode. `inherit` uses each database's own `copy.mode`, and `off` runs the service against the source databases. When not set, the service gets the branches described in [DB Branching](#db-branching). Applies only to a service whose target is a single workload. On any other target it is ignored with a warning.

When a mode sets `queues` or `db_branching`, `mirrord up` fails before starting any service if the operator can't serve it, for example when no operator is installed or the workload defines no `dbBranches`.

To change the DB branching of a built-in mode for every service, add an entry with its name that sets only `db_branching`:

```yaml
modes:
  split:
    db_branching: off
```

An entry named `split`, `replace`, or `mirror` that sets anything else fails the run.

### Queue Splitting

`mirrord up` supports queue splitting automatically for every service in `split` and `mirror` mode. You don't need to add any special configuration.

Services in `replace` mode don't use queue splitting: the deployed workload is scaled down, so your local process consumes every message from its queues.

Before starting the session, set up queue splitting for the target and enable the relevant queue-splitting feature in the mirrord operator. Follow the [Queue Splitting guide](../sharing-the-cluster/queue-splitting.md) for the target's `MirrordSplitConfig` and broker-specific prerequisites.

Start the services with a session key, for example:

```sh
mirrord up --key checkout-debug
```

Messages intended for this session must contain `mirrord-session=checkout-debug`.
The marker is matched in broker-specific message metadata: Kafka headers, RabbitMQ headers, SQS message attributes, Google Cloud Pub/Sub attributes,
Azure Service Bus application properties, NATS JetStream headers, or Temporal headers. For Redis Pub/Sub and BullMQ, it is matched in the message payload.

Queue splitting is available in `mirrord up` for Kafka, Amazon SQS, RabbitMQ, Google Cloud Pub/Sub, Azure Service Bus, NATS JetStream, Redis Pub/Sub, Temporal, and BullMQ. Core NATS pub/sub is split only when a service's `config_patch` sets it in `feature.split_queues`, which then replaces the automatic splits.

{% hint style="info" %}
RabbitMQ splitting in `mirrord up` requires an operator that supports it. Against an older operator the session still runs, with RabbitMQ splitting disabled and a warning printed for the affected service.
{% endhint %}

{% hint style="info" %}
A service in `mirror` mode asks for `mirror` on every one of its Kafka queues. With the Java Kafka client ([`mirrord.client_implementation: java`](../sharing-the-cluster/queue-splitting/kafka.md#configure-the-operators-kafka-client), required for Kafka Streams) this needs mirrord operator `3.232.0` or later, and with Kafka Streams the deployed service can still get its copy of a message whose copy to your machine the broker rejected, and then processes it a second time when it is redelivered. See [`queue_mode`](../sharing-the-cluster/queue-splitting.md#setting-a-filter-for-a-mirrord-run) for the operator versions that fail or steal instead.
{% endhint %}

{% hint style="info" %}
Only messages containing the session key (`checkout-debug` in this case) are routed to your local session. All other messages continue to the deployed target.
{% endhint %}

### DB Branching

{% hint style="info" %}
This feature requires at least mirrord version 3.277.0.
{% endhint %}

Services in `split` and `mirror` mode get a branch of every database defined under `dbBranches` on their workload's `MirrordSplitConfig`. Services of one run that use the same database share one branch. To define the branches, see [Branches Defined on the Workload](../sharing-the-cluster/db-branching.md#branches-defined-on-the-workload).

When the operator can't branch, or the workload defines no branches, the service runs against the source databases. Services in `replace` mode get no branches. To change this, set [`db_branching`](#custom-modes) on a mode.

From mirrord CLI `3.295.0`, a service can run its own [migrations](../sharing-the-cluster/db-branching/migrations.md) on a branch instead of the entry's: set `services.<name>.migrations`, keyed by entry id. A service with `migrations` on a workload that defines no branches stops the run instead of running against the source databases. [Branches Defined on the Workload](../sharing-the-cluster/db-branching.md#branches-defined-on-the-workload) covers the field.

### Serverless targets

{% hint style="info" %}
This feature requires at least mirrord version 3.288.0.
{% endhint %}

A service can target a [workload outside Kubernetes](beyond-kubernetes/README.md), such as an Amazon ECS service, alongside services that target Kubernetes workloads. Set `target.path` to `serverless/` followed by the service name, and `target.namespace` to the environment it runs in:

```yaml
services:
  orders:
    target:
      path: serverless/orders
      namespace: staging
    run:
      command: ["node", "app.js"]

  user-auth-service:
    target:
      path: deployment/user-auth
    run:
      command: ["python", "-m", "http.server"]
```

For a serverless target, `target.namespace` is the environment the service is registered under in sessions-manager, not a Kubernetes namespace. When it's not set, `default` is used. Set up the workload and your deployment mode first, as described in [Beyond Kubernetes](beyond-kubernetes/README.md#setting-up).

Serverless targets work with these limitations:

* **`split` and `mirror` only.** A serverless target can't be copied, so a service in `replace` mode fails before any session starts, with an `incompatible mode and target` error that names the service.
* **No queue splitting or DB branching.** In `split` and `mirror` mode the service runs without either, and `mirrord up` prints a warning for it. A mode that asks for queue splitting or DB branching gets the same warning instead of an error, so one mode can still cover both serverless and Kubernetes services.
* **No `split_queues`, `kafka_branch`, `db_branches` or `copy_target` in `config_patch`.** A service whose `config_patch` sets any of them fails before any session starts, with an error naming the setting, for example `` `feature.db_branches` is not supported with serverless targets.``
* **Set the target explicitly.** `mirrord up init` and target inference only find Kubernetes workloads, so write the `serverless/` path into `mirrord-up.yaml` yourself.

All the [limitations of workloads outside Kubernetes](beyond-kubernetes/README.md#limitations) also apply.

#### Tasks selected by tags

{% hint style="info" %}
This feature requires the versions that [Required versions](beyond-kubernetes/README.md#required-versions) lists for AWS Batch.
{% endhint %}

AWS Batch runs each job as an ECS **task**, so this page and mirrord's messages call a matching job a task. A service whose serverless target sets `tag_filter` or `jq_filter` is **task-driven**: instead of one local process, `mirrord up` starts one for every task whose AWS Batch job tags match, including the tasks that start later.

```yaml
common:
  operator: true
services:
  reports:
    target:
      path: serverless/report-generator
      namespace: staging
      tag_filter:
        company_id: "^1234$"
    run:
      command: ["python"]
```

Each local process starts with its task's environment, and is stopped when its task ends. The task's arguments are appended to `run.command`. They are everything after the task's program, a script path included, so for a task that runs `python generate.py`, `run.command` is `["python"]`. [A local process for every matching job](beyond-kubernetes/aws-batch.md#a-local-process-for-every-matching-job) explains where the arguments come from. A local process that exits doesn't stop the run, and a run with only task-driven services lasts until you stop it.

With `replace_task: true` on the service, a matching task doesn't run its own code: the local process runs in its place, and the task ends with the local process's exit code. [Replacing jobs](beyond-kubernetes/aws-batch.md#replacing-jobs) says what the job definition needs, and lists the exit codes.

A task-driven service:

* needs the Operator, through `operator: true` in the up file or the [global configuration](../installing-mirrord/global-configuration.md), or through an [Operator login](../managing-mirrord/sso.md);
* needs `run.type: exec`;
* names a serverless service without a replica in its target, such as `serverless/report-generator`;
* runs `run.pre_command` once, before its first local process starts;
* can't be named by `mirrord up --debug`;
* is refused by `mirrord preview up` and `mirrord preview sync`.

Only filters in the service's own `target` make it task-driven. A filter set only through `config_patch` runs one session, which attaches as `mirrord exec` does ([Attaching to a job](beyond-kubernetes/aws-batch.md#attaching-to-a-job)). See [AWS Batch](beyond-kubernetes/aws-batch.md#selecting-jobs-by-their-tags) for how the filters match.

### Context

`mirrord up` allows you to specify which Kubernetes context to run services in. You can do this either with the `--context` flag, or by setting it in `context` in the config file.

The following config file sets the `kind` context for all services via `common` field, and overrides it to `minikube` for `user-auth-service`.

```yaml
common:
  context: kind
services:
  user-auth-service:
    context: minikube
    run:
      command: ["python", "-m", "http.server"]

  stage-user-dashboard-app:
    target:
      path: pod/nginx
    run:
      command: ["node", "app.js"]
```

To override the context for every service in a run, use `mirrord up --context minikube`.

While you are logged in to an Operator with `mirrord login --url`, contexts have no effect: see [Running mirrord up](sso-login.md#running-mirrord-up).

#### Context precedence

| common context | service context | `--context` | context used              |
|----------------|-----------------|-------------|---------------------------|
| any            | any             | set         | `--context`               |
| any            | set             | unset       | service context           |
| set            | unset           | unset       | common context            |
| unset          | unset           | unset       | default (current context) |

A `kube_context` in a service's `config_patch` takes precedence over all of these for that service.

### Config file (`mirrord-up.yaml`)

#### `common`

Common configuration options, applied to all defined services. Currently the following options are supported:
- [`accept_invalid_certificates`](https://metalbear.com/mirrord/docs/config/options#root-accept_invalid_certificates)
- [`operator`](https://metalbear.com/mirrord/docs/config/options#root-operator)
- [`telemetry`](https://metalbear.com/mirrord/docs/config/options#root-telemetry)
- [`context`](https://metalbear.com/mirrord/docs/config/options#root-kube_context)
- [`preview`](#preview), for `mirrord preview up`

All fields map directly to their `mirrord.json` counterparts.

#### `modes`

Custom modes keyed by name. See [Custom modes](#custom-modes).

#### `services`

A map from service ids to a `ServiceConfig`. Each entry in this map defines and configures a mirrord process that will be run as part of the session.

##### `services.*.target`

Specifies the target of the session. Has 2 fields: `path` and `namespace`, which map directly to their `mirrord.json` counterparts.

When `path` is omitted, `mirrord up` infers it from the service id (the key in the `services` map) by searching the cluster for a deployment, statefulset, rollout, or pod with that name. If a match is found, it's used automatically, otherwise `mirrord up` prompts you to pick a namespace and workload, and offers to save the choice back to `mirrord-up.yaml` so future runs skip the prompt. Without a terminal to prompt in, such as when an IDE runs it, `mirrord up` fails instead and names the service.

To run a service without a target (outgoing traffic only), set `target: none`.

For a [serverless target](#serverless-targets), `namespace` is the environment of the service in sessions-manager, `default` when not set. Serverless targets aren't inferred, so set `path` explicitly. A serverless target can also set `tag_filter` and `jq_filter`, which make the service [task-driven](#tasks-selected-by-tags).

Examples:

```yaml
# Specify both namespace and path
target:
  path: deployment/test-app
  namespace: test-namespace
```

```yaml
# Path only, will use default namespace
target:
  path: deployment/test-app
```

```yaml
# Path omitted: inferred from the service id, searching `test-namespace`
target:
  namespace: test-namespace
```

```yaml
# Targetless — outgoing traffic only
target: none
```

Omitting the `target` field entirely is equivalent to an empty mapping: the path is inferred from the service id in the default namespace.

##### `services.*.env`

Specifies the environment variable configuration for the given service. Maps directly (1:1) to [`feature.env`](https://metalbear.com/mirrord/docs/config/options#feature-env)

##### `services.*.default_mode`

Either `split` (the default), `replace`, `mirror`, or the name of a [custom mode](#custom-modes). See [Service modes](#service-modes) for what each one does and when to use it.

The `--mode` flag overrides this for every service being launched.

##### `services.*.http_filter`

Specifies the HTTP filtering configuration for the given service. Maps directly to [`feature.network.incoming.http_filter`](https://metalbear.com/mirrord/docs/config/options#feature-network-incoming)

Only applies in `split` and `mirror` modes. A service in `replace` mode receives all incoming traffic, so any filter set on it is ignored.

##### `services.*.ignore_ports`

List of ports that should be ignored in incoming traffic. Maps directly to [`feature.network.incoming.ignore_ports`](https://metalbear.com/mirrord/docs/config/options#feature-network-incoming)

##### `preview`

Settings of the service's Preview Environment, for `mirrord preview up`. The block exists under
`common`, for every service, and under a service, which takes precedence setting by setting.
`mirrord up` ignores it.

- `autoscale`: scale the preview's pods the way the target scales, by copying the target's
  `HorizontalPodAutoscaler`. Maps to
  [`feature.preview.autoscale`](https://metalbear.com/mirrord/docs/config/options#feature-preview-autoscale):
  `false` (the default) runs 1 pod, `true` copies the target's autoscaler from 1 pod up to its
  maximum, and `{ min: 4, max: 12 }` or `{ max: 12 }` copies it within these bounds.

```yaml
common:
  preview:
    autoscale: true                  # every service copies its target's autoscaler

services:
  apisvc:
    run:
      command: ["node", "app.js"]
    preview:
      autoscale: { min: 4, max: 12 } # apisvc overrides common
  worker:
    run:
      command: ["python", "worker.py"]
    preview:
      autoscale: false               # worker runs 1 pod
```

A service with `sync` runs 1 pod whatever `common` says, and `mirrord preview sync` says so;
its own `preview.autoscale` is an error. Requires operator 3.240.0 or later and CLI 3.292.0 or
later.

Under `common`, a service whose target has no autoscaler runs 1 pod, and `mirrord preview up`
says so. Under a service, such a target fails that service's preview. When a target autoscales
and its preview doesn't, `mirrord preview up` prints a hint naming the service and the setting.
See [Autoscaling Like the Target](../use-cases/preview-environments.md#autoscaling-like-the-target).

##### `services.*.migrations`

Replaces the [migrations](../sharing-the-cluster/db-branching/migrations.md) of the `dbBranches` entries on the workload's `MirrordSplitConfig`, keyed by entry id. Each value takes any `migrations` flavor the entry's database runs, and a relative `path` resolves against the directory that contains `mirrord-up.yaml`. Entries without a key keep their own `migrations`. When the workload has exactly one SQL entry, the value can be the migrations object itself, without the entry id. A ClickHouse entry gets them only when the workload has no other SQL entry. Requires mirrord CLI `3.295.0` or later.

```yaml
migrations:
  orders-pg:
    flavor: flyway
    path: ./migrations
```

A key that names no entry, a `path` that can't be uploaded, or `migrations` on a workload with no `dbBranches` stops the run before any service starts. See [Branches Defined on the Workload](../sharing-the-cluster/db-branching.md#branches-defined-on-the-workload) for the rest of the rules.

##### `services.*.config_patch`

Some mirrord configuration options are not available in the `mirrord-up.yaml` format. With `config_patch` you're able to expand what's supported and use
regular `mirrord.json` options for a specific service. Prefer using the dedicated `mirrord-up.yaml` fields whenever possible, the `config_patch` is
an escape hatch while other settings are being ported over to `mirrord up`.

```yaml
config_patch:
  feature:
    split_queues:
      "*":
        queue_type: SQS
        jq_filter: '.Body | fromjson | .headers["x-meow-id"] == "{{ key }}"'
```

##### `services.*.run`

Specifies the command that should be run with mirrord. Has the following fields:

- `command`: Array of strings containing the command to be run and its CLI arguments.
- `type`: can be either `exec` or `container`, defaults to `exec`. Specifies how mirrord should be run (i.e. with `mirrord exec` or `mirrord container`)
- `directory`: Working directory for `command`. Relative paths are resolved against the directory that contains `mirrord-up.yaml`, and the directory must exist. Only supported with `type: exec`. When not set, `command` runs in the directory `mirrord up` was started from.
- `pre_command`: Array of strings containing a command to run to completion before the service's mirrord session starts, such as a build step. It runs locally without mirrord, in the same directory as `command`. The session starts only if it exits successfully. If it fails, or can't be started, its output and error are shown, this service is not started, and the other services keep running.

Examples:

```yaml
run:
  type: container
  command: ["docker", "run", "my-app"]
```

```yaml
run:
  # `type` defaults to `exec`, no need to specify explicitly
  command: ["node", "app.js"]
```

```yaml
run:
  directory: services/api
  # Built locally without mirrord, before the session starts
  pre_command: ["npm", "run", "build"]
  command: ["node", "dist/app.js"]
```

##### `services.*.sync`

Syncs your local code into the service's preview with `mirrord preview sync`. See [Sync Your Local Code to a Preview Environment](../use-cases/preview-environments-code-sync.md) for how it works. `mirrord up` and `mirrord preview up` ignore it. Requires mirrord `3.286.0` or later. Has the following fields:

- `files`: The local directories to sync. Each entry has these fields:
  - `local`: The local directory. Relative paths are resolved against the directory that contains `mirrord-up.yaml`.
  - `remote`: The absolute path in the preview's container that the directory is synced to. A sync makes it match `local`, so it deletes the image's files there, except at ignored paths. It can't be `/`, and can't be under `/mirrord`, `/mirrord-state`, `/mirrord-code`, or `/mirrord-sync-tls`. It can't equal, contain, or be inside another `remote` or `prepare.persist` path.
  - `ignore`: More paths to leave out, written as lines of a `.gitignore` in `local`, such as `coverage/`. They take precedence over git's rules, so `!.env.preview` syncs a file that a `.gitignore` excludes.
- `prepare`: A command that prepares the synced code, such as an install of dependencies. Requires `run`. Has the following fields:
  - `command`: Array of strings containing the program and its arguments, such as `["npm", "ci"]`. It runs before the app first starts, and after each sync that changes a `triggered_by` file. The app restarts after it succeeds.
  - `directory`: The absolute working directory of `command` in the preview's container, such as `/app`. Defaults to the container's working directory.
  - `triggered_by`: Globs of the files whose changes run `command` again, such as `frontend/package-lock.json`. They're relative to the directory that contains `mirrord-up.yaml`, and each must start with the `local` of a `files` entry. Name specific files rather than a `**` glob over a large directory, because the pod reads every matching file after each sync.
  - `persist`: The absolute paths outside every `remote` that `command` writes to, such as `/usr/local/lib/python3.12/site-packages`. The preview keeps them on the code volume, so they survive a restart of the pod. List every such path, because the pod doesn't run `prepare` again after a restart when nothing changed.
- `run`: How the preview pod runs the app. Without it, the container runs its own command, such as nginx serving the synced files. Has the following fields:
  - `command`: Array of strings containing the program and its arguments, such as `["npm", "run", "dev"]`. It replaces the container's own command.
  - `directory`: The absolute working directory of `command` in the preview's container, such as `/app`. Defaults to the container's working directory.
  - `restart`: When the app restarts. `on_prepare` restarts it only after `prepare` runs, and `on_sync` restarts it after every sync. A successful `prepare` restarts it either way. Defaults to `on_prepare`.

```yaml
sync:
  files:
    - local: frontend
      remote: /app
      ignore: ["coverage/"]
  prepare:
    command: ["npm", "ci"]
    directory: /app
    triggered_by: ["frontend/package-lock.json"]
  run:
    command: ["npm", "run", "dev"]
    directory: /app
```

##### `services.*.replace_task`

Runs a local process in place of each task that a [task-driven](#tasks-selected-by-tags) service's filters match: the task doesn't run its own code. The task ends with the local process's exit code, or with `214` when the session is lost first, which includes stopping `mirrord up` ([Exit codes](beyond-kubernetes/aws-batch.md#exit-codes)). Only tasks that start while `mirrord up` runs, and that turn on [admission](beyond-kubernetes/aws-batch.md#allow-developers-to-replace-jobs), are replaced. Needs `target.tag_filter` or `target.jq_filter`. Defaults to `false`.

##### `services.*.skip`

Don't launch this service unless it's named on the `mirrord up` command line. `mirrord preview sync` also leaves it out. If the service has `sync`, an image passed with `--image` or `MIRRORD_<SERVICE>_IMAGE` previews it anyway. `mirrord preview up` ignores `skip`, because it previews exactly the services that have an image. Defaults to `false`.

##### `services.*.context`
The name of the Kubernetes context to run this service in. See [Context](#context) for precedence rules when used with `common.context`.

The `--context` argument overrides this for every service being launched.

### Templating

The `mirrord-up.yaml` configuration file is rendered with [Tera](https://keats.github.io/tera/docs/) (Jinja2-style syntax) before it is parsed. This lets you populate configuration values dynamically from the session key and from your shell environment.

#### Available variables

- `{{ key }}` — The session key (specified via `--key` flag or defaults to OS username)

#### Available functions

- `{{ get_env(name="VAR") }}` — The value of the environment variable `VAR` from the environment `mirrord up` was started in. Rendering fails if the variable isn't set, unless you pass a fallback: `{{ get_env(name="VAR", default="fallback") }}`.

#### Examples

Use the session key in environment variable overrides:

```yaml
services:
  my-service:
    target:
      path: deployment/my-app
    env:
      override:
        SESSION_ID: "{{ key }}"
        DEBUG_TAG: "debug-{{ key }}"
    run:
      command: ["node", "app.js"]
```

Use the session key in commands:

```yaml
services:
  logger:
    run:
      command: ["python", "logger.py", "--session", "{{ key }}"]
```

When you run `mirrord up --key my-session`, the above examples will render as:

- `SESSION_ID: "my-session"`
- `DEBUG_TAG: "debug-my-session"`
- Command: `["python", "logger.py", "--session", "my-session"]`

Pull values from the environment instead of hardcoding them per developer:

```yaml
services:
  my-service:
    target:
      namespace: "{{ get_env(name='DEV_NAMESPACE', default='default') }}"
    env:
      override:
        API_TOKEN: "{{ get_env(name='API_TOKEN') }}"
    run:
      command: ["node", "app.js"]
```

Here the namespace falls back to `default` when `DEV_NAMESPACE` isn't set, while a missing `API_TOKEN` fails the run with a templating error rather than starting the session with an empty value.

## CLI args

### `-f`, `--config-file`

Allows specifying a different config file, e.g. `mirrord up -f mirrord-up-custom.yaml`

### `-m`, `--mode`

Runs every service in the given mode, ignoring the `default_mode` set in the config file. Either `split`, `replace`, `mirror`, or the name of a [custom mode](#custom-modes). When omitted, each service uses its own `default_mode`.

### `--key`

Allows specifying a custom session key. When not supplied, the OS username is used.

### `--context`

Runs every service in the specified context, ignoring the `context` field(s) set in the config file. When omitted, each service uses the `context` in the config file. See [Context](#context) for precedence rules.

## `mirrord up init`

Interactive wizard that generates a skeleton `mirrord-up.yaml`, picking each service's target from your cluster. `-o` sets the file it offers to write (default: `./mirrord-up.yaml`).

```sh
mirrord up init [-o path/to/mirrord-up.yaml]
```

It asks the same questions as `mirrord wizard`, which `mirrord wizard --tui` runs too. See the [Onboarding Wizard](../getting-started/onboarding-wizard.md) for the questions.
