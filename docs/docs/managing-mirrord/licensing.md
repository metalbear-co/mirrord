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
| **Seat enforcement** | Strict — sessions blocked when limit is reached | Configurable — overages can be allowed |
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

The active tracking mode is configured by MetalBear when the license is issued and is visible in `mirrord operator status`.

### What happens when all seats are taken?

When a new user attempts to start a session and no seats are available, the Operator rejects the request with a `MaxSeatCountReached` error. Existing active sessions are not affected.

Seats are not released when a session ends. Once a seat is assigned to a user, that user retains it until the billing period resets. Seats are reset on the billing date each month, at which point the full seat count becomes available again.

### Checking seat usage

```bash
mirrord operator status
```

This command shows active sessions and seat information for your cluster.

## License Validation

With a cloud API key, the Operator obtains its license from MetalBear's servers over the API. The Operator must have outbound internet access to reach the license endpoint (`app.metalbear.com`).

File-based licenses (`.pem` certificates) are not supported for Team subscriptions — those are only valid for Enterprise licenses.

### When the license backend is unreachable

The Operator checks its license with MetalBear's servers, or with your [License Server](license-server.md), every hour. A check gets no answer when the connection fails, breaks off or times out, or when the server answers with a 5xx, 408 or 429 status. From Operator `3.246.0`, the Operator then keeps its license, checks again every minute, and keeps accepting sessions for:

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
