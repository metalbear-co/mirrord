---
title: "Sharing a Local Session via a Link"
tags:
  - team
  - enterprise

description: "Use mirrord exec --share to give other people an HTTPS link to your local application."
---

# Sharing a Local Session via a Link

`mirrord exec --share` prints a temporary HTTPS link to your local application. Anyone with the link can test your changes in a browser without mirrord, cluster access, or a browser extension, and without building or deploying an image.

For a link that stays up after your session ends, use a [preview environment](../use-cases/preview-environments.md#sharing-a-preview-via-a-link).

{% hint style="info" %}
This feature is available to users on the Team and Enterprise pricing plans.
{% endhint %}

## Requirements

* mirrord `3.301.0` or newer, and version `3.250.0` or newer of both the operator and the share-ingress chart. Earlier versions only support `steal` mode; see [Older versions](#older-versions).
* `mirrord-share-ingress` installed in the cluster. Previews and local sessions use the same installation; see [Setup](../use-cases/preview-environments.md#setup).
* A Kubernetes Service named after the target in the target's namespace (for `deployment/checkout`, Service `checkout`).
* Permission to `get` `sessions` in the `operator.metalbear.co` API group in the target's namespace. The operator chart's user roles include this from version `3.232.0`; add it to custom roles.

## Sharing a session

Pass `--share` to `mirrord exec`:

```bash
mirrord exec --share --target deployment/checkout -- npm run dev
```

mirrord prints the link before starting your application:

```
Share link: https://alice-k3x9pd.preview.example.com
Requests to it reach your application while it listens on port 8080, and get an error page otherwise. The link lasts as long as this session. ...
```

In this example, the `checkout` Service sends its port `80` to port `8080` of the container, so the link uses port `8080` and your local application must listen on it. Your port may differ; see [Which port the link opens](#which-port-the-link-opens).

The host starts with the session's [key](https://metalbear.com/mirrord/docs/config/options#root-key) followed by a random suffix.

You can also enable sharing in your configuration file with [`share`](https://metalbear.com/mirrord/docs/config/options#root-share) or by setting `MIRRORD_SHARE=true`:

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

The IDE plugins also show the link when `share` is enabled in your configuration.

## Choosing a mode

The link works in every [`feature.network.incoming.mode`](https://metalbear.com/mirrord/docs/config/options#feature-network-incoming-mode). Link requests always go only to your local application and never to the target. The mode controls what else your application receives:

| Mode | What your app receives | What happens to the target's other traffic | When to use |
| --- | --- | --- | --- |
| `off` | Only link requests. | Unchanged; mirrord intercepts nothing. | You only need to share your version through the link. |
| `mirror` (default) | Link requests and copies of the target's traffic. | The target still answers all of it. Your app's responses to the copies are dropped. | You also want to see how your version handles cluster traffic without answering it. |
| `steal` | Link requests, requests matching your `http_filter`, and requests carrying your session's key. | The target answers every request that your app doesn't receive. | Your app also needs to answer cluster traffic, such as calls from other services. |

In `mirror` mode, your application still processes each copied request, so use `off` if that causes unwanted side effects such as duplicate database writes.

In `steal` mode, a shared session without an `http_filter` doesn't steal the whole port. It steals only requests whose `baggage` header is `mirrord-session=<key>`. Add an [`http_filter`](incoming-traffic/filter-incoming-traffic.md) to steal more traffic:

```json
{
  "target": "deployment/checkout",
  "share": true,
  "feature": {
    "network": {
      "incoming": {
        "mode": "steal",
        "http_filter": {
          "path_filter": "^/api/checkout"
        }
      }
    }
  }
}
```

## Which port the link opens

The link forwards to one port of the target, named in the message under the link, and your application must listen on it.

By default, the link uses the container port that the Service's port `80` sends traffic to (its `targetPort`). If the Service has no usable port `80`, mirrord uses the first Service port that leads to an eligible container port. A container port is eligible if the target container declares it and it isn't in `feature.network.incoming.ignore_ports`.

List ports in `feature.network.incoming.ports` to pick another, and use `feature.network.incoming.port_mapping` (`[local, remote]`) when your application listens on a different local port. Here, the link targets port `8080` while the local application listens on `3000`:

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

See [`share`](https://metalbear.com/mirrord/docs/config/options#root-share) for the full port-selection rules.

## What visitors see

While your application listens on the link's port, visitors reach it directly, including over WebSockets such as a dev server's live reload.

While your application isn't listening on that port (for example while starting or restarting), visitors get a `502` error page listing the ports your application does listen on:

```
mirrord-intproxy v3.301.0: the application isn't listening on port 8080; it listens on 3000
```

Requests carry the link's host in the `Host` header, so dev servers that reject unknown hosts (such as Vite) must allow it. Applications that build absolute URLs, such as redirects or OAuth callbacks, can also read the [forwarding headers](../use-cases/preview-environments.md#how-it-works).

Once your session ends, visitors see the same "Preview not found" page as for an expired preview. Starting a new session creates a different link.

## Access control

mirrord doesn't add authentication of its own. The ingress in front of `mirrord-share-ingress` controls who can open the link (for example public, VPN-only, or authenticated users). The random host suffix makes a link hard to guess, but anyone who has the link and gets past that ingress can use your application.

## Limitations

* `feature.copy_target` isn't supported, including targets mirrord always copies: Jobs, CronJobs, and Deployments with no ready pods (including those scaled to zero).
* The target needs a Service of the same name. Label targets, targetless sessions, and serverless targets can't be shared.
* [Multi-cluster](multi-cluster.md) sessions can't be shared.
* `mirrord container`, `mirrord port-forward`, `mirrord dump`, `mirrord vpn`, and `mirrord diagnose` don't support share links and fail when `share` is on.

## Older versions

Local share links require at least mirrord `3.287.0` and version `3.232.0` of the operator and share-ingress chart. When any of the three is older than the versions in [Requirements](#requirements):

* Only `steal` mode works; `mirror` and `off` exit with an error.
* Requests that your application doesn't handle (for example while it isn't listening) go to the target in the cluster, so anyone who can open the link can reach the target too.
