---
title: License Server
date: 2025-04-07T00:00:00.000Z
lastmod: 2025-04-07T00:00:00.000Z
draft: false
images: []
linktitle: License Server
menu:
  docs:
    teams: null
weight: 540
toc: true
tags:
  - enterprise
description: "Run your own mirrord license server to manage seats without the mirrord cloud, including in air-gapped clusters."
---

# License Server

The license server enables you to manage your organization’s seats without the mirrord cloud. It can aggregate license metrics from multiple operators (useful if you’re running mirrord across multiple clusters) and provides visibility into seat usage across your organization.

The license server also lets you run mirrord in [air-gapped clusters](air-gapped.md), because the operator gets its license from it.

## Architecture

The license server exposes an API that the operator uses to obtain a license, which the operator requires to run. It also allows the operator to keep track of active users, check and enforce seat counts, and store telemetry data.

Authentication between the operator and license server is done using a license key (chosen by the person setting up the license server) and is not to be confused with the license certificate file provided by MetalBear.

## Basic Setup

The license server is installable via Helm. First, add the MetalBear Helm repository:

```bash
helm repo add metalbear https://metalbear-co.github.io/charts
```

Next, save the following yaml as `values.yaml` on your machine.

```yaml
# ./values.yaml
createNamespace: true

service:
  type: ClusterIP

license:
  key: secret
  file:
    data:
      license.pem: |
        ----- ...
        MIRRORD-LICENSE
        ... -----
```

Fill in the license.key and license.pem fields according to the following guidelines:

* License key - Can be any string of your choosing. We recommend using random characters or a UUID.
* License file - Must be a valid operator license. This can also be a secret under the `license.pem` key.

