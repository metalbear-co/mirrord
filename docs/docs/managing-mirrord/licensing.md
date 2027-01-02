---
title: Licensing
date: 2026-06-08T00:00:00.000Z
lastmod: 2026-06-08T00:00:00.000Z
draft: false
images: []
linktitle: Licensing
menu: null
docs: null
teams: null
weight: 560
toc: true
description: How mirrord for Teams licensing works — seats, tracking modes, and key validation
tags:
  - team
  - enterprise
---

# Licensing

## License Types

mirrord for Teams is available in two license variants:

| | **Team** | **Enterprise** |
|---|---|---|
| **Delivery** | Cloud API key (online) | Cloud API key, or certificate file (offline-capable) |
| **Seat enforcement** | Strict — new users rejected when all seats are taken | Configurable — overages can be allowed |
| **Session type** | Ephemeral only | Ephemeral and persistent |
| **Telemetry** | Required | Optional |
| **License server** | ❌ | ✅ |

**Team** licenses are subscription-based. The Operator authenticates to the mirrord cloud with a [cloud API key](../getting-started/install-the-operator.md#cloud-api-key) and obtains its license over the API, so it must be able to reach MetalBear's license endpoint.

**Enterprise** licenses can use a cloud API key the same way, or a certificate file (`license.pem`) that works without an internet connection. They also support a [self-hosted License Server](license-server.md) for air-gapped or multi-cluster environments.

## Seats

A seat represents one active user. The number of available seats is set by your subscription and enforced by the Operator.

### What counts as a seat?

By default, seats are tracked per **client machine** — specifically, by the public key of the TLS client certificate that the mirrord CLI presents to the Operator. Each distinct developer machine consumes one seat.

Optionally, seat tracking can be switched to **Kubernetes user** — the username from the kubeconfig used to authenticate to the cluster. In this mode, a single developer using multiple machines still counts as one seat.

The active tracking mode is configured by MetalBear when the license is issued.

CI runners and cloud agents that run `mirrord exec` can also take seats, because by default each new environment counts as a new machine. To avoid this, do one of these:

* Use [`mirrord ci`](../use-cases/mirrord-for-ci.md), which takes no seat on any plan. On the Enterprise plan, it needs a [CI API key](../use-cases/mirrord-for-ci.md#creating-a-ci-api-key).
* Run `mirrord exec` with a Kubernetes ServiceAccount, on Operator `3.202.0` or later.
* On the Enterprise plan, run `mirrord exec` with the CI API key in `MIRRORD_CI_API_KEY`, on CLI `3.195.0` or later. mirrord then runs it as a CI session.

A developer who [syncs local code to a preview environment](../use-cases/preview-environments-code-sync.md) takes a seat too.

### What happens when all seats are taken?

On the Team plan, the Operator rejects sessions from new users with the error `Maximum seat count (N) reached, session aborted`, where `N` is your number of seats. Users who already have a seat are not affected.

Seats are not released when a session ends. Once a seat is assigned to a user, that user retains it until the billing period resets. Seats are reset on the billing date each month, at which point the full seat count becomes available again. If the Operator uses only a certificate file, seats are reset when the Operator restarts instead.

### Checking seat usage

```bash
mirrord operator status
```

This command shows the active sessions in your cluster, and the number of daily and monthly users. On the Enterprise plan, it also shows how many CI and preview sessions are running now, unless the Operator uses only a certificate file.

To compare the seats in use with your number of seats, open **Billing** in [app.metalbear.com](https://app.metalbear.com) if the Operator uses a cloud API key. With a License Server, enable and open its [dashboard](dashboard/license-server.md).

### Adding seats

On the Team plan, an organization admin can add seats in [app.metalbear.com](https://app.metalbear.com):

1. Open **Billing**.
2. In the menu of the **License** card, select **Update License**.
3. Set **Number of Seats**, and select **Save Changes**.

The Operator picks up the new number within about an hour, without a restart.

If you're on the Enterprise plan, or you pay for the Team plan by invoice, [contact us](mailto:hi@metalbear.com). If your Enterprise license is a certificate file, you also need to replace it with the new one, [in the Operator](air-gapped.md#renew-the-certificate) or [in your License Server](license-server.md#replacing-the-license).

## Concurrent sessions

CI runs, cloud agents, and preview environments aren't tied to a developer, so they're counted as concurrent sessions (called machine sessions on other pages) instead of seats. For the exceptions, see [What counts as a seat?](#what-counts-as-a-seat).

On the Enterprise plan, each seat covers one active developer and one concurrent session by default. For concurrent sessions, what counts toward your subscription is your peak: the most sessions running at the same time. To get more, [add seats](#adding-seats). See [pricing](https://metalbear.com/mirrord/pricing/).

Each running session counts. For example, three sessions from one CI job count as three, and a preview environment counts once for each service in it.

To see your peak, check `ciMetrics.maxConcurrentCiSessions` in the [usage API](dashboard/usage-api.md#report), or in the usage report of your [License Server](dashboard/license-server.md#api-endpoints). If the Operator uses only a certificate file, concurrent sessions aren't counted. To count them, use a License Server.

On the Team and Free plans, `mirrord ci` works [with some limitations](../use-cases/mirrord-for-ci.md#using-mirrord-for-ci-on-each-plan), and takes no seat.

## License Validation

With a cloud API key, the Operator obtains its license from MetalBear's servers over the API. The Operator must have outbound internet access to reach the license endpoint (`app.metalbear.com`).

File-based licenses (`.pem` certificates) are not supported for Team subscriptions — those are only valid for Enterprise licenses.

### When the license backend is unreachable

The Operator checks its license with MetalBear's servers, or with your [License Server](license-server.md), every hour. A check gets no answer when the connection fails, breaks off or times out, or when the server answers with a 5xx, 408 or 429 status. From Operator `3.245.0`, the Operator then keeps its license, checks again every minute, and keeps accepting sessions for:

| License | Time without an answer |
|---|---|
| Enterprise | 24 hours |
| Team and Free | 1 hour |

The time counts from the first check that got no answer. During and after it:

- **When the time runs out**, the Operator refuses new sessions from its next check, until a check gets an answer.
- **If the license itself expires during this time**, the Operator refuses new sessions from the moment it expires.
- **Sessions that are already connected keep running** until their connection closes, because the Operator checks the license when a connection opens. A session that reconnects after its connection drops is checked like a new one.
- **A replica that restarts during this time**, with no license file to fall back on, refuses the new sessions it serves until a check gets an answer. Each Operator replica keeps its own license.
- **An answer that refuses the license**, such as a revoked API key with no license key or file to fall back on, applies from the check that gets it.
- **A license from a certificate file** is not checked with MetalBear's servers or your License Server, so their outages don't affect it.

## Telemetry

Team and Free licenses require telemetry, which is used for seat tracking, subscription management, and monitoring Operator stability between releases. On the Enterprise plan, it's optional. See [What data does the mirrord Operator send to MetalBear cloud?](security.md#what-data-does-the-mirrord-operator-send-to-metalbear-cloud).

## Sessions

Team licenses support only **ephemeral sessions** — a session is tied to an active mirrord process and is automatically cleaned up when that process exits. The Operator does not retain any persistent session state between runs.

Enterprise licenses additionally support persistent sessions, which survive operator restarts and are used by features like [preview environments](../use-cases/preview-environments.md).

## Getting a License

Register at [app.metalbear.com](https://app.metalbear.com) and generate a cloud API key in the dashboard. For Enterprise licensing, [contact us](mailto:hi@metalbear.com).

An AI coding agent working on an unlicensed cluster can also start a trial itself and hand you a link to claim the organization. See [Agent-Started Trials](../using-mirrord-with-ai/agent-started-trials.md).

Once you have a key, see [Cloud API key](../getting-started/install-the-operator.md#cloud-api-key) in the Operator installation guide for setup instructions.
