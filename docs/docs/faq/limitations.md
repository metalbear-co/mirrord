---
title: Limitations
date: 2020-11-16T12:59:39.000Z
lastmod: 2020-11-16T12:59:39.000Z
draft: false
images: []
menu:
  docs:
    parent: faq
weight: 120
toc: true
tags:
  - oss
  - team
  - enterprise
description: "Which languages, Kubernetes versions, and cluster setups mirrord supports, and where it does not work yet."
---

# Limitations

## What frameworks/languages does mirrord support?

mirrord works by [hooking libc](https://metalbear.com/blog/mirrord-internals-hooking-libc-functions-in-rust-and-fixing-bugs/), so it should work with any language/framework that uses libc (vast majority).

This includes: Rust, Node, Python, Java, Kotlin, Ruby, and others (most languages use libc).

mirrord also supports [Go](https://metalbear.com/blog/hooking-go-from-rust-hitchhikers-guide-to-the-go-laxy/), which doesn't use libc

## Which Kubernetes versions does mirrord support?

mirrord supports Kubernetes `1.22` or later. For the node requirements, see [Cluster Requirements](../getting-started/install-mirrord.md#cluster-requirements).

Some features need a newer version:

| Feature | Minimum Kubernetes version |
| --- | --- |
| Agent as an [ephemeral container](https://metalbear.com/mirrord/docs/config/options#agent-ephemeral) | `1.23` |
| AppArmor profile for the agent ([`agent.security_context`](https://metalbear.com/mirrord/docs/config/options#agent-security_context)) | `1.30` |
| [Queue splitting](../sharing-the-cluster/queue-splitting.md) | `1.30` |
| [Multi-cluster](../using-mirrord/multi-cluster-setup.md#prerequisites) | `1.30` on the Primary cluster |
| [Multi-cluster preview replicas](../using-mirrord/multi-cluster-setup.md#preview-environment-replicas) with database branching | `1.29` on the workload clusters |
| [Syncing local code to a preview environment](../use-cases/preview-environments-code-sync.md) | `1.29` on the API server and the nodes |
| [Copy-on-write database branching](../sharing-the-cluster/db-branching.md#copy-on-write-branches) | `1.24` |

## Does mirrord support clusters with a service mesh like Istio or Linkerd?

Yes, mirrord works exactly the same way with and without a service mesh installed.

## Does mirrord support OpenShift?

Yes, mirrord works with OpenShift. However, OpenShift usually ships with a default security policy that doesn't let mirrord create pods. To fix this, you would need to tweak your `scc` settings - more information [here](https://docs.openshift.com/container-platform/3.11/admin_guide/manage_scc.html). If you'd rather keep the default security policies, we recommend trying out [mirrord for Teams](../managing-mirrord/operator.md).

## Does mirrord support clusters that Argo CD manages?

Yes. Argo CD reverts only the fields that Git sets. Steal, mirror, and [preview environments](../use-cases/preview-environments.md) do not change these fields, so they need no Argo CD changes. These features can conflict with Argo CD:

- **[`copy_target`](../using-mirrord/copy-target.md) with `scale_down`** sets the replicas of the target to 0. With self-heal, Argo CD sets them back.
- **[Queue splitting](../sharing-the-cluster/queue-splitting.md) with KEDA.** With `operator.manageKedaScaledObjects`, the operator changes the triggers of the `ScaledObject`. If Argo CD deploys the `ScaledObject` and tracks it by annotation, the operator does not change it unless you set `operator.applicationPauseAutoSync`, so KEDA can scale the workload down while the split runs. With label tracking and without this value, the operator changes the triggers anyway, and Argo CD keeps syncing the Application until the split ends.
- **`copy_target` with label tracking.** The copied pod gets the labels of the target's pod template and has no owner. With label tracking, Argo CD can prune the copied pod, and the session fails with `copied pod is being deleted`. Use annotation tracking, the default in Argo CD 3.0 and later.

For `scale_down` and KEDA, set `operator.applicationPauseAutoSync: true` in the operator Helm values. During the session, the operator turns off automated sync on the Applications that deploy the workload, and on their parent Applications. It turns automated sync back on when the session ends. Git changes to those Applications wait until then.

{% hint style="warning" %}
If the operator runs with `namespaced: true`, add the Argo CD namespace to `allowedNamespaces`. Otherwise the operator cannot find the Applications.
{% endhint %}

If an ApplicationSet generates the Application, its controller resets `syncPolicy` and removes the annotations that store the pause state. Tell the controller to ignore `syncPolicy` and to keep the annotations:

```yaml
apiVersion: argoproj.io/v1alpha1
kind: ApplicationSet
metadata:
  name: staging
  namespace: argocd
spec:
  preservedFields:
    annotations:
      - operator.metalbear.co/suspended_by
      - operator.metalbear.co/stashed_automated
  ignoreApplicationDifferences:
    - jsonPointers:
        - /spec/syncPolicy
  # generators and template as before
```

Add `ignoreDifferences` only when Argo CD shows a field as OutOfSync. For example, queue splitting adds the `kube.kubernetes.io/restartedAt` annotation to the pod template to restart old pods.

To give each pull request a preview environment with an ApplicationSet, see [Argo CD](https://metalbear.com/mirrord/docs/guides/ci-and-preview-environments/argo-cd).

## Does mirrord support Teleport, Tailscale, or other secure cluster access tools?

Yes, and there's nothing to configure.

mirrord reaches your cluster entirely through the Kubernetes API, using the same kubeconfig `kubectl` uses. That covers everything it does: the [mirrord Operator](../managing-mirrord/operator.md) is exposed as a Kubernetes APIService, and the connection to the [mirrord agent](../reference/architecture.md#mirrord-agent) runs over Kubernetes port forwarding. mirrord never opens a network path of its own.

If `kubectl` works through your access provider, mirrord works through it too. Customers run mirrord behind Teleport and Tailscale today.

## Does mirrord support binaries that are statically compiled? (Linux)

No, mirrord needs to be able to leverage dynamic linking in order to work. This means static binaries are not supported.

To check a binary, you can use the `file <FILE_NAME>` command - dynamically linked binaries will look like this:

```bash
marvin@heart-of-gold:~$ file /usr/bin/ls
/usr/bin/ls: ELF 64-bit LSB pie executable, x86-64, version 1 (SYSV), dynamically linked, interpreter /lib64/ld-linux-x86-64.so.2, BuildID[sha1]=36b86f957a1be53733633d184c3a3354f3fc7b12, for GNU/Linux 3.2.0, stripped
```

And static binaries will look like this:

```bash
marvin@heart-of-gold:~/MetalBear$ file some_static_binary 
some_static_binary: ELF 64-bit LSB executable, x86-64, version 1 (GNU/Linux), statically linked, BuildID[sha1]=2e1eda62d5f755377435c009e856cd7b9836734e, for GNU/Linux 3.2.0, not stripped
```

Sometimes, Go is statically compiled by default, so it's important to check and compile dynamically if necessary. See [this section in Common Issues](../troubleshooting/common-issues.md#ive-run-my-program-with-mirrord-but-it-seems-to-have-no-effect) for more info.
