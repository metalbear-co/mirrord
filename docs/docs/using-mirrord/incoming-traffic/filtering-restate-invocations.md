---
title: Filtering Restate Invocations
date: 2026-12-16T00:00:00.000Z
lastmod: 2026-12-16T00:00:00.000Z
draft: false
menu:
  docs:
    parent: using-mirrord
weight: 100
toc: true
tags:
  - oss
  - team
  - enterprise
description: "Steal only the Restate invocations whose client sent the header you filter on."
---

# Filtering Restate Invocations

mirrord can steal the [Restate](https://restate.dev) invocations meant for you from a Restate deployment that runs in the cluster, and leave the rest to the deployment. Target the deployment's workload and filter on a header that your client sends to the Restate ingress, such as `baggage`.

{% hint style="info" %}
This feature is available in mirrord version `3.301.0` and onwards. With the mirrord Operator, the agent comes with the operator: use an operator release whose changelog updates mirrord to that version or later.
{% endhint %}

```json
{
  "feature": {
    "network": {
      "incoming": {
        "mode": "steal",
        "http_filter": {
          "header_filter": "^baggage: (?:.*,[ ]*)?mirrord-session=alice(?:[,; ]|$)"
        }
      }
    }
  }
}
```

Then call the handler through the Restate ingress with the header:

```bash
curl http://restate:8080/Greeter/greet \
  -H 'content-type: application/json' \
  -H 'baggage: mirrord-session=alice' \
  -d '"world"'
```

This works for Services, Virtual Objects, and Workflows, in `steal` and `mirror` mode.

This uses the HTTP filter for incoming traffic, not [queue splitting](../../sharing-the-cluster/queue-splitting.md), so it needs no `split_queues` config.

## Overview

1. **The client calls the ingress**

    Restate keeps the headers of the client's request with the invocation.
2. **restate-server calls the deployment**

    The request to the deployment is `POST /invoke/<service>/<handler>`, so a filter on the path sees that path, not the ingress path. It carries only Restate's own headers. The client's headers are in the first messages of the request body.
3. **mirrord reads the client's headers**

    mirrord treats a request as a Restate invocation when it's a `POST` whose `content-type` is `application/vnd.restate.invocation.` followed by the protocol version, such as `v6`. For such a request, when the filter matches on headers, mirrord reads the start of the body. `header_filter`, `header_filter_jq`, and header conditions in `all_of` and `any_of` then match on the client's headers too. For every other request, header filters match only the request's own headers.
4. **Final decision**

    If the filter matches, your local process runs the invocation. Otherwise the deployment in the cluster runs it.

Every retry of an invocation carries the same client headers, so it goes to the same place. If your session ends before an invocation finishes, Restate retries it, and the deployment in the cluster runs the retry. The retry replays the journal your local code wrote, so it fails if your local code took steps that the deployed code doesn't take.

### Processing Limits

mirrord reads the start of the body within the limits of [JSON body filtering](filtering-by-json-body.md#processing-limits): `agent.max_body_buffer_size` and `agent.max_body_buffer_timeout`. That start holds the invocation's input and, for a Virtual Object or a Workflow, the state Restate sends with it. If it doesn't fit, the filter doesn't see the client's headers, so the deployment in the cluster gets the invocation.

## Calls Between Handlers

A handler that calls another handler, sends it a message, or starts a workflow creates a new invocation, without the headers of the invocation it runs in. To route the whole chain to your local process, the calling handler has to pass the header on, for example as a header of the call in the Restate SDK.

## Not Supported

- Invocations from a Kafka subscription carry no client headers, so a header filter does not match them.
- Deployments on AWS Lambda are out of mirrord's reach.
