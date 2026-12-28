---
title: Azure Service Bus
tags:
  - team
  - enterprise
---

This page covers queue splitting for [Azure Service Bus](https://azure.microsoft.com/en-us/products/service-bus). For the general concepts and the message filter reference shared by all queue services, see the [Queue Splitting overview](../queue-splitting.md).

For a walkthrough with a sample app, see the [tutorial](https://metalbear.com/mirrord/docs/guides/queue-guides/how-to-test-azure-service-bus-consumers).

{% hint style="info" %}
Queue splitting for Azure Service Bus requires mirrord operator `3.170.0` or later and mirrord CLI `3.221.0` or later.
{% endhint %}

## How It Works

Azure Service Bus supports two messaging models - **Queues** (point-to-point) and **Topics/Subscriptions** (pub/sub). Queue splitting works with both, but each uses a different routing mechanism.

**Queue model** When the first mirrord splitting session starts, two temporary queues are created (one for the target deployed in the cluster, one for the user's local application), and the mirrord operator routes messages according to the [user's filter](azure-service-bus.md#setting-a-filter). Routing is based on the AMQP application properties set on each message. If a second user then starts a session on the same queue, a third temporary queue is created for their local application, and the operator includes the new queue and filter in the routing logic.

**Topic/Subscription model** Here the operator splits the topic using native Service Bus subscription rules, without creating a temporary topic and without restarting the deployed application (so it works with frameworks like MassTransit that choose their own topic names). The operator adds a temporary subscription on the original topic to capture incoming messages, reads them, evaluates the [user's filter](azure-service-bus.md#setting-a-filter), and re-publishes each message to the same topic with a routing marker. Native subscription rules then deliver each copy to the right place: messages matching a user's filter go to a temporary per-session subscription that their local application reads, while everything else goes to the deployed application's own subscription, which keeps its name. While the split runs, that subscription's rules are replaced with one rule that keeps only those copies, so its own filters don't apply and their actions don't run. When the split ends, the operator puts the subscription's rules back, filters and actions as they were (mirrord operator `3.245.0` or later; earlier operators replaced its `$Default` rule with an accept-all one instead). From mirrord operator `3.245.0`, the rules a split saves can take at most 64 KiB, summed over the subscriptions it splits with one config (about a hundred SQL rules with short filters). A session whose split would save more fails at start, before the operator changes anything on the topic, with ``the rules of subscription `<subscription>` on topic `<topic>` bring the rules this split saves to <bytes> bytes, more than the <limit> bytes a split saves to put them back when it ends. Remove rules from the subscription, or split fewer subscriptions with one config``. When re-publishing, the operator preserves the message body, application properties, and the standard system fields (message id, correlation id, subject, content type, session id, and so on). Each additional user who starts a session on the same topic gets their own per-session subscription and filter.

The re-published copies carry the `mirrord_route` application property, which the original messages don't. From mirrord operator `3.245.0`, the operator keeps the topic's other subscriptions from getting them, see [Other subscriptions on the topic](azure-service-bus.md#other-subscriptions-on-the-topic). An operator before `3.245.0` that split a topic replaced the deployed application subscription's `$Default` rule with an accept-all one, which lets every message past its other rules: check the rules of subscriptions that were split before you upgraded.

{% hint style="warning" %}
A topic with duplicate detection can't be split: the re-published copies keep the original message id, so the topic would drop every one of them as a duplicate. From mirrord operator `3.241.0`, a session that splits such a topic fails at start, before the operator changes anything on the topic, with ``topic `<topic>` detects duplicate messages, so its split would drop every copy the operator sends back to it, and it can't be split``.
{% endhint %}

In both models, if the filters defined by two users both match some message, one of the users will receive the message at random.

From mirrord operator `3.241.0`, the temporary queues and per-session subscriptions require sessions when the queue or subscription they stand in for does; their other settings are Service Bus's defaults. The operator's own temporary subscription that captures incoming messages in the Topic/Subscription model never requires sessions. So queues and subscriptions that require sessions can be split: messages keep their session id, and the messages of each session keep their order within each reader. The operator routes each message on its own, so a session whose messages match different filters is spread over several readers; a filter on a property that stays the same within a session, or on `session_id` in a `jq_filter` (mirrord operator `3.241.0` or later), keeps each session with one reader. In the queue model, the operator forwards up to 8 sessions of a queue at once; see [Per-queue options](azure-service-bus.md#per-queue-options).

{% hint style="info" %}
Session state is not copied: the temporary queues and subscriptions start without it.
{% endhint %}

{% hint style="warning" %}
End the splits of queues and subscriptions that require sessions before you downgrade the operator below `3.241.0`: an older operator can delete such a split's temporary queue with the messages still unread in it.
{% endhint %}

The diagram below shows the two-pass routing used by the Topic/Subscription model: the operator first reads raw messages from a temporary ingest subscription, stamps a routing marker, and re-publishes each copy to the same topic, where native subscription rules deliver it to the matching session subscription or to the deployed application.

![Azure Service Bus topic splitting flow](../../.gitbook/assets/azure-service-bus-splitting.svg)

### Other subscriptions on the topic

From mirrord operator `3.245.0`, a topic split keeps the copies it re-publishes away from the topic's other subscriptions. This is useful when other services read the same topic: they keep getting each message once while someone splits it, with nothing to set up.

Before the split publishes its first copy, the operator adds `AND mirrord_route IS NULL` to each rule it can narrow on the topic's other subscriptions. The original messages don't carry that property, so they still match; the copies do, so they don't.

When the split ends, the operator puts each rule it narrowed back, with its name and action unchanged: as it found it, or as the rule's owner last wrote it while the split ran. A rule its owner changed after the operator narrowed it keeps the owner's change. The operator saves the rules in a `MirrordClusterExternalResource` first, so they come back after an operator restart too.

{% hint style="warning" %}
One case keeps a rule narrowed: two splits share the topic, the rule's owner rewrites it, and the split that narrows the new version ends before the other split's next check. The other split then saves the narrowed form, so the rule stays narrowed after it ends. Set the rule back by hand.
{% endhint %}

#### How each rule changes

Service Bus has two kinds of filter:

* A **SQL filter** is a written condition, such as `region = 'EU' OR priority > 5`.
* A **correlation filter** is an exact-match rule. It lists properties and the value each must have, such as the subject `order-created`, with no condition text.

A rule can also hold a true filter, which keeps every message, or a false filter, which keeps none.

Only a SQL filter can say "and the message has no `mirrord_route`". So the operator adds that to a SQL filter, and rewrites a correlation filter as the SQL filter that keeps the same messages, plus that condition.

| Your rule | Kind | While the split runs |
| --- | --- | --- |
| accept-all, such as the default `$Default` rule | true filter | `mirrord_route IS NULL` |
| `region = 'EU' OR priority > 5` | SQL filter | `(region = 'EU' OR priority > 5) AND mirrord_route IS NULL` |
| `retries = 3` | SQL filter | `(retries = 3) AND mirrord_route IS NULL`: any SQL filter, numbers included |
| subject `order-created` | correlation filter | `(sys.Label = 'order-created') AND mirrord_route IS NULL` |
| `tenant` is `"eu-1"` (text) and `isTest` is `true` | correlation filter | `(user.[tenant] = 'eu-1' AND user.[isTest] = TRUE) AND mirrord_route IS NULL` |
| `createdOn` is `2026-01-01T12:30:00Z` (a date) | correlation filter | `(user.[createdOn] = @p0) AND mirrord_route IS NULL`, with the date in the SQL filter parameter `@p0` |
| `mirrord_route IS NULL`, already leaving out the copies | SQL filter | left as it is, also after the split |
| a rule that keeps no message | false filter | left as it is: it keeps no message, copies included |

{% hint style="info" %}
The operator keeps the found filter in parentheses. Without them, a filter with an OR would still let some copies through, because AND binds before OR. This rule keeps every copy from the EU:

```sql
region = 'EU' OR priority > 5 AND mirrord_route IS NULL
```
{% endhint %}

#### Rules the operator leaves as they are

The operator changes a rule only when the new rule keeps the same original messages. When it can't, it leaves the rule as it is, and that subscription gets the split's copies too. The status of the split names each such subscription and the reason, once the operator has listed the topic's subscriptions and saved their rules. See [Another subscription on a split topic gets the copies](azure-service-bus.md#another-subscription-on-a-split-topic-gets-the-copies).

| Rule | Example | Why it stays | To leave the copies out |
| --- | --- | --- | --- |
| Correlation filter on a number | `retries` is `3` | a SQL filter would also take `3.0`, see below | replace it with a SQL rule ending in `AND mirrord_route IS NULL`, if the subscription may take the other number types too |
| Correlation filter on a GUID | `customerId` is `3f2504e0-...` | a SQL filter would also take the same GUID sent as a string | the same, if the subscription may take the string form too |
| Correlation filter on a property with no value (nil), or whose name holds `]` | `note` has no value | a SQL filter can't compare it the same way | the same |
| A rule whose narrowed filter would be over 1,024 characters | a long SQL filter | the Service Bus limit for one SQL filter | shorten the rule |
| A correlation filter on a topic close to 2,000 SQL filters | any correlation filter | the narrowed rule is a SQL filter, and Service Bus allows 2,000 per topic | remove SQL rules the topic no longer uses |
| Every rule of a subscription whose rules take over 64 KiB | many long rules | more than the operator saves to put them back | remove rules the subscription no longer uses |
| Every rule of a subscription whose rules the operator could not read | a read the namespace refused | it can't tell what to narrow | check the operator logs for the error, and the operator's access to the Service Bus namespace |
| A rule with a filter type the operator doesn't know | a filter type newer than the operator | the operator can't read it | replace it with a SQL rule ending in `AND mirrord_route IS NULL` |
| The rules of another split's deployed application subscription | `mirrord_route = 'mirrord-ingest-...'` | they belong to that split, which keeps them | nothing: that split handles them |

#### Why numbers and GUIDs stay as they are

A correlation filter compares the value and its type, so the whole number `3` and the decimal `3.0` are different to it. A SQL filter compares only the value, so it takes both:

| Correlation filter | Its SQL version | A message with `retries` = `3.0` |
| --- | --- | --- |
| `retries` is `3` | `user.[retries] = 3` | the correlation filter refuses it, the SQL version takes it |

Service Bus SQL has no way to ask what type a value is, so no SQL filter keeps exactly a number rule's messages. Writing the number as a typed parameter doesn't help: `@p0` holding the decimal `100000.0` also takes the whole number `100000`. A GUID in `@p0` also takes the same GUID sent as a string. We checked each case on Service Bus. For strings, `true`/`false` and dates, the SQL version takes the same messages as the correlation filter, so those are rewritten.

A rewritten number rule would start sending that service messages it never got before, which is worse than the split's copies.

#### When copies still get through

* An application that writes its subscription's rules again while the split runs, often when it starts, gets the copies until the operator's next check, a minute by default. The operator then narrows the new rules, and puts back the application's version when the split ends. A check can come later than that, see [Settings](#settings).
* A subscription created while the split runs gets the copies until the next session joins the split and its narrowing gets a turn, or until the operator restarts.
* Two deployed applications can split the same topic. When one split ends, its subscription gets the other split's copies: until the other split's next check if it started first, else until its next session joins, which can both come later (see [Settings](#settings)).

#### Settings

| Helm value | Default | What it does |
| --- | --- | --- |
| `operator.azureServiceBus.filterOtherSubscriptions` | `true` | `false` leaves the other subscriptions as they are, so they get the split's copies too |
| `operator.azureServiceBus.filterCheckIntervalSeconds` | `60` | how often, from 10 to 3600 seconds, the operator reads the narrowed rules again |

Service Bus gives no notice when a rule changes, so a rewritten rule lets copies through until the next check. A rewritten rule set too large for the operator's 64 KiB cleanup record isn't narrowed again. Each check reads each narrowed subscription once, with one more request per 100 rules.

From mirrord operator `3.248.0`, a check can come later than the interval. The checks of all splits on one Service Bus namespace take turns: each operator checks at most 16 subscriptions of a namespace at a time. The narrowing of a subscription created during a split and the putting back of rules when a split ends take the same turns. The narrowing a split does when it starts takes no turn, so a split start doesn't wait behind these checks.

When Service Bus answers a management request with `429` or `503`, the operator holds these requests to that namespace for the wait the answer asks for. That wait is at most 10 seconds, and 10 seconds when the answer names none. The requests that waited then go one at a time, and so do the ones that come meanwhile, until none is left waiting or 16 answers in a row were not busy. It logs `Service Bus answered a management request as busy` once per such wait. When a split ends and the namespace is busy, the operator puts the rules of the app's subscription and of the narrowed subscriptions back 30 seconds later instead of waiting, so a split that starts on the same topic meanwhile keeps its rules. With many narrowed subscriptions, or on a busy namespace, a rewritten rule can let copies through for longer than `filterCheckIntervalSeconds`.

#### Leaving the copies out by hand

With `filterOtherSubscriptions` set to `false`, or with an operator before `3.245.0`, change each subscription's rules by hand:

| Rule | Change it to |
| --- | --- |
| accept-all `$Default` | a SQL rule `mirrord_route IS NULL` |
| SQL filter `<filter>` | `(<filter>) AND mirrord_route IS NULL`, with the parentheses |
| correlation filter | a SQL rule with its conditions and `AND mirrord_route IS NULL` |

{% hint style="warning" %}
Downgrade the operator below `3.245.0` only when no topic split runs. An earlier operator doesn't put back the rules this one narrowed, so they stay narrowed until you set them back by hand. An earlier operator that takes over a running topic split, as during a rolling update, sends the deployed application no messages until the split ends.
{% endhint %}

## Enabling Azure Service Bus Splitting in Your Cluster

{% stepper %}
{% step %}
#### Enable Azure Service Bus splitting in the Helm chart

Enable the `operator.azureServiceBusSplitting` setting in the [mirrord-operator Helm chart](https://github.com/metalbear-co/charts/blob/main/mirrord-operator/values.yaml).
{% endstep %}

{% step %}
#### Authenticate the mirrord operator

The mirrord operator needs to connect to your Azure Service Bus namespace to consume and re-route messages. You have three options for authentication:

#### Option A: Workload Identity / Managed Identity (recommended for AKS)

If your AKS cluster has Workload Identity enabled, the operator can authenticate automatically without storing any keys. Assign the **Azure Service Bus Data Owner** role (or a custom role with Send, Listen, and Manage rights) to the operator's managed identity on the Service Bus namespace.

#### Option B: Connection string (SAS key)

The simplest approach for quick setup. Obtain a connection string from your Service Bus namespace in the Azure portal. The key needs **Manage**, **Send**, and **Listen** claims on the namespace.

#### Option C: Service Principal with client secret

Register an Entra ID (formerly Azure AD) application, create a client secret, and assign it the **Azure Service Bus Data Owner** role on the Service Bus namespace. You'll provide the `tenant_id`, `client_id`, and `client_secret` as properties.
{% endstep %}

{% step %}
#### Create a MirrordPropertyList

As part of operator installation with `operator.azureServiceBusSplitting` enabled, the `MirrordPropertyList` custom resource type is available in your cluster. Create one with your Service Bus connection details, in the target workload's namespace or in the operator's namespace to share it across namespaces - see [Sharing Property Lists Across Namespaces](../queue-splitting.md#sharing-property-lists-across-namespaces).

{% tabs %}
{% tab title="Workload Identity / Managed Identity" %}
Only the fully qualified namespace is needed. The operator uses `DefaultAzureCredential` which automatically picks up Workload Identity, Managed Identity, or other environment-based Azure credentials:

```yaml
apiVersion: mirrord.metalbear.co/v1
kind: MirrordPropertyList
metadata:
  name: servicebus-config
  namespace: meme
spec:
  properties:
    - name: fully_qualified_namespace
      value: myns.servicebus.windows.net
```
{% endtab %}

{% tab title="Connection String (SAS)" %}
Store your connection string in a Kubernetes Secret and reference it:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: servicebus-credentials
  namespace: meme
type: Opaque
stringData:
  connection-string: "Endpoint=sb://myns.servicebus.windows.net/;SharedAccessKeyName=RootManageSharedAccessKey;SharedAccessKey=<your-key>"

---
apiVersion: mirrord.metalbear.co/v1
kind: MirrordPropertyList
metadata:
  name: servicebus-config
  namespace: meme
spec:
  properties:
    - name: connection_string
      valueFrom:
        secretKeyRef:
          name: servicebus-credentials
          key: connection-string
```
{% endtab %}

{% tab title="Service Principal" %}
Store the client secret in a Kubernetes Secret and provide all four properties:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: servicebus-sp-credentials
  namespace: meme
type: Opaque
stringData:
  client-secret: "<your-client-secret>"

---
apiVersion: mirrord.metalbear.co/v1
kind: MirrordPropertyList
metadata:
  name: servicebus-config
  namespace: meme
spec:
  properties:
    - name: fully_qualified_namespace
      value: myns.servicebus.windows.net
    - name: tenant_id
      value: "<your-tenant-id>"
    - name: client_id
      value: "<your-client-id>"
    - name: client_secret
      valueFrom:
        secretKeyRef:
          name: servicebus-sp-credentials
          key: client-secret
```
{% endtab %}
{% endtabs %}

#### Property Reference

| Property                    |                Description               |                          Required                         |
| --------------------------- | :--------------------------------------: | :-------------------------------------------------------: |
| `connection_string`         | Full connection string including SAS key | One of `connection_string` or `fully_qualified_namespace` |
| `fully_qualified_namespace` |  FQNS like `myns.servicebus.windows.net` | One of `connection_string` or `fully_qualified_namespace` |
| `tenant_id`                 |      Entra ID tenant (directory) ID      |                Only with service principal                |
| `client_id`                 |         Entra ID app (client) ID         |                Only with service principal                |
| `client_secret`             |        Entra ID app client secret        |                Only with service principal                |
{% endstep %}

{% step %}
#### Create a MirrordSplitConfig

Create a `MirrordSplitConfig` resource for the target workload. Azure Service Bus uses `kind: azureServiceBus` in queue entries and supports both the Queue model and the Topic/Subscription model.

**Queue model** (point-to-point):

```yaml
apiVersion: queues.mirrord.metalbear.co/v1
kind: MirrordSplitConfig
metadata:
  name: meme-app-split
  namespace: meme
spec:
  targetRef:
    apiVersion: apps/v1
    kind: Deployment
    name: meme-app
  clientConfigs:
    azureServiceBus: servicebus-config
  queues:
    - id: orders-queue
      kind: azureServiceBus
      appConfig:
        queue:
          - env: SERVICE_BUS_QUEUE_NAME
```

**Topic/Subscription model** (pub/sub):

```yaml
apiVersion: queues.mirrord.metalbear.co/v1
kind: MirrordSplitConfig
metadata:
  name: meme-app-split
  namespace: meme
spec:
  targetRef:
    apiVersion: apps/v1
    kind: Deployment
    name: meme-app
  clientConfigs:
    azureServiceBus: servicebus-config
  queues:
    - id: events-topic
      kind: azureServiceBus
      appConfig:
        topic:
          - env: SERVICE_BUS_TOPIC_NAME
        subscription:
          - env: SERVICE_BUS_SUBSCRIPTION_NAME
```

The `clientConfigs.azureServiceBus` field points to the `MirrordPropertyList` you created in the previous step. You can override it per-queue using the `clientConfig` field on individual queue entries.

#### When the topic name is not in an environment variable

Some frameworks (most commonly [MassTransit](https://masstransit.io/)) derive the topic name from the message type, so it never appears in an environment variable. The operator does not change the topic name anyway, it only needs to know it, so just give the name in `fallback`:

```yaml
queues:
  - id: events-topic
    kind: azureServiceBus
    appConfig:
      topic:
        # `fallback` is the topic name. The `env` next to it is just a
        # placeholder - the operator ignores it, does NOT need to exist.
        - env: TOPIC
          fallback: "MyApp.Events~OrderSubmitted"
      subscription:
        - env: SERVICE_BUS_SUBSCRIPTION_NAME
```

The subscription is different: its env var **is** read and rewritten to point your local process at its own session subscription, so `subscription.env` must be the real variable your app uses. In MassTransit you can set the subscription name explicitly (for example via `SubscriptionEndpoint`) and expose it through that variable.

#### AppConfig reference fields

Each item in `queue`, `topic`, or `subscription` is an `AppConfigRef` that describes how to find the resource name in the workload's environment:

| Field           |                                                                                                                                                  Description                                                                                                                                                  |          Required         |
| --------------- | :-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------: | :-----------------------: |
| `env`           |                                                                                                                                        Exact environment variable name                                                                                                                                        | One of `env` or `envLike` |
| `envLike`       |                                                                                                                           Regex pattern matching multiple environment variable names                                                                                                                          | One of `env` or `envLike` |
| `volume`        | File mounted from a `configMap` or `secret` volume (`volume.name` + `volume.file`), used instead of an environment variable. See [Queue Names in Mounted Config Files](../queue-splitting.md#queue-names-in-mounted-config-files). | Instead of `env`/`envLike` |
| `fallback`      | Value to use when the `env` variable is not present in the pod. Useful for topics whose name is fixed but not exposed via an environment variable (see [When the topic name is not in an environment variable](azure-service-bus.md#when-the-topic-name-is-not-in-an-environment-variable)). Only with `env`. |             No            |
| `valueSelector` |                                                                                                                JSON selector to extract value(s) from the variable content (e.g. `.key`, `.[]`)                                                                                                               |             No            |
| `valuePattern`  |                                                           Regex that captures the resource name embedded in a larger value (a URL, path, or connection string). See [Preserving the value format](azure-service-bus.md#preserving-the-value-format).                                                          |             No            |
| `containerNames`    |                                                                                                                      Limit resolution to specific containers. Defaults to all containers.                                                                                                                     |             No            |

Example with multiple options:

```yaml
queues:
  - id: orders-queue
    kind: azureServiceBus
    appConfig:
      queue:
        - env: SERVICE_BUS_QUEUE_NAME
          fallback: orders
          containerNames:
            - main
        - envLike: "^SB_QUEUE_.*"
```

#### Preserving the value format

By default the operator treats the whole environment variable value as the resource name and replaces it with a temporary one. When the application reads the name as part of a larger string - a URL, a resource path, or a connection string - replacing the whole value would break it. You can use `valuePattern` to solve this: it is a regex whose capture group marks the part of the value that is the resource name. The operator swaps only that captured part for the temporary name and keeps everything around it unchanged.

The capture group is picked in this order: a group named `value`, otherwise the first unnamed group.

For example, an application that reads a Service Bus connection string with the entity in `EntityPath`:

```yaml
queues:
  - id: orders-queue
    kind: azureServiceBus
    appConfig:
      queue:
        - env: SERVICE_BUS_CONNECTION_STRING
          valuePattern: "EntityPath=(?P<value>[^;]+)"
```

With `SERVICE_BUS_CONNECTION_STRING=Endpoint=sb://my-namespace.servicebus.windows.net/;SharedAccessKeyName=RootManageSharedAccessKey;SharedAccessKey=...;EntityPath=orders`, the operator captures `orders`, creates a temporary queue, and rewrites only the `EntityPath` to the temporary name, so the application still gets a full connection string.

#### Per-queue client configuration

To use a different `MirrordPropertyList` for a specific queue entry (instead of the default from `clientConfigs.azureServiceBus`), set the `clientConfig` field:

```yaml
queues:
  - id: orders-queue
    kind: azureServiceBus
    clientConfig: orders-servicebus-config
    appConfig:
      queue:
        - env: SERVICE_BUS_QUEUE_NAME
```

#### Per-queue options

Options for a single queue live in a `MirrordPropertyList` referenced by the queue entry's `queueConfig`, resolved like `clientConfig`:

* `max_concurrent_sessions` - for a queue that requires sessions, how many of its sessions the operator forwards at once, each on a connection of its own, plus up to as many for sending. An integer from `1` to `100`; defaults to `8`. A larger value is capped at `100`, and an invalid one is ignored, with a warning in the operator logs. The operator reads it only for queues that require sessions. Requires mirrord operator `3.241.0` or later.

  The operator holds each session until it goes quiet: it releases the session once a receive comes back without a message after waiting for one (at most 5 seconds), when receiving from it or renewing its lock fails, or when no splitting session needs the queue anymore. From mirrord operator `3.248.0` it also releases a session that Service Bus stops answering for: when a receive, or the forwarding of a received message, gets no answer within 5 minutes, or a renewal of the session's lock gets none within half the lock's duration (5 minutes at most). There is no maximum time it holds a busy session, so with more sessions receiving messages without pause than `max_concurrent_sessions`, the others wait until one goes quiet. Raise `max_concurrent_sessions` if that happens.

```yaml
apiVersion: mirrord.metalbear.co/v1
kind: MirrordPropertyList
metadata:
  name: orders-queue-settings
  namespace: meme
spec:
  properties:
    - name: max_concurrent_sessions
      value: "16"
---
# In the MirrordSplitConfig:
queues:
  - id: orders-queue
    kind: azureServiceBus
    queueConfig: orders-queue-settings
    appConfig:
      queue:
        - env: SERVICE_BUS_QUEUE_NAME
```

#### Wildcard queue ID

You can use `*` as a queue ID in the mirrord config to apply a filter to all queues defined in the `MirrordSplitConfig`:

```json
{
  "feature": {
    "split_queues": {
      "*": {
        "queue_type": "AzureServiceBus",
        "message_filter": {
          "baggage": ".*mirrord-session=alice.*"
        }
      }
    }
  }
}
```

This resolves to all queue IDs from the `MirrordSplitConfig`. If you also have explicit per-queue filters, they take precedence over the wildcard.

{% hint style="warning" %}
The mirrord operator can only read the consumer's environment variables if they are either:

1. defined directly in the workload's pod template, with the value defined in `value` or in `valueFrom` via config map reference; or
2. loaded from config maps using `envFrom`.
{% endhint %}
{% endstep %}

{% step %}
#### Additional options

The `MirrordSplitConfig` supports several optional fields that control restart behavior, temporary resource naming, and drain timing.

#### Restart policy

Controls how the workload is restarted when patched for queue splitting:

```yaml
spec:
  restart:
    strategy: standard
    timeout: 120
    waitForPods: all
```

| Field         |                              Description                              |         Default         |
| ------------- | :-------------------------------------------------------------------: | :---------------------: |
| `strategy`    |                      `standard` or `isolatePods`                      | Global operator setting |
| `timeout`     |         Seconds to wait for pods to become ready after restart        |            60           |
| `waitForPods` | Number of patched pods required before sessions may start, or `"all"` |            1            |

#### Drain timeout

After all splitting sessions end, the operator will wait for the fallback subscription to drain before deleting temporary resources. In the queue model, scheduled messages hold the drain until they are due and the workload consumes them. Deferred messages don't, because the workload may never retrieve them, except in a queue or subscription that requires sessions (mirrord operator `3.241.0` or later), where they hold the drain like any other message: a deferred message the workload never retrieves then holds it until the message expires or is removed, so set `drainTimeout` for such a queue or subscription. The operator checks such a queue or subscription by its message counts. If it can't read them for 10 minutes, it stops waiting, logs a warning, and tears the split down: a temporary queue is deleted with any messages left in it, while the deployed application's own subscription is kept with its messages. The Service Bus emulator reports no message counts: there, the drain of such a queue always takes 10 minutes, or `drainTimeout` if shorter.

From mirrord operator `3.248.0`, the same 10 minutes apply to every queue and subscription, also with `drainTimeout` unset. When the operator's check for leftover messages gets no answer or fails for 10 minutes in a row, the operator stops waiting and tears the split down the same way. Before, such a check could wait forever and keep the workload patched, or count the queue as empty at once. A check that reads the queue, a session that joins the split, and an operator restart start the 10 minutes again. So does a failed check that comes more than 2 minutes after the one before it. The 10 minutes count from the end of the first failed check, which can take up to a minute, so the wait can come to about 11 minutes. A queue without sessions that is gone, or that the operator may not read, still counts as empty at once. One setting controls how long the operator waits:

| Setting                                         | Unit    | Scope      | Effect                                                                         |
| ----------------------------------------------- | ------- | ---------- | ------------------------------------------------------------------------------ |
| `spec.drainTimeout` on the `MirrordSplitConfig` | seconds | One config | Caps the drain wait for that split.                                            |

Its value is interpreted as:

| Value | Behavior                                                                                                             |
| ----- | -------------------------------------------------------------------------------------------------------------------- |
| unset | Drain until the fallback subscription is empty, or until the operator could not check it for 10 minutes (see above). |
| `0`   | Skip draining; delete temporary resources immediately. Unread messages may be lost.                                  |
| `N`   | Wait up to `N` for the fallback subscription to drain, then delete temporary resources.                              |

#### Temporary resource name template

In the Queue model, you can customize the naming format of the temporary queues the operator creates. The Topic/Subscription model names its subscriptions on its own and ignores the template.

```yaml
spec:
  tmpNameTemplate: "mirrord-tmp-{{RANDOM}}{{FALLBACK}}{{ORIGINAL}}"
```

The template can use these placeholders:

* `{{RANDOM}}` (required) - random alphabetic characters, so that every split and session gets a queue of its own. From mirrord operator `3.242.0`, a template without it is rejected, because an ended session's queue stays until Azure removes it, and the next session could not create its own queue with the same name. Add `{{RANDOM}}` to such a template before you upgrade.
* `{{FALLBACK}}` - resolves to `-main-` for the fallback queue or `-` for user queues.
* `{{ORIGINAL}}` - name of the original queue being split.

From the same version, a template with any other placeholder is rejected. Azure Service Bus queue names can be up to 260 characters, so a template is also rejected when, with its placeholders filled in, it does not fit. If a rendered name exceeds the limit, the original portion is truncated with a hash suffix.

#### Temporary subscription and queue cleanup

In the Topic/Subscription model, the operator creates one subscription on your topic per mirrord session, and in the Queue model one temporary queue per session. Cleanup is automatic:

1. While the session runs, the subscription or queue has no expiry, so it survives any quiet period - including preview environments that scale to zero while idle.
2. When the session ends, the operator sets its `AutoDeleteOnIdle` to 5 minutes (the Azure minimum). If the session ended uncleanly, the operator does the same when it recovers.
3. Azure removes it about 5 minutes after the last client activity. Every receive counts as activity, so an app that still reads it after the session ended keeps it until the app stops.
4. Whenever a split starts or a session joins one, the operator also looks through the Service Bus namespace for leftovers it no longer tracks:
   * `mirrord-s-*` subscriptions older than a minute that accept every message and lack the operator's own `mirrord-session` rule, which is how frameworks like MassTransit and NServiceBus recreate a subscription they could not find, or that have no rule left. They lose the accept-all rule and get the 5-minute expiry.
   * the subscriptions and temporary queues it created itself. It recognizes them by the `UserMetadata` it writes on them, `mirrord-operator cluster=<id> operator=<marker>`. A subscription among them loses an accept-all rule its app brought back, and each gets the 5-minute expiry.

   The operator's `mirrord-ingest-*` subscriptions carry the same `UserMetadata`, but the operator does not look through them: one that a running split reads looks the same as one left behind. It leaves alone anything another operator marked, since that may be one of its live sessions. That includes leftovers of an operator that no longer runs while the Service Bus namespace stays, such as one on a replaced cluster or one reinstalled with a different `OPERATOR_ISOLATION_MARKER`. Delete those by hand.

The operator sets an expiry instead of deleting, because a framework that is still running would recreate a missing subscription or queue with its own long expiry, outside anything the operator tracks.

Operator releases up to 3.241.0 did not write the `UserMetadata`, so of the subscriptions and queues they left the operator only cleans up the `mirrord-s-*` subscriptions that accept every message without the `mirrord-session` rule, or that have no rule. Delete the others by hand once, including subscriptions that carry both the `mirrord-session` rule and an accept-all rule.
{% endstep %}
{% endstepper %}

## Setting a filter

For the full filter reference (`queue_type`, `message_filter`, `jq_filter`), see the [overview](../queue-splitting.md#setting-a-filter-for-a-mirrord-run). Azure Service Bus uses `queue_type: AzureServiceBus`.

Filtering on an AMQP application property:

```json
{
  "operator": true,
  "target": "deployment/meme-app",
  "feature": {
    "split_queues": {
      "orders-queue": {
        "queue_type": "AzureServiceBus",
        "message_filter": {
          "tenant": "^alice$"
        }
      }
    }
  }
}
```

In the example above, the local application will receive messages from the Azure Service Bus queue described under ID `orders-queue` in the `MirrordSplitConfig`, but only messages whose AMQP application property `tenant` has the exact value `alice`.

You can also use `jq_filter` to match on message body content:

```json
{
  "operator": true,
  "target": "deployment/meme-app",
  "feature": {
    "split_queues": {
      "orders-queue": {
        "queue_type": "AzureServiceBus",
        "jq_filter": ".body | fromjson | .priority == \"high\""
      }
    }
  }
}
```

This routes only messages whose JSON body contains `"priority": "high"` to the local application.

Both `message_filter` and `jq_filter` can be combined - a message must match both to be routed to the local application.

## Troubleshooting Azure Service Bus splitting

If you are having issues with Azure Service Bus splitting, start with these general steps:

1.  Make sure a `MirrordSplitConfig` exists for the target workload and that it has queue entries with `kind: azureServiceBus`:

    ```shell
    kubectl get mirrordsplitconfigs.queues.mirrord.metalbear.co -n <target-namespace> -o yaml
    ```
2. Make sure the queue IDs in your mirrord configuration match the IDs defined in the `MirrordSplitConfig`.
3.  Make sure the `MirrordPropertyList` referenced by `clientConfigs.azureServiceBus` (or by individual queue entries) exists and contains the correct connection details:

    ```shell
    kubectl get mirrordpropertylists.mirrord.metalbear.co -n <target-namespace> -o yaml
    ```
4.  Get the operator logs:

    ```shell
    kubectl logs -n mirrord -l app==mirrord-operator --tail -1 > /tmp/mirrord-operator-$(date +"%Y-%m-%d_%H-%M-%S").log
    ```

    For more detailed logs, set the log level for the queue splitting module:

    ```shell
    helm upgrade mirrord-operator --reuse-values --set operator.logLevel "mirrord=info,operator=info,operator_queue_splitting::azure_service_bus=trace" metalbear/mirrord-operator
    ```

### Another subscription on a split topic gets the copies

Look at the status of the split. Its message names the subscriptions the operator could not narrow and why, each in a sentence that starts with ``Subscription `<name>` also gets the split's copies of messages``. A failure or a forwarding message takes its place while it lasts.

```shell
kubectl get queuesplits.operator.metalbear.co -n <target-namespace> -o yaml
```

| Status says | Meaning | Do |
| --- | --- | --- |
| nothing about the subscription | the operator narrowed it or did not get to it: the subscription is new, another message fills the status, or listing or saving failed | wait for the next session to join, or start the split again; if it still gets copies, check the operator logs |
| `rule ... is left as found because its correlation filter compares the property ...` | a SQL filter would also take the same value sent as another type, such as `3.0` for `3`. For a nil value or a name with `]`, no SQL filter can write the comparison | replace the rule with a SQL rule that ends with `AND mirrord_route IS NULL`, if the subscription may take the other type too |
| `rule ... is left as found because the narrowed filter would be ... characters` or `... already holds 2000 SQL filters` | the narrowed rule would pass a Service Bus limit | shorten the rule, or remove unused SQL rules on the topic |
| `its rules were written back ... checks in a row` | something, often the application on start, keeps rewriting the rules | expect copies until the next check after each rewrite, which can come later than the interval (see [Settings](#settings)); lower `filterCheckIntervalSeconds` to check more often |
| `its rules take ... bytes, more than the 65536 bytes ...` | the subscription has too many rules for the operator to save and put back | remove rules you don't use, or leave the copies out by hand |
| `rule ... could not be narrowed: ...` | Service Bus refused the narrowed rule, often because the topic holds 2,000 SQL filters. A rule the operator didn't send because Service Bus answered busy after its read is no refusal and leaves no notice | read the error; the next check tries again |
| `its filter is of the unknown type ...` or `its filter could not be read` | the operator doesn't know that kind of filter | replace the rule with a SQL rule that ends with `AND mirrord_route IS NULL` |
| `its rules could not be read` | the operator could not read the subscription's rules | check the operator logs for the error, and the operator's access to the Service Bus namespace |

### A split stops forwarding messages

From mirrord operator `3.248.0`, the operator gives up a request that Service Bus doesn't answer and carries on with a new connection, and its logs show both at the default log level:

| Log line | Meaning | Do |
| --- | --- | --- |
| `Forwarded messages`, with `forwarded` and `input` | the forwarder of that queue or subscription forwarded that many messages since its last such line. Logged at most every 5 minutes while it runs, and only when it forwarded any | nothing. The line also comes at once when the forwarder pauses or stops. While sessions run, no such line for a queue that has traffic means its forwarder forwards nothing |
| `The forwarder fails to get messages from Service Bus`, with `step` and `error` | opening a receiver, accepting a session or receiving failed for a reason other than a refusal. The forwarder tries again after 2 seconds, then twice as long after each further failure, up to a minute. It warns at the first failure of an outage and every 15 minutes while it lasts | read `error`. A refused receive (no access, a deleted queue) needs fixing on the namespace; a timeout usually ends by itself. A refused open or accept fails the split instead |
| `Service Bus answers the forwarder again` | the failures above ended, after at least one of them warned. Failures that start within a minute after the forwarder's last failures ended belong to the same outage: they warn again only 15 minutes after the last warning. Failures that never warned end with no line, so such a minute can start well after this line | nothing |
| `Service Bus did not answer a receive of the forwarder in time` | a receive waited 5 minutes without an answer. The forwarder replaced its receiver, or, for a queue that requires sessions, released the session and accepts the next one | nothing, unless it repeats: then check the namespace's health in Azure, and with Workload Identity the identity provider that issues the token |
| `the identity provider did not answer the fetch of a token for Service Bus within 30s`, in an `error` | with Entra ID auth, a management request of the operator, such as a split start, a check of narrowed rules or a cleanup, got no token within 30 seconds, its retries included. The request fails, and a split that was starting fails with it | check the identity provider that issues the token, such as Workload Identity's, then start the split again |
| `A send was not answered in time` | Service Bus didn't answer the opening of a sender, or of its connection, within 10 seconds. Only the first such send to a queue or topic warns until a send to it is answered, and `Service Bus answers sends to this entity again` gives the count. The forwarder tries the message again and, after three failed tries, hands it back to Service Bus, which delivers it again | nothing, unless it repeats: then check the namespace's health in Azure, and with Workload Identity the identity provider that issues the token |
| `Service Bus answers sends to this entity again` | the sends to `entity` that failed above work again | nothing |
| `Service Bus answers the closes of senders to this entity again` | the closes of senders to `entity` that got no answer end in time again | nothing |
| `Forwarding and settling a message took longer than Service Bus keeps a message locked` | a forward and its settling got no answer within 5 minutes of the message's delivery. The forwarder lets go of its receiver, and Service Bus delivers the message again, so the deployed or the local app can get it twice | nothing, unless it repeats: then check the namespace's health in Azure, and with Workload Identity the identity provider that issues the token |
| `Service Bus did not answer the renewal of a session's lock in time` | the forwarder releases the session, and Service Bus hands it out again | nothing, unless it repeats: then check the namespace's health in Azure, and with Workload Identity the identity provider that issues the token |
| `Service Bus did not answer the close of a receiver in time`, or of a sender or an AMQP connection, or the release of a session | the operator closes the connection under it instead. Nothing is lost. A sender's close warns once until a close for the same queue or topic ends in time, and a drain check's close at most every 15 minutes | nothing, unless it repeats |

A forwarder of a queue or subscription that doesn't require sessions also replaces a receiver that delivered nothing for 5 to 6 minutes. An idle queue so gets one new connection every few minutes.

### Messages are not reaching the local application

Check that:

* The producer is setting AMQP application properties on messages. The operator routes based on these properties when `message_filter` is used.
* Your `message_filter` regex patterns match the actual property values. Property values are compared as plain strings.
* If using `jq_filter`, verify the message body is valid JSON and the jq expression returns `true` for your test messages.

### Authentication errors in operator logs

* **Connection string auth**: verify the connection string is correct and the SAS key has Manage, Send, and Listen claims.
* **Workload Identity / Managed Identity**: verify the managed identity has the **Azure Service Bus Data Owner** role on the namespace. Check that AKS Workload Identity is properly configured and the operator's service account has the correct annotations.
* **Service Principal**: verify that `tenant_id`, `client_id`, and `client_secret` are all present in the `MirrordPropertyList` and that the app registration has the correct role assignment.

### The split fails with "Service Bus refused to let the forwarder receive from"

From mirrord operator `3.241.0`, when Service Bus refuses the operator's receiver for good, the split fails at once with ``the forwarder of queue `<queue ID>` stopped: Service Bus refused to let the forwarder receive from `<entity>` ``, followed by Service Bus's own reason. Check the reason:

* **Resource not found**: the queue, or the topic or subscription, was deleted while the split ran.
* **Permission denied**: the credentials lack the `Listen` claim on the entity.
* **Operation not allowed on this entity**: the entity doesn't allow the receiver, for example a receiver that doesn't take sessions on a queue that requires them.

A queue, topic, or subscription that doesn't exist in the namespace the `MirrordPropertyList` points at when the split starts fails the split at once, before the operator receives anything. For a queue, it includes ``broker error: resource not found: queue `<queue>` was not found``, followed by what to check and Service Bus's own answer (mirrord operator `3.242.0` or later; before, the error ends with ``broker error: resource not found: `<queue>` does not exist``). For a topic or subscription, it includes ``broker error: resource not found: topic `<topic>` or its subscription `<subscription>` was not found``, followed by what to check and Service Bus's own answer.

### Temporary queues are not being cleaned up

After all splitting sessions end, the operator deletes the shared temporary queues and gives each session's queue the 5-minute expiry described in [Temporary subscription and queue cleanup](#temporary-subscription-and-queue-cleanup), so a session queue lasts until 5 minutes after the last app reading it stops. A shared queue that target pods may still read gets the same expiry instead of a delete. If queues linger longer, check that the operator has `Manage` rights on the Service Bus namespace and that the operator pod is running. Queues left by operator releases up to 3.241.0 carry no `UserMetadata`, so the operator does not clean them up; delete them by hand once. You can also set `drainTimeout` in the `MirrordSplitConfig` to control how long fallback queues are kept alive after sessions end. For a queue or subscription that requires sessions, the operator waits until it can read the message counts and they are zero. If it can't read them for 10 minutes, it logs `The drain check could not read an Azure Service Bus entity for too long, taking the entity for drained` and tears the split down anyway, deleting a temporary queue with any messages left in it. Operators before `3.248.0` log `Could not read the message counts of an Azure Service Bus queue that requires sessions` (or `subscription`) in that case. From `3.248.0`, the same goes for any queue or subscription whose check gets no answer or fails for 10 minutes.

For compatibility with older operator releases and the legacy `containers` spelling, see [Selecting Containers](../queue-splitting.md#selecting-containers).
