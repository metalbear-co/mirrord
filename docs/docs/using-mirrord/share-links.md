---
title: "Sharing a Local Session via a Link"
tags:
  - team
  - enterprise

description: "Use mirrord exec --share to give other people an HTTPS link to your local application."
---

# Sharing a Local Session via a Link

`mirrord exec --share` prints a temporary HTTPS link to the application running on your machine. Anyone with the link can try your changes in a browser, without mirrord or cluster access.

For a link that stays up after your session ends, use a [preview environment](../use-cases/preview-environments.md#sharing-a-preview-via-a-link).

{% hint style="info" %}
This feature is available to users on the Team and Enterprise pricing plans. It requires mirrord `3.301.0`, and version `3.250.0` of the operator and the share-ingress chart, or later.
{% endhint %}

## Before you start

* Your cluster needs `mirrord-share-ingress`, the same installation that serves preview links. See [Setup](../use-cases/preview-environments.md#setup).
* The target needs a Kubernetes Service with the same name in its namespace. For example, `deployment/checkout` needs a Service named `checkout`.
* If your cluster admin wrote your mirrord role by hand instead of using the operator chart's roles, it must allow `get` on `sessions` in the `operator.metalbear.co` API group.

## Sharing a session

Add `--share` to `mirrord exec`:

```bash
mirrord exec --share --key alice --target deployment/checkout -- npm run dev
```

mirrord prints the link before it starts your application:

```
Share link: https://alice-k3x9pd.preview.example.com
Requests to it reach your application while it listens on port 8080, and get an error page otherwise. The link lasts as long as this session. ...
```

The message names the port that your application must listen on, `8080` in this example. See [Choosing the port](#choosing-the-port) to change it.

You can also set [`share`](https://metalbear.com/mirrord/docs/config/options#root-share) to `true` in your configuration file. The IDE plugins then show the link when the session starts.

## Choosing a mode

Visitors who open the link always reach your application, never the target. [`feature.network.incoming.mode`](https://metalbear.com/mirrord/docs/config/options#feature-network-incoming-mode) only decides which of the target's own traffic your application receives as well:

| Mode | Traffic from the target | Use it when |
| --- | --- | --- |
| `off` | None. | You only want to share your application. |
| `mirror` (default) | A copy of each request. The target still answers the original. | You also want to see how your application handles the cluster's traffic. |
| `steal` | Requests that match your [`http_filter`](incoming-traffic/filter-incoming-traffic.md) or carry your session's [key](https://metalbear.com/mirrord/docs/config/options#root-key). Your application answers them instead of the target. | Other services in the cluster also need to reach your application. |

For example, this configuration shares your application and leaves the target's traffic alone:

```json
{
  "target": "deployment/checkout",
  "share": true,
  "feature": {
    "network": {
      "incoming": "off"
    }
  }
}
```

## Choosing the port

By default, the link opens the container port behind port `80` of the target's Service. If there is none, or the container doesn't declare it, the link opens the first declared port that the Service leads to. Ports in `feature.network.incoming.ignore_ports` are skipped.

To share a different container port, list it in `feature.network.incoming.ports`. In `steal` mode, the port must also be in `http_filter.ports` if you set it. If your application listens on another port locally, add a `port_mapping` of `[local, remote]`. This example shares container port `8080`, which your application serves on local port `3000`:

```json
{
  "target": "deployment/checkout",
  "share": true,
  "feature": {
    "network": {
      "incoming": {
        "mode": "off",
        "ports": [8080],
        "port_mapping": [[3000, 8080]]
      }
    }
  }
}
```

## What visitors see

* **While your application is listening**, visitors use it directly. WebSockets work too, so a dev server's live reload does as well.
* **While it isn't listening**, for example during a restart, visitors get a `502` error page that lists the ports it does listen on.
* **After the session ends**, visitors get a "Preview not found" page. The next session gets a new link.

Your application receives the link's hostname in the `Host` header. The hostname changes with every session, so if your dev server rejects unknown hosts, allow the whole share domain, for example with `server.allowedHosts: [".preview.example.com"]` in Vite.

## Access control

mirrord doesn't ask visitors to log in. The link contains a random suffix that makes it hard to guess, but anyone who has it can use your application unless the ingress in front of `mirrord-share-ingress` restricts access, for example to your VPN.

## Limitations

* `mirrord container`, `port-forward`, `dump`, `vpn` and `diagnose` fail when `share` is on.
* The target can't be a label selector, a serverless workload or `targetless`.
* The target needs a ready pod.
* The link can't open a port that has TLS delivery configured.
* [`copy_target`](copy-target.md) isn't supported. mirrord always uses it for Jobs and CronJobs, so they can't be shared either.
* [Multi-cluster](multi-cluster.md) sessions can't be shared.
