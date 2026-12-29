---
title: "Sharing a Local Session via a Link"
tags:
  - team
  - enterprise

description: "Use mirrord exec --share to give other people an HTTPS link that opens the app running on your machine."
---

# Sharing a Local Session via a Link

`mirrord exec --share` prints an HTTPS link to the app that runs on your machine. Send the link to a teammate, a designer, or a product manager, and they can try your change before you build an image or deploy anything. They need only a browser: no mirrord, no access to the cluster, and no browser extension.

To share a version that keeps running after you close your laptop, start a [preview environment](../use-cases/preview-environments.md) instead, which has [links of its own](../use-cases/preview-environments.md#sharing-a-preview-via-a-link).

{% hint style="info" %}
This feature is available to users on the Team and Enterprise pricing plans.
{% endhint %}

## Requirements

* **mirrord `3.301.0` or newer, and version `3.250.0` or newer of both the operator and the share-ingress chart.** Older versions can only share a session that steals, see [Older versions](#older-versions).
* **Share-ingress in the cluster.** Your platform team sets it up once, with a domain for the links, DNS, and a certificate. Previews and local sessions use the same installation. See [Setup](../use-cases/preview-environments.md#setup).
* **A Service named after the target**, in the target's namespace. For the target `deployment/checkout`, that is the Service `checkout`.
* **Permission to `get` `sessions` in the `operator.metalbear.co` API group**, in the target's namespace. The operator chart's user roles include it from version `3.232.0`. Add it to roles that you maintain yourself.

## Sharing a session

Add `--share` to the command that you already use:

```bash
mirrord exec --share --target deployment/checkout -- npm run dev
```

mirrord prints the link before it starts your app:

```
Share link: https://alice-k3x9pd.preview.example.com
Requests to it reach your application while it listens on port 8080, and get an error page otherwise. The link lasts as long as this session. ...
```

The first part of the host is the session's [key](https://metalbear.com/mirrord/docs/config/options#root-key) and a random suffix.

You can also turn sharing on in the configuration file, with the [`share`](https://metalbear.com/mirrord/docs/config/options#root-share) option:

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

The environment variable `MIRRORD_SHARE=true` does the same.

## Choosing a mode

The link works in every [`feature.network.incoming.mode`](https://metalbear.com/mirrord/docs/config/options#feature-network-incoming-mode). In all of them, a request to the link goes only to your app, and never to the target. The mode decides what your app receives besides the link's requests:

| Mode | What your app receives | What happens to the target's other traffic | Choose it when |
| --- | --- | --- | --- |
| `off` | Only the link's requests. | Nothing changes. mirrord redirects and copies nothing. | You want to show your version to someone, and the link is the only way in that you need. |
| `mirror` (the default) | The link's requests, and copies of the target's traffic. | The target still answers all of it. Your app's responses to the copies are dropped. | You also want to see how your version handles the cluster's traffic, without answering it. |
| `steal` | The link's requests, the requests that match your `http_filter`, and the requests that carry your session's key. | The target answers every request that your app doesn't receive. | Your app also has to answer requests from the cluster, for example when another service calls it. |

In `mirror` mode, your app handles each copy as a real request. If that would write to a database twice, for example, use `off`.

In `steal` mode, a shared session without an `http_filter` doesn't steal the whole port, as it would without `--share`. It steals only the requests whose `baggage` header is `mirrord-session=<key>`. To steal more, add an [`http_filter`](incoming-traffic/filter-incoming-traffic.md):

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

## The port that the link opens

A link opens one port of the target, and your app has to listen on that port. The text that mirrord prints under the link names it.

By default, the link opens the container port behind port `80` of the target's Service, or behind the Service's first port when it has no port `80`. To pick another one, list it in `feature.network.incoming.ports`. If your app listens on a different port on your machine, map it with `feature.network.incoming.port_mapping`. In this example, the link opens port `8080` of the target, and the app listens on `3000`:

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

The [`share`](https://metalbear.com/mirrord/docs/config/options#root-share) option's reference has the full rule.

## What visitors see

While your app listens on the link's port, visitors see your app. WebSocket connections, such as a development server's live reload, work too.

While your app doesn't listen on that port, for example because it is still starting or restarting, visitors get a `502` error page. The page names the ports that your app does listen on, so you can tell a wrong port from an app that isn't up yet:

```
mirrord-intproxy v3.301.0: the application isn't listening on port 8080; it listens on 3000
```

Your app gets the link's host in the `Host` header. A development server that only accepts the hosts it knows, such as Vite, has to allow it. An app that builds absolute URLs, such as redirects and OAuth callbacks, can also read [the forwarding headers](../use-cases/preview-environments.md#how-it-works).

## How long the link lasts

The link lasts as long as the session, which ends soon after your app exits. Visitors then get the same "Preview not found" page as for an expired preview. Starting the session again creates a different link.

## Who can open the link

The ingress that your platform team puts in front of share-ingress decides who can open the link, such as anyone on the internet, only people on your VPN, or only people who sign in. mirrord doesn't add a login of its own. The random suffix makes a link hard to guess, but anyone who has the link and gets past the ingress can use your app.

## Limits

* `feature.copy_target` doesn't work with share links. The same goes for the targets that mirrord always copies: Jobs, CronJobs, and Deployments that are scaled to zero.
* The target has to be a workload with a Service of the same name. Label targets, targetless sessions, and serverless targets can't be shared.
* [Multi-cluster](multi-cluster.md) sessions can't be shared.
* Only `mirrord exec` and the IDE plugins can share a session. Other commands, such as `mirrord container` and `mirrord port-forward`, fail when `share` is on.

## Older versions

Share links for local sessions need at least mirrord `3.287.0`, and version `3.232.0` of the operator and the share-ingress chart. When any of the three is older than the version under [Requirements](#requirements):

* The link works only with `feature.network.incoming.mode` set to `steal`. In the other modes, `mirrord exec` exits with an error.
* The target answers visitors whenever your app doesn't, for example while your app isn't listening. The people who can open the link can then reach the target too.
