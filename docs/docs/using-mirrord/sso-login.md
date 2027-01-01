---
title: Logging in with SSO
description: Log in to the mirrord Operator through your company's identity provider, and run mirrord sessions, mirrord up and the IDE without a kubeconfig.
tags:
  - enterprise
---

# Logging in with SSO

When your team's mirrord Operator has [single sign-on](../managing-mirrord/sso.md) turned on, you log in to it through your company's identity provider instead of a kubeconfig. One login lasts 24 hours, and mirrord uses it for every command that talks to that Operator until it expires or you log out.

You need mirrord `3.292.0` or later and an Operator of version `3.239.0` or later with an Enterprise license. Your admin gives you the Operator's URL, the `sso.url` value of its Helm chart.

## Logging in

```bash
mirrord login --url https://mirrord.corp.example.com
```

mirrord opens your browser at your identity provider. Once you have signed in there, the browser shows a page saying you are logged in and the command prints who you are logged in as and until when:

```text
Logged in to mirrord.corp.example.com as dev@corp.example.com. The login is valid until 2026-11-20 09:12. mirrord uses this operator now.
```

Before the browser opens, mirrord checks the URL. An Operator without SSO, or one older than `3.239.0`, is refused with a message naming what is missing. An Operator whose license does not include SSO is refused with ``Feature `sso` requires a mirrord Enterprise plan.`` A URL that is neither an Operator nor mirrord Cloud is refused too, so a typo never sends you to a login page it should not.

If your browser does not open, the command prints the link to open by hand. The login finishes when the browser reaches mirrord's page on your machine, so both must run on the same computer.

The same command logs you in to mirrord Cloud when the URL is the Cloud's, `https://app.metalbear.com` by default. A Cloud login lives next to your Operator logins and never changes which Operator mirrord uses.

### Several Operators

You can be logged in to several Operators at once, for example production and staging. mirrord uses the one you logged in to last. To switch to another one you are still logged in to, run `mirrord login --url` with its URL again: when that login has not expired, mirrord switches without opening a browser.

```text
Logged in to staging.mirrord.corp.example.com as dev@corp.example.com already, valid until 2026-11-20 09:12. mirrord uses this operator now.
```

## Running mirrord while logged in