You can customize the license server deployment further - all values.yaml configuration options can found [here](https://raw.githubusercontent.com/metalbear-co/charts/main/mirrord-license-server/values.yaml) (or, see [Using a Cluster Secret](license-server.md#using-a-cluster-secret) and [Using Google Secrets Manager](license-server.md#using-google-secrets-manager) below).

_NOTE: The license server needs to be accessible to any mirrord operators you want to track. To that end, the default value for `service.type` is `ClusterIP`, but can be changed to `NodePort` or `LoadBalancer`, according to your requirements._

Next, install the license server on your cluster:

```bash
helm install mirrord-operator-license-server metalbear/mirrord-operator-license-server -f ./values.yaml --wait
```

To make sure it's been installed successfully and is running:

```bash
kubectl get deployment -n mirrord mirrord-license-server
```

If your operator(s) are running in a different cluster, make sure the `mirrord-operator-license-server` service is exposed to them via ingress.

### Using a Cluster Secret

You can set the license key in a cluster secret within the operator's namespace (`mirrord` by default), and reference it in the license server helm chart via `license.keyRef`. For example, with the following `values.yaml`:

```yaml
# ./values.yaml
createNamespace: true

service:
  type: ClusterIP

license:
  keyRef: my-cluster-secret
  file:
    data:
      license.pem: |
        ----- ...
        MIRRORD-LICENSE
        ... -----
```

The secret itself, which must use the key `OPERATOR_LICENSE_KEY`, can be created like so:

```bash
kubectl create secret generic my-cluster-secret -n mirrord --from-literal OPERATOR_LICENSE_KEY=my-very-secret-string
```

### Using Google Secrets Manager

You can fetch the license file from GSM by providing the secret path and service account credentials as follows:

```yaml
# ./values.yaml
createNamespace: true

service:
  type: ClusterIP

license:
  ## To access the secret, the license server will use Application Default Credentials.
  ## The easiest way to provide credentials is by allowing the license server's
  ## Kubernetes ServiceAccount to impersonate a GCP service account.
  ## This is done with the `.sa.gcpSa` setting below.
  gsmRef: "projects/<PROJECT_ID>/secrets/<SECRET_NAME>/versions/<SECRET_VERSION>"
  key: "my-very-secret-string"

sa:
  name: mirrord-operator-license-server
  ## GCP service account to impersonate.
  gcpSa: <IAM_SA_NAME>@<IAM_SA_PROJECT_ID>.iam.gserviceaccount.com
```

### Connecting Operators to the License Server

First update your operator `values.yaml` file (see [Custom install with Helm](../getting-started/install-the-operator.md#custom-install-with-helm)):

```yaml
# ./values.yaml
license:
  key: secret
  licenseServer: http://<license-server-addr>
```

_NOTE: The server value must contain the protocol and the prefix for any ingress that the the license server can be behind._

If the Operator goes in the same namespace as the license server (`mirrord` by default), also set `createNamespace: false`. The license server release already created that namespace, and Helm can't adopt it into a second release.

Then run:

```bash
helm install mirrord-operator metalbear/mirrord-operator -f ./values.yaml --wait
```

Alternatively, reference a Kubernetes secret via `license.keyRef` instead of `license.key`:

```yaml
# ./values.yaml
license:
  keyRef: mirrord-operator-license
  licenseServer: http://<license-server-addr>
```

This only points the chart at a secret name, it doesn't require the secret to exist yet. Install the chart first (this also creates the `mirrord` namespace), then create the secret in it, with the same key you set on the License Server:

```bash
helm install mirrord-operator metalbear/mirrord-operator -f ./values.yaml

kubectl create secret generic mirrord-operator-license \
  --namespace mirrord \
  --from-literal=OPERATOR_LICENSE_KEY=<your license key>
```

The Operator pod will wait until the secret exists and start automatically once it's created, no restart needed. If you create the secret before installing instead, make sure the `mirrord` namespace already exists and is Helm-managed, otherwise `helm install` will fail to adopt it.

## Getting a Utilisation Report from the License Server

{% hint style="info" %}
This feature requires at least mirrord-operator-license-server Helm chart version **1.4.0**.
{% endhint %}

The license server has an endpoint that can be used to get a spreadsheet report with stats about mirrord usage. It has general metrics as well as specific per-user metrics. The reports include:

* **General stats** for the timeframe specified in query parameters
  * Number of licenses acquired
  * Number of unique machines used OR unique kubernetes users, depending on the type of license being used
* **Per-user stats**
  * Oldest and most recent activity date
  * Total mirrord session time and number
  * Average (mean) session duration and average (mean) number of daily sessions over the timeframe specified in query parameters

**Query params**

* `format` (required):
  * `"xlsx"`: produces an Excel spreadsheet with two tabs: general stats and per-user stats (_As curl will warn you, this produces binary data, and should be directed into a file rather that printed out raw_).
* `from` (optional): A date time, e.g. `"2025-08-20T00:00:00Z"`, to bound the beginning of the period for relevant stats.
* `to` (optional): A date time, e.g. `"2025-08-20T00:00:00Z"`, to bound the end of the period for relevant stats.
* `primary_key` (optional, v3.130.0+): The primary key used to aggregate the data in the report. Can be one of: `machine_id` (default), `username` (the kubernetes username) , `client_username` (the user machine's username), `client_hostname` (the user machine's hostname)

{% hint style="info" %}
If the query parameters `to` and `from` are not specified, the data will be for all time.
{% endhint %}

To get a report:

* Ensure that the license server is accessible - by default it is installed as a `ClusterIP` so either expose it outside the cluster or access it from inside the cluster (for example, you can use `mirrord exec -- curl`).

* Run `curl` by referencing the license server service by its domain name and ensuring that you use the correct API license key, for example with the service name `mirrord-operator-license-server` in the namespace `mirrord` with cluster domain `cluster.local`:

```bash
mirrord exec -- curl "mirrord-operator-license-server.mirrord.svc.cluster.local/api/v1/reports/usage?format=xlsx" --header 'x-license-key: <operator API license key>' --output report.xlsx
```

## Getting Operator Failure Reports from the License Server

{% hint style="info" %}
This feature requires at least mirrord-operator-license-server Helm chart version **1.56.0**.
{% endhint %}

The license server has an endpoint that can be used to retrieve reports about errors collected from mirrord oeperator. These reports help administrators investigate issues affecting mirrord usage in their cluster.

Currently, these reports include operator system errors such as agent spawn failures.

The reports include:

* **Failure events** for the timeframe specified in query parameters
  * Timestamp of the failure event
  * Error message
  * Operator version
  * License hash
  * Instance ID

**Query params**

* `from` (optional): A date time, e.g. `"2025-08-20T00:00:00Z"`, to bound the beginning of the period for relevant failures.
* `to` (optional): A date time, e.g. `"2025-08-20T00:00:00Z"`, to bound the end of the period for relevant failures.

{% hint style="info" %}
If the query parameters `to` and `from` are not specified, the data will be for all available retained history.
{% endhint %}

**Retention**

Failure events are retained for a limited time.

* By default, operator error logs are kept for **30 days**

This can be configured via the Helm chart:

```yaml
server:
  retention:
    operatorErrors: 30
````

Expired error events are removed automatically by the license server based on the configured retention period.

To get a report:

* Ensure that the license server is accessible - by default it is installed as a `ClusterIP` so either expose it outside the cluster or access it from inside the cluster (for example, you can use `mirrord exec -- curl`).

* Run `curl` by referencing the license server service by its domain name and ensuring that you use the correct API license key, for example with the service name `mirrord-operator-license-server` in the namespace `mirrord` with cluster domain `cluster.local`:

```bash
mirrord exec -- curl "mirrord-operator-license-server.mirrord.svc.cluster.local/api/v1/reports/errors?from=2026-03-01T00:00:00Z&to=2026-03-02T00:00:00Z" --header 'x-license-key: <operator API license key>'
```

```json
{
  "entries": [
    {
      "timestamp": "2026-03-19T18:43:17Z",
      "error": "failed to spawn agent: ...",
      "operator_version": "3.130.0",
      "license_hash": "abc123...",
      "instance_id": "instance-1"
    }
  ]
}
```

## Getting the Audit Log from the License Server

{% hint style="info" %}
This feature requires an Enterprise license, at least mirrord-operator-license-server Helm chart version **3.248.0**, and at least mirrord-operator Helm chart version **3.248.0**. The machine ID is recorded for mirrord CLI **3.300.0** and later.
{% endhint %}

Operators connected to the license server record what each user does in the cluster. Each cluster's Operator records its own actions. The license server has an endpoint that returns this audit log. It answers `403 Forbidden` when the license server's license is not on the Enterprise plan.

The audit log records these actions:

* `session_start`, `session_stop`: a mirrord session started or ended
* `target_copied`: a session copied its target
* `port_stolen`, `port_mirrored`, `port_released`: a session started or stopped stealing or mirroring a port. Preview environments have no port entries
* `queue_split_start`, `queue_split_stop`: a queue split started or ended
* `db_branch_create`, `db_branch_expire`, `db_branch_fail`: a database branch was created, expired, or failed. Kafka branches have `db_branch_create` and `db_branch_fail` only
* `preview_create`, `preview_destroy`, `preview_fail`: a preview environment was created, destroyed, or failed
* `policy_denial`: a mirrord policy blocked something a user asked for. A session's denials of opening the same file, or of connecting to the same outgoing address, have one entry, and then at most one every five minutes, which counts the denials in between
* `conflict_detected`: a session tried to steal a port another session holds, or lost a port it held to another session, of the same user or another

Each entry has:

* `timestamp`
* `action`
* `kubernetes_username`, `client_username` (the user's account on their machine), and `user_id` (the hash mirrord identifies the user by in usage reports)
* `machine_id`: the ID the mirrord CLI keeps for the user's machine
* `key`: the session key, when the session has one
* `target` and `namespace`
* `session`: the session ID, the preview environment's key, the session or preview environment that a queue split belongs to, or, for a database branch whose creator the Operator didn't record with a session key, one of the sessions registered with it at the time, if any, not necessarily the one that created it. A database branch whose creator was recorded with a session key has no `session`: its `key` links it to the creator's sessions. A queue message routed through a copy target's split names the session connected to the copy target, which can be a later session than the one that created it, and no session while several are connected
* `cluster_id`: the cluster whose Operator recorded the entry
* `details`: what else the action has, such as the `port`, the preview environment's `image`, the `reason` for a failure or a policy denial, the `resource` the action is about (a database branch, a queue split, or a copied target's pod), or, for `conflict_detected`, the `conflicting_session` holding the port or taking it over. A queue split's or a database branch's `kinds` name its brokers or its database the way the Operator's resources do: a broker as a split session's `spec.queues[].kind` does (`sqs`, `kafka`, `rmq`, `googlePubSub`, `azureServiceBus`, `redisPubSub`, `temporal`, `bullMq`, `nats`, `natsPubSub`), and a database by the prefix of its `BranchDatabase` options field (`postgres`, `mysql`, `mariadb`, `dynamodb`, `mongodb`, `mssql`, `redis`, `spanner`, `clickhouse`, `cockroachdb`, `s3`, `turbopuffer`, `generic`). A policy denial of opening a file has its `path`, and one of an outgoing connection its `destination` (`tcp://<address>` or `udp://<address>`), with `repeats`, the denials of that path or destination since its previous entry. `session_stop` and `preview_destroy` also have the counts that **Counts** below describes.

The Operator authenticates `kubernetes_username` and derives `user_id` from the user's credentials, but `client_username` and `machine_id` are what the mirrord CLI says about the user's machine, which the Operator can't verify.

Not every entry names everything:

* A preview environment's entries name the user who created it by Kubernetes username, client username, user ID and machine ID, with its key. The client username, user ID and machine ID are recorded only for a preview environment that mirrord CLI **3.295.0** or later created through Operator **3.248.0** or later, since those CLIs create it through the Operator; the machine ID needs CLI **3.300.0** or later. A preview environment created by an older CLI names the user by Kubernetes username only, and so does one created directly through the Kubernetes API, unless its writer may create `mirrordclustersessions` cluster-wide, such as a cluster admin or a multi-cluster primary: only their owner as written is kept, and anyone else's preview environment names the Kubernetes username of whoever last created it or edited its spec.
* A database branch's entries name the target and namespace. A branch that mirrord CLI **3.300.0** or later created through Operator **3.248.0** or later has its creator recorded in its `spec.owner`, and its entries name that user, with the session key. An older CLI logged in through [SSO](sso.md) also creates its branches through the Operator, but without the session key: their entries name the creator, with no key, and one of the sessions registered with the branch at the time, not necessarily the one that created it. A branch created by an older CLI with a kubeconfig, created directly, or created by the Operator itself for a preview environment or a queue split, names instead only such a session, with its Kubernetes username, client username and user ID. The Operator keeps an owner written into a branch's `spec.owner` directly through the Kubernetes API only when the writer may create `mirrordclustersessions` cluster-wide, such as a cluster admin or a multi-cluster primary; it refuses anyone else's, so their branches have no owner. The Operator enforces both only while its admission webhooks for them are registered: with preview environments, or database branching, turned on in its Helm chart, and once it has started and registered them. A preview environment or branch written while the webhook isn't registered, such as before the first Operator **3.248.0** or later starts, while it can't register the webhook, or with the feature off, keeps whatever owner it names. Such a branch usually has no session registered when it is created, fails, expires or is denied, so those entries usually name only the target and namespace. A Kafka branch's entries name the user of the queue split that created it.

**Counts**

The `details` of `session_stop` and `preview_destroy` entries have:

* `messages`: the number of `http_requests`, `tcp_connections` (new TCP connections) and `queue_messages` routed to the session
* `path_denials` and `destination_denials`: the denials of each path and destination that no entry counted yet, with `other_path_denials` and `other_destination_denials` for the paths and destinations past the 64 of each that a session counts apart

`preview_destroy` also has `requests_handled`, the HTTP requests and new TCP connections, stolen or mirrored, that the preview environment received over its life, up to its end, not those of the other preview environments that share its key, and `0` when it received none.

An Operator with a destination for its audit log, a License Server or, with an operator API key and without `cloud.anonymizeData`, MetalBear's cloud, stores that count in the `PreviewSession` at most every 30 seconds while the preview environment runs, when the preview environment's task ends, such as when it pauses or fails, and once more when the Operator shuts down gracefully, so the count survives an Operator restart, with these exceptions:

* A graceful restart loses what the preview environment receives in the Operator's last seconds, or, when the Operator's shutdown runs out of time before that last store finishes, what it received since the last store, as a crash does.
* A crash of the Operator loses what it had not stored yet: normally the last 30 seconds at most, more if those writes were failing.

A preview environment spread over several clusters of a multi-cluster setup is counted by the default cluster, which counts only its own traffic, not that of the preview environment's copies on the other clusters.

**Messages**

The Operator can also record every message it routes to a session: each stolen or mirrored HTTP request, each new TCP connection, and each queue message. Kafka messages are recorded only for the default `librdkafka` client: with the Java client ([`mirrord.client_implementation: java`](../sharing-the-cluster/queue-splitting/kafka.md#configure-the-operators-kafka-client)), the Operator's Kafka sidecar routes the messages and doesn't report each one to the Operator. Turn it on in the Operator Helm chart, since it records a lot of data:

```yaml
operator:
  auditMessages: true
```

Whether it is on or off, the `messages` of each `session_stop` and `preview_destroy` entry count what was routed to the session. Kafka messages routed by the Java client's sidecar are not counted.

The Operator keeps these counts in memory, in the replica that leads. A session that outlives a change of leader, such as an Operator restart or upgrade, has the counts of what was routed to it after the change, unless a message was routed while the audit log was off under the new leader: then its counts are dropped. The Operator also drops the counts of a session that nothing was recorded for in 12 hours, once something was: a message routed to it, or a policy denial in it. Past 10,000 sessions, it drops those of the session that went longest with nothing recorded for it, or since it started. It drops the counts of every session it was counting when a message is routed while the audit log is off under the license, and the counts of the sessions connected to a copy target while several are, since it can't tell which of them a queue message reached. A session whose counts were dropped has no `messages` on its last entry, rather than counts that miss some.

**Query params**

* `from` (optional): A date time, e.g. `"2025-08-20T00:00:00Z"`, to bound the beginning of the period.
* `to` (optional): A date time, e.g. `"2025-08-20T00:00:00Z"`, to bound the end of the period. `from` is inclusive and `to` is exclusive, so consecutive periods never return the same entry twice. A license server on SQLite stores timestamps to the second, so a bound within a second returns the entries of that whole second: a period whose bounds are whole seconds returns the same entries on SQLite and on PostgreSQL.
* `user` (optional): A Kubernetes username, a username on the user's machine, or a user ID.
* `machine_id` (optional)
* `key` (optional)
* `target` (optional): The target as the entries show it, e.g. `"deployment/api"`.
* `namespace` (optional)
* `session` (optional)
* `action` (optional): One of the actions above. For messages, one of `http_request`, `tcp_connection`, or `queue_message`.
* `limit` (optional): The most entries to return, newest first. Defaults to 1000, at most 10000.

**Retention**

* By default, audit events and messages are kept for **90 days**.

This can be configured via the Helm chart. Messages are kept as long as audit events, unless you set `auditMessages`:

```yaml
server:
  retention:
    auditEvents: 90
    auditMessages: 30
```

To get the audit log:

* Ensure that the license server is accessible - by default it is installed as a `ClusterIP` so either expose it outside the cluster or access it from inside the cluster (for example, you can use `mirrord exec -- curl`).

* Run `curl` by referencing the license server service by its domain name and ensuring that you use the correct API license key, for example with the service name `mirrord-operator-license-server` in the namespace `mirrord` with cluster domain `cluster.local`:

```bash
mirrord exec -- curl "mirrord-operator-license-server.mirrord.svc.cluster.local/api/v1/reports/audit?from=2026-03-01T00:00:00Z&user=alice@example.com" --header 'x-license-key: <operator API license key>'
```

```json
{
  "entries": [
    {
      "timestamp": "2026-03-19T18:43:17Z",
      "action": "port_stolen",
      "kubernetes_username": "alice@example.com",
      "client_username": "alice",
      "user_id": "c2b3...",
      "machine_id": "6f1d0c52-...",
      "key": "alice-feature",
      "target": "deployment/api",
      "namespace": "default",
      "session": "8C2F0E1A9B3D4E5F",
      "cluster_id": "1c7e...",
      "details": {
        "port": 8080
      }
    }
  ]
}
```

To get the messages, use `/api/v1/reports/audit/messages` with the same query params. Each message has the identity fields above, its `kind` (`http_request`, `tcp_connection`, or `queue_message`), its `mode` (`steal` or `mirror`), and the `port`, the HTTP `method` and `path`, or the `queue` it came from.

## Getting an OpenAPI Description of the License Server API

{% hint style="info" %}
This feature requires at least mirrord-operator-license-server Helm chart version **3.233.0**.
{% endhint %}

The license server has an endpoint that returns an OpenAPI 3.1 description of its HTTP API, for use with Swagger UI and other OpenAPI tools. Use it to browse the API or to generate a client for an integration.

The description covers the report endpoints (usage, usage trends, operator errors, topology, and the audit log) and the adoption and deployment endpoints.

The endpoints in the description require the `x-license-key` header. The description itself is returned without it.

To get the description:

* Ensure that the license server is accessible - by default it is installed as a `ClusterIP` so either expose it outside the cluster or access it from inside the cluster (for example, you can use `mirrord exec -- curl`).

* Run `curl` by referencing the license server service by its domain name, for example with the service name `mirrord-operator-license-server` in the namespace `mirrord` with cluster domain `cluster.local`:

```bash
mirrord exec -- curl "mirrord-operator-license-server.mirrord.svc.cluster.local/api/v1/openapi.json" --output openapi.json
```

{% hint style="info" %}
The description is served on the license server's API port, not on the dashboard port. With the default Helm values, the API port is port `80` of the `mirrord-operator-license-server` service (container port `8080`), and the dashboard port is `8050`.
{% endhint %}

To browse the description in Swagger UI:

```bash
docker run --rm -p 8080:8080 -e SWAGGER_JSON=/openapi.json -v "$PWD/openapi.json:/openapi.json" swaggerapi/swagger-ui
```

Then open <http://localhost:8080/> in your browser.

{% hint style="info" %}
This Swagger UI is for browsing the API only. Its **Try it out** button does not work, because the requests it sends from your browser do not reach the license server inside the cluster. To call the API, use `curl` with the `x-license-key` header, as shown in the report examples above.
{% endhint %}