While a login is in use, every command that talks to the Operator goes to its URL with that login, and mirrord does not read your kubeconfig at all. That covers `mirrord exec` with every Operator feature it reaches (a target, a copied target, a profile, database branching, queue splitting), [`mirrord up`](#running-mirrord-up), the IDE extensions, listing sessions with `mirrord operator status`, and ending them with `mirrord operator session`. Your identity comes from the login, so RBAC sees your SSO user and groups, and the Operator records the session with `sso` in the `AUTH` column of `mirrord operator status`:

```text
Session ID  Target               Namespace  User                  Auth  Ports  Session Duration
8f1c...     deployment/payments  payments   dev@corp.example.com  sso          5m
```

Sessions opened through a kubeconfig show `kube` there, so an admin can tell the two apart.

A config that names a kubeconfig or a context is still accepted: mirrord warns that the setting is ignored while you are logged in and runs against the Operator. A config with `operator: false` cannot run, because without the Operator there is nothing to log in to:

```text
kube_context is ignored while logged in to mirrord.corp.example.com
```

```text
operator: false can't be used while logged in to mirrord.corp.example.com. Run mirrord logout --url https://mirrord.corp.example.com first.
```

A [MetalBear Cloud](beyond-kubernetes/metalbear-cloud.md) config selects Cloud with that same `operator: false`, so log out of the Operator before running one. With several Operator logins saved, logging out of one switches to the next, so log out of each until `mirrord whoami` shows no Operator login.

Profiles work as before: the Operator reads the `MirrordClusterProfile` or `MirrordProfile` your config names on your behalf, because only the Operator's own API is reachable through its URL. That needs an Operator of version `3.239.0` or later; with an older one, a profile fails with ``Feature `mirrord profiles served by the operator API` is not supported in mirrord operator <version>.``

Database branches work the same way: through its own API, the Operator creates, lists, watches and patches the branches your session asks for, and lists and deletes the ones `mirrord db-branches status` and `destroy` work on, once RBAC allows it for your SSO user. The Operator builds a branch from what it reads in the cluster, so creating one also needs `get` on the target workload. It also needs `get` on each ConfigMap and Secret the branch reads, the ones the target's pods use included. That needs mirrord `3.297.0` or later and an Operator of version `3.244.0` or later; with an older Operator, they fail with ``Feature `database branches served by the operator API` is not supported in mirrord operator <version>.`` With database branching off on the Operator, they fail with ``Feature `database branches served by the operator API` is not enabled on the mirrord operator.`` `mirrord db-branches connections` reads local files only and works with any Operator. An S3 branch takes its bucket only from the target's pod template, such as one of its environment variables, since the Operator copies the bucket under its own cloud identity, which RBAC does not cover.

When a branch or a preview fails, each error message shows only its first line while you are logged in. The job or pod output that follows it is left out, and someone with a kubeconfig can read it in the cluster.

If the Operator's license drops below Enterprise while you are logged in, the next command fails with ``Feature `sso` requires a mirrord Enterprise plan.`` Log out, or wait for the admin to restore the license.

Because only the Operator's API is reachable, mirrord does not read the target workload itself: the Operator resolves it, the way it does for a multi-cluster session. Two things follow from that. The `auto_mount` option is skipped with a warning, since it reads the pod spec locally, and Kafka branching is not available while logged in. A config without a namespace runs in the `default` namespace, not in the kubeconfig's.

A running session keeps its connection when the login expires, but it cannot reconnect after a network cut once the login has expired: it stops with the expiry message, and you log in again before the next run.

`mirrord queues status` and `mirrord subscribe` work while you are logged in: the Operator serves the queue splits and the event stream from its own API, once RBAC allows your SSO user to list queue splits or watch events. The chart's user roles grant the queue split read only while queue splitting is on, that is with at least one `operator.<broker>Splitting` value (for example `operator.sqsSplitting`) set to `true`; otherwise `mirrord queues status` fails with a `403` for your user.

`mirrord ui` uses the login too, from mirrord `3.294.0`: it shows the login as its only context, the namespaces and targets the Operator lists for you, and your sessions. A `mirrord login` or `mirrord logout` applies to a running `mirrord ui` without restarting it; reload the page to see the new context in its picker. Targets listed through the login come without detected ports. The config wizard's workload and port pages read workloads from the cluster, which your login does not reach: they say so and name the `mirrord logout` command that lets you use them with your kubeconfig.

`mirrord vpn` is not served through the Operator's URL yet, whether or not you have a kubeconfig: while you are logged in it prints `unable to lookup relevant configmaps to create our vpn config` and stops without starting the VPN, with a successful exit code. Log out of each Operator first, then run it with your kubeconfig.

### Picking a target

`mirrord ls` and the target pickers of the IDE extensions work while you are logged in, with no kubeconfig on the machine. The Operator lists the targets of the namespace for you, already filtered to what RBAC lets your SSO user and groups list, so the pickers show the targets you may list. A target you may `get` but not `list` does not appear there; name it in the config and the session still runs.

```bash
mirrord ls -n payments
```

The namespace picker of the IDE asks the Operator which namespaces you may list targets in, and offers those: every namespace the Operator serves where RBAC grants you `list` on targets, nothing else. Without a namespace in the config or on the command line, the listing starts in the `default` namespace, like a session does. When RBAC does not let you list targets there, the picker shows no targets until you switch to one of the namespaces it offers.

The namespace list needs an Operator of version `3.239.0` or later. With an older one, mirrord falls back to the namespaces that hold targets you may list cluster-wide, which is the current namespace alone when your roles grant you namespaces only. The pickers never fail because of the namespace list: when the Operator refuses it, for example because your user's roles predate the chart version that grants `list` on `namespaces` in the Operator's API group, the current namespace is the only one offered and the targets of that namespace are still listed.

### Running mirrord up

`mirrord up` runs the services of your `mirrord-up.yaml` through the login, with no kubeconfig on the machine. This needs mirrord `3.294.0` or later. Each service is a session of its own under your SSO user, as with `mirrord exec`. A service without `target.path` is looked up by its name among the targets the Operator lets you list in its namespace, which is `default` unless the service sets `target.namespace`.

A `context` in the up file, in a service or on the command line picks a kubeconfig context, so it has no effect while you are logged in. `mirrord up` says so once and runs every service against the Operator:

```text
kube_context is ignored while logged in to mirrord.corp.example.com
```

The run stops before any service starts when the login has expired, with the command to log in again, and when a service's `config_patch` sets `operator: false`, naming the service and the logout command.

`mirrord up` does not start the local UI while you are logged in; run `mirrord ui` on its own to see your sessions through the login. `mirrord up list` shows the Operator each service runs through instead of a context. `mirrord up init` still reads the cluster through your kubeconfig: run it before you log in, or write the up file by hand.

### Preview environments

The `mirrord preview` commands work while you are logged in, with no kubeconfig on the machine: `start`, `up`, `sync`, `status`, `logs`, `wake`, `stop` and `down`. The Operator creates, lists and deletes the preview sessions for you, after RBAC checks that your SSO user or one of your groups may do the same on the `previewsessions` resource, and that you may `get` the target workload. The Operator records you as the preview's creator. `mirrord preview down`, `mirrord preview wake` and `mirrord preview status -A` list every namespace, which needs a ClusterRoleBinding; with Roles in some namespaces only, pass `-n <namespace>` to `status` and `stop` instead. That needs mirrord `3.295.0` or later and an Operator of version `3.241.0` or later; with an older Operator, the commands fail with ``Feature `preview sessions served by the operator API` is not supported in mirrord operator <version>.``

A preview you start through a login only uses the ConfigMaps and Secrets you may read yourself. Before it creates the preview's pods, the Operator checks every ConfigMap and Secret the target's pod template names, in env variables, `envFrom`, volumes and image pull Secrets, against your RBAC, and the preview fails with the first one you may not `get`. In a multi-cluster setup from Operator `3.248.0`, a workload cluster checks this only when it checks the creator itself, see [Preview environments](../managing-mirrord/sso.md#preview-environments). The preview's pods still run as the target's ServiceAccount, like every preview:

```text
`dev@corp.example.com` created this preview and may not get Secret `payments-db` in namespace `payments`, which the target's pods use. A preview only uses ConfigMaps and Secrets its creator may read: ask your admin for a Role that grants `get` on it, or preview a target that does not use it
```

Ask your admin for a Role that grants `get` on it, then start the preview again. `mirrord preview logs` also needs `get` on `pods/log` in the namespace the preview's pods run in, the permission `kubectl logs` needs. With multi-cluster from Operator `3.248.0`, it needs it on the Primary, in the target's namespace, unless the Primary sets `creatorCheck` to `eachCluster`.

A few preview features read the cluster's own resources, which the Operator's URL does not serve. While you are logged in they stop with the logout command:

- manifest files with `--resource` or `--chart`, and `mirrord preview diff`,
- database branches in `feature.db_branches`.

```text
database branches (`feature.db_branches`) can't be used while logged in to https://mirrord.corp.example.com, which serves only the operator's API. Run mirrord logout --url https://mirrord.corp.example.com first.
```

For a service in `mirrord-up.yaml` without a `target`, `mirrord preview up` looks the workload up in the targets the Operator lists for you, in the service's namespace or in `default`. While you are logged in, every kube context in the file reaches the same Operator, so `mirrord preview down` and `mirrord preview wake` act on the key once.

## Seeing your logins

```bash
mirrord whoami
```

```text
OPERATORS
ACTIVE  URL                               ACCOUNT               EXPIRES
*       mirrord.corp.example.com          dev@corp.example.com  in 6 hours
        staging.mirrord.corp.example.com  dev@corp.example.com  expired

mirrord Cloud: dev@corp.example.com, expires in 12 hours
```

The `*` marks the Operator mirrord uses. Without an Operator login in use, the first line says so and names the kubeconfig context mirrord falls back to:

```text
No operator login in use. mirrord uses your kubeconfig context staging-eu.

mirrord Cloud: dev@corp.example.com, expires in 12 hours
```

## When a login expires

A login is valid for 24 hours from the moment you logged in, whatever your identity provider's own session length. A command that needs an expired login fails without opening a browser and tells you what to run:

```text
Your login to mirrord.corp.example.com expired. Run mirrord login --url https://mirrord.corp.example.com.
```

## Logging out

```bash
mirrord logout --url https://mirrord.corp.example.com
```

```text
Logged out of mirrord.corp.example.com. mirrord uses your kubeconfig context staging-eu.
```

Logging out removes that login from your machine. If it was the one in use, mirrord switches to the login you made most recently that has not expired, and to your kubeconfig when there is none. The same command with the Cloud URL logs you out of mirrord Cloud.

## Logging in from the IDE

The VS Code extension and the IntelliJ plugin run these commands for you, so you can log in, check your logins, and log out without a terminal.

| To | VS Code (Command Palette) | IntelliJ (mirrord menu in the toolbar) |
| --- | --- | --- |
| Log in | **mirrord: Log in to an operator** | **Log In to an Operator...** |
| See your logins | **mirrord: Show operator logins** | the first item under **Operator Login** |
| Log out | **mirrord: Log out of an operator** | **Log Out of an Operator...** |

Logging in asks for the Operator's URL and opens your browser, the same as `mirrord login --url`. In the list of logins, picking one logs in to it: mirrord switches to it while it is valid, and opens the browser when it expired.

Once the IDE has read your logins, after a session or one of these actions, it also names the login in use, for example `Logged in to mirrord.corp.example.com as dev@corp.example.com, until Fri 14:00`. VS Code shows that line in the tooltip of mirrord in the status bar, and IntelliJ as the first item under **Operator Login**.

When a session needs a login that expired, the IDE shows the message from [When a login expires](#when-a-login-expires) with a **Log in** action that logs you in to that Operator again. Start the session again once you are logged in.

## Where logins are kept

Logins are kept in `~/.mirrord/auth.json`, readable by your user only. Each entry holds the Operator URL, your account, a token the Operator issued and the time it expires. The token is useless to another Operator. The Operator's admin can end every login at once by rotating the client secret of the mirrord application at the identity provider, updating the Kubernetes Secret that holds it and restarting every Operator replica: the Operator derives the key it signs tokens with from the secret at startup, so a replica still running on the old secret keeps accepting the old tokens. After that, a command fails with the message in the table below, and `mirrord logout --url` then `mirrord login --url` gets you a new login.

## Troubleshooting

| Message | Why | What to do |
| --- | --- | --- |
| `the operator at ... does not support mirrord login yet` | The Operator predates the login flow. | Ask your admin to upgrade the Operator to `3.239.0` or later. |
| ``Feature `sso` requires a mirrord Enterprise plan.`` | The Operator's license is Teams. | Ask your admin about the Enterprise plan. |
| `... is not a mirrord operator with SSO enabled, and it is not mirrord Cloud` | The URL answered, but not as an Operator with SSO or as mirrord Cloud does. | Check the URL with your admin: it is the chart's `sso.url`. |
| `could not reach ...` | The Operator's URL is not reachable from your machine. | Check your network, VPN and the URL. |
| `the login was not approved in the browser within 5 minutes` | The browser never came back to mirrord. | Run `mirrord login --url` again and finish the sign-in. |
| The browser shows `mirrord could not complete the login` | The identity provider refused, or the login link was older than ten minutes. | Run `mirrord login --url` again. |
| `kube_context is ignored while logged in to ...` | Your config names a kubeconfig or a context, and a login is in use. | Nothing, mirrord runs against the Operator. Log out of each Operator to use the kubeconfig again. |
| `operator: false can't be used while logged in to ...` | Your config turns the Operator off while a login is in use. | Run `mirrord logout --url` with that URL, or drop `operator: false`. |
| ``Feature `sso` requires a mirrord Enterprise plan.`` while running | The Operator's license dropped below Enterprise after you logged in. | Ask your admin about the license, or log out and use your kubeconfig. |
| ``Feature `mirrord profiles served by the operator API` is not supported in mirrord operator ...`` | Your config names a profile, and the Operator predates profile reads over its URL. | Ask your admin to upgrade the Operator to `3.239.0` or later, or drop the profile. |
| The config wizard says it reads the cluster's workloads, which the login does not reach | The wizard's workload and port pages read the cluster directly. | Run the `mirrord logout --url` command it names, or write the config by hand. |
| ``Feature `database branches served by the operator API` is not supported in mirrord operator ...`` | Your config branches a database the Operator provisions, or you ran `mirrord db-branches status` or `destroy`, and the Operator predates branch databases over its URL. | Ask your admin to upgrade the Operator to `3.244.0` or later, or log out and use your kubeconfig. |
| While logged in, `mirrord db-branches status` or `destroy --all` prints `No active DB branch found`, or `destroy <name>` prints `branch not found: <name>`, though the branches exist | Your mirrord predates `3.297.0`, so it asks the Operator's URL for branches in a group the URL does not forward, and reads the not-found answer as no branches. | Upgrade mirrord to `3.297.0` or later. |
| A session that branches a database fails to start while logged in, with ``... may not read ... which the operator reads to build this branch database`` | RBAC does not let your SSO user read the target or a ConfigMap or Secret the branch reads; the message names it. | Ask your admin for `get` on the object the message names, or log out and use your kubeconfig. |
| A session with an S3 branch fails to start while logged in, with ``... an S3 branch must take its bucket from the target's pod template ...`` | Your config gives the bucket some other way than from the target, such as a value of its own, and the Operator copies a bucket under its own cloud identity. | Read the bucket from an environment variable of the target, or log out and use your kubeconfig. |
| A session that branches a database the Operator provisions fails to start while logged in, with `database branching failed` and `404 page not found` | Your mirrord predates `3.297.0`, so it creates the branch in a group the Operator's URL does not forward. | Upgrade mirrord to `3.297.0` or later. |
| ``no workload named `...` found in namespace `...` `` from `mirrord up` while logged in | The service has no `target.path`, and the Operator lists only the kinds of workloads RBAC lets your user or groups `list`, such as deployments. | Set `target.path` for the service, or ask your admin for `list` on that kind of workload in the namespace. |
| `your login to ... may not list targets in namespace "..."` from `mirrord up` | A service has no `target.path`, and RBAC does not let your user or groups list targets in its namespace. Run from a terminal, `mirrord up` prints this and offers the other namespaces you may list targets in; run from an IDE, or with no other namespace to pick, it stops here. | Set `target.path` for the service, or ask your admin for `list` on `targets` in the `operator.metalbear.co` API group in that namespace. |
| The IDE's namespace picker offers only the current namespace | Your roles predate the chart version that grants `list` on `namespaces` in the Operator's API group. | Ask your admin to upgrade the chart release to `3.239.0` or later. Until then, set the namespace in the config or with `mirrord ls -n`. |
| `the login token was not issued by this operator or has expired` before the time `mirrord whoami` shows | The Operator stopped accepting your token, for example after its client secret was rotated. `mirrord login --url` alone reuses the saved token while it has not expired. | Run `mirrord logout --url <operator-url>`, then `mirrord login --url <operator-url>`. |
| ``Feature `preview sessions served by the operator API` is not supported in mirrord operator ...`` | The Operator predates preview sessions over its URL. | Ask your admin to upgrade the Operator to `3.241.0` or later. |
| `... created this preview and may not get Secret ...` | The target's pods use a Secret or ConfigMap your user and groups may not read. | Ask your admin for a Role that grants `get` on it in that namespace. |
| `... created this preview and may not use target ... through mirrord` | Your user and groups may not start a mirrord session on the target. | Ask your admin for a Role that grants the verb the message names (`get` or `proxy`) on the `targets` name it gives, in the `operator.metalbear.co` group. In multi-cluster mode, see [Multi-cluster previews](../managing-mirrord/sso.md#multi-cluster-previews) for which cluster checks. |
| ``... `targets` named ... on this cluster, the multi-cluster primary ...`` | From Operator `3.248.0`, the multi-cluster Primary refused to create the preview, or to change its creator, its target or the namespace of its workloads: you may not start a mirrord session on the target there. | Ask your admin for a Role that grants the verb the message names (`get` or `proxy`) on that `targets` name, in the target's namespace on the Primary, which has to exist there to hold the Role. |
| `` could not ask the cluster whether ... may use target ... `` | The multi-cluster Primary could not get an answer to its check of your `targets` access, for example while its API server was busy. | Try again. When it keeps failing, ask your admin to read the Operator's log on the Primary for the cause. |
| `` ... may not get `pods/log` in namespace ... `` from `mirrord preview logs` | You may not read pod logs in the namespace the message names, on the cluster it names, if it names one. | Ask your admin for a Role that grants `get` on `pods/log` there. |
| `... can't be used while logged in to ...` from `mirrord preview` | The preview uses manifest files, `mirrord preview diff` or database branches, which read the cluster directly. | Run `mirrord logout --url` with that URL and use your kubeconfig for this preview. |
| A command fails with `403` after a login | You are logged in, but RBAC grants your user or groups nothing in that namespace. | Ask your admin to bind your group, see [Granting a group access](../managing-mirrord/sso.md#granting-a-group-access-to-a-namespace). |
