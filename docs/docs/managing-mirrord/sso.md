---
title: Single Sign-On
description: Connect the mirrord Operator to your OIDC identity provider so developers log in without a kubeconfig.
tags:
  - enterprise
---

# Single Sign-On

With single sign-on (SSO), developers log in to the mirrord Operator with your company's OpenID Connect (OIDC) identity provider, such as Okta, Microsoft Entra ID, Google Workspace or Keycloak, instead of through a kubeconfig. The Operator checks the provider's ID token itself and maps it to a Kubernetes username and groups, following the same rules as the API server's `--oidc-*` flags. Existing RoleBindings keep matching, because an SSO user has the same name an OIDC kubeconfig for the same provider would give them.

This is useful when developers have no cluster access of their own, when your clusters are reachable only through a bastion or VPN that developer machines are not on, or when you want one login for mirrord across clusters.

SSO setup needs Operator `3.235.0` or later. Older versions ignore the `sso` Helm values. The browser login developers run, `mirrord login --url`, needs Operator `3.239.0` or later, mirrord `3.292.0` or later and an Enterprise license. This page covers the setup an admin does once: registering mirrord at the identity provider, turning SSO on in the Helm chart, and granting groups access. What developers do afterwards is on [Logging in with SSO](../using-mirrord/sso-login.md).

## 1. Register mirrord at your identity provider

Create an OIDC application (sometimes called a client, an app registration or an app integration) for mirrord. You need three things from it:

- The **issuer URL**, as the provider announces it. It must serve the discovery document at `<issuer URL>/.well-known/openid-configuration`.
- The **client ID**.
- The **client secret**. Register mirrord as a confidential (web) application, so the provider issues one.

Register the Operator's callback as the application's redirect URI (also called a sign-in redirect or reply URL): `<sso.url>/apis/operator.metalbear.co/sso/callback`, for example `https://mirrord.example.com/apis/operator.metalbear.co/sso/callback`. The Operator exchanges the authorization code itself, so developers' machines never need to be registered. Grant the application the authorization code flow. The Operator sends the provider a `state` and a `nonce` and no PKCE code challenge; PKCE is used only between the mirrord CLI and the Operator.

Make sure the ID token carries the claims you want to use for usernames and groups:

- **Username**: the default claim is `sub`, which is stable but opaque. Most teams use `email` instead. When you do, the provider must mark it verified: a token whose `email_verified` claim is `false` is refused, as the API server refuses it.
- **Groups**: the provider adds a groups claim only when you ask for it. In Okta, add a `groups` claim to the ID token in the app's **Sign On** settings and add `groups` to `sso.scopes`. In Entra ID, enable **Groups claim** in **Token configuration** and leave `sso.scopes` at its default, since Entra ID refuses a `groups` scope. In Keycloak, add a **Group Membership** mapper to the client. The claim value may be a string or a list of strings.

## 2. Store the client secret

The client secret never goes into the values file. Put it in a Secret in the Operator's namespace, and point the chart at it. Read the secret into a variable first, so characters like `$` or `&` in it reach the Secret unchanged:

```bash
read -rs CLIENT_SECRET
kubectl create secret generic mirrord-sso -n mirrord --from-literal=clientSecret="$CLIENT_SECRET"
```

## 3. Turn SSO on in the Helm chart

```yaml
sso:
  enabled: true
  url: https://mirrord.example.com
  issuerUrl: https://login.example.com/oauth2/default
  clientId: 0oa1b2c3d4e5f6g7h8i9
  clientSecretRef:
    name: mirrord-sso
    key: clientSecret
  usernameClaim: email
  groupsClaim: groups
  groupsPrefix: "oidc:"
  ingress:
    className: nginx
    tlsSecret: mirrord-example-com-tls
```

| Value | API server flag | What it does |
| --- | --- | --- |
| `url` | | The HTTPS URL developers reach the Operator at. The chart creates an Ingress for its host. Required. |
| `issuerUrl` | `--oidc-issuer-url` | The provider's issuer URL. The Operator refuses tokens from any other issuer. Required. |
| `clientId` | `--oidc-client-id` | The client ID of the mirrord application. The Operator refuses tokens issued for any other audience. Required. |
| `clientSecretRef` | | Name and key of the Secret holding the client secret. Required. |
| `usernameClaim` | `--oidc-username-claim` | Claim that becomes the Kubernetes username. Default `sub`. |
| `usernamePrefix` | `--oidc-username-prefix` | Prefix put in front of the username. See [Usernames and groups](#usernames-and-groups). |
| `groupsClaim` | `--oidc-groups-claim` | Claim that holds the user's groups. Without it, SSO users have no groups beyond `system:authenticated`. |
| `groupsPrefix` | `--oidc-groups-prefix` | Prefix put in front of every group. |
| `scopes` | | Scopes `mirrord login` asks the provider for, space-separated. Default `openid email profile`. Add `groups` for Okta. |
| `ingress` | | The Ingress for the host in `url`. `tlsSecret` is required while it is enabled. Set `enabled: false` to route the host yourself. |

`helm install` and `helm upgrade` fail when `sso.enabled` is `true` and a required value is empty, naming the value to set.

### Exposing the URL

The chart's Ingress sends the `/apis/operator.metalbear.co/` path of the host in `sso.url` to the Operator Service on the Operator's own HTTPS port, the one the API server also uses. Only that path is forwarded: the Operator's admission webhook and health endpoint stay inside the cluster. The login routes live under that path too, at `/apis/operator.metalbear.co/sso/`, so one Ingress rule serves both the login and the API. The Operator keeps terminating TLS with the certificate in `tls.secret`, so the Ingress controller has to speak HTTPS to the backend. The chart sets the ingress-nginx annotation for that, `nginx.ingress.kubernetes.io/backend-protocol: "HTTPS"`, by default in `sso.ingress.annotations`; replace it with your controller's equivalent if you use another one. `tlsSecret` names the certificate the Ingress serves the host with and is required while the Ingress is enabled, so the login never travels over plain HTTP. Point the host's DNS record at the Ingress.

If you use the Gateway API, a cloud load balancer or a service mesh instead, set `sso.ingress.enabled: false` and route the host to the `mirrord-operator` Service on port `443` (the `operator.port` value) over HTTPS yourself. Forward the `/apis/operator.metalbear.co/` path only.

The Operator tells the two paths apart by the client certificate the API server presents, not by the route. A request arriving through the SSO URL is accepted only with a login token the Operator issued at the end of `mirrord login`, or a valid ID token from your provider; any `X-Remote-User` or `X-Remote-Group` header it carries is dropped. A login token is valid for 24 hours and carries the username and groups the ID token mapped to at login time, as the API server freezes an ID token's groups for its lifetime. Rotating the client secret ends every `mirrord login` at once, once the Kubernetes Secret holds the new value and every Operator replica has restarted (an ID token presented directly stays valid until it expires): the key that signs login tokens derives from the secret at startup, so a replica still running on the old one keeps accepting the old tokens. Developers then run `mirrord logout --url` before `mirrord login --url`, because `mirrord login` reuses a saved token until it expires. The Operator then asks the cluster's RBAC, with a `SubjectAccessReview`, whether that user may perform the request, the same check the API server does before it forwards a kubectl call to the Operator. A user without a matching RoleBinding gets a `403`.

## Usernames and groups

The Operator builds the Kubernetes username and groups exactly as the API server does for an OIDC kubeconfig with the same settings:

| Setting | Resulting name |
| --- | --- |
| `usernameClaim: sub`, no `usernamePrefix` | `<issuerUrl>#<sub>`, for example `https://login.example.com/oauth2/default#00u1a2b3c4` |
| `usernameClaim: email`, no `usernamePrefix` | the email as is, for example `jim@example.com` |
| any claim with `usernamePrefix: "oidc:"` | `oidc:<claim value>` |
| any claim with `usernamePrefix: "-"` | the claim value as is |
| `groupsClaim: groups`, no `groupsPrefix` | each group as is, for example `platform-team` |
| `groupsClaim: groups`, `groupsPrefix: "oidc:"` | `oidc:platform-team` |

Every SSO user is also in the `system:authenticated` group, as every logged-in Kubernetes user is.

If your clusters already authenticate kubectl users against the same provider, copy the API server's `--oidc-*` flag values into the matching `sso` values and the RoleBindings you have match SSO users without changes.

Names that start with `system:` are reserved by Kubernetes and refused. If a claim can produce one, set `usernamePrefix` or `groupsPrefix`.

## Granting a group access to a namespace

RBAC for SSO users is the same as for any Kubernetes user. See [How do I configure Role Based Access Control](security.md#how-do-i-configure-role-based-access-control-for-mirrord-for-teams) for the roles the chart creates. To let everyone in the `platform-team` group run mirrord on targets in the `staging` namespace, with the `groupsPrefix: "oidc:"` from the example above:

1. Bind the group to the cluster-wide `mirrord-operator-user-basic` ClusterRole, which grants what every mirrord user needs regardless of namespace:

   ```yaml
   apiVersion: rbac.authorization.k8s.io/v1
   kind: ClusterRoleBinding
   metadata:
     name: mirrord-platform-team
   subjects:
   - kind: Group
     name: oidc:platform-team
     apiGroup: rbac.authorization.k8s.io
   roleRef:
     kind: ClusterRole
     name: mirrord-operator-user-basic
     apiGroup: rbac.authorization.k8s.io
   ```

2. Add `staging` to the chart's `roleNamespaces` value, so the chart creates the namespaced `mirrord-operator-user` Role there, and bind the group to it:

   ```yaml
   apiVersion: rbac.authorization.k8s.io/v1
   kind: RoleBinding
   metadata:
     name: mirrord-platform-team
     namespace: staging
   subjects:
   - kind: Group
     name: oidc:platform-team
     apiGroup: rbac.authorization.k8s.io
   roleRef:
     kind: Role
     name: mirrord-operator-user
     apiGroup: rbac.authorization.k8s.io
   ```

To grant a group every namespace instead, bind it to the `mirrord-operator-user` ClusterRole, as in the [RBAC examples](security.md#how-do-i-configure-role-based-access-control-for-mirrord-for-teams). Users still need `get` on the workloads they target, the same as without SSO.

A logged-in CLI reaches database branches through the Operator's own API, as `branchdatabases` in the `operator.metalbear.co` group. From mirrord CLI `3.300.0` with Operator `3.248.0`, a CLI with a kubeconfig creates the branches of a session through that API too, so that the Operator records who created each one, and it doesn't fall back to the direct path when the Operator refuses; `mirrord db-branches status` and the TUI still list branches in `dbs.mirrord.metalbear.co` directly, and `mirrord db-branches destroy` still deletes them there. The Operator serves a request only when RBAC allows its verb on `branchdatabases` in both groups, that one and `dbs.mirrord.metalbear.co`, and then acts on the branch with its own account.

From Operator `3.244.0`, the chart grants this resource in the `mirrord-operator-user` and `mirrord-operator-ci` ClusterRoles and in every per-namespace Role that `roleNamespaces` creates, next to the same resource in `dbs.mirrord.metalbear.co`. `mirrord-operator-user-basic` carries neither rule. Like the `dbs.mirrord.metalbear.co` rule, it is granted only while database branching is on, that is when at least one database engine's `operator.<engine>Branching` value (for example `operator.pgBranching`; `operator.kafkaBranching` does not count) is `true`.

If you bind your own roles instead, give every user who branches, logged in or not, both rules in every namespace where they create, list or destroy branches:

```yaml
- apiGroups:
    - dbs.mirrord.metalbear.co
  resources:
    - branchdatabases
  verbs:
    - get
    - list
    - create
    - watch
    - delete
    - patch
- apiGroups:
    - operator.metalbear.co
  resources:
    - branchdatabases
  verbs:
    - get
    - list
    - create
    - watch
    - delete
    - patch
```

`mirrord db-branches status -A` lists branches across every namespace, which RBAC checks cluster-wide, so it needs `list` on both resources in a ClusterRole bound with a ClusterRoleBinding; a RoleBinding never satisfies a cluster-wide check. `mirrord db-branches destroy -A --all` and `destroy -A <names>` list the same way and then delete each branch in its own namespace, so they also need `delete` on both resources in every namespace that holds the branches.

A role that grants every resource in `operator.metalbear.co` covers only the second rule, so its users still need the `dbs.mirrord.metalbear.co` one.

The Operator builds a branch with its own permissions, so before it creates one for an SSO user, it checks that the user may `get` the target workload. The same goes for each ConfigMap and Secret the target's pod template or the branch names. The chart's user roles grant none of these, so give them where SSO users branch. When a multi-cluster primary builds branches on another cluster, in another namespace than the request names, the user also needs `create` on `branchdatabases` in that namespace there. That cluster is the default cluster, or with [`dbBranches.location: target-cluster`](../using-mirrord/multi-cluster.md#where-branches-are-built) one that has the branch's target.

That primary reads the target on the cluster that builds the branch, with the role the member chart gives it. A Job or CronJob target needs the Operator chart `3.244.0` or later on that member, with a branching flag on there.

## Preview environments

From Operator `3.241.0` and mirrord `3.295.0`, every `mirrord preview` command reaches preview sessions through the Operator's own API, whether the developer logs in through SSO or uses a kubeconfig. An older mirrord still writes the `PreviewSession` resource directly. From Operator `3.245.0`, the Operator's admission webhook records the user who created such a session, over any owner the request names, so the checks below run for its previews too. Under a chart older than `3.248.0`, an Operator from `3.248.0` registers that webhook so that writes go through while the Operator can't answer, and such a session then keeps the owner it names, checked on every cluster. A caller who may `create` `mirrordclustersessions` cluster-wide (the Operator, a multi-cluster primary or a cluster admin) keeps the owner it names, and becomes the owner when it names none: that verb decides whose RBAC a preview is checked against. A user who edits a preview's spec becomes its owner. Anyone but those callers is refused a create that carries a label or annotation only the Operator writes for the multi-cluster sync, and an edit that adds one or changes its value. The sync generation stamp is the one exception to the value check. A workload with `.container.` in its name cannot be previewed, since no `targets` name can scope it alone.

The chart's `mirrord-operator-user` roles grant the rule below on the Operator's API. A custom role that gives developers preview environments needs this rule next to its `previewsessions` rule in the `preview.mirrord.metalbear.co` group, because the Kubernetes API authorizes the Operator's API on its own:

```yaml
- apiGroups:
  - operator.metalbear.co
  resources:
  - previewsessions
  verbs:
  - create
  - delete
  - get
  - list
  - watch
```

The Operator builds a preview's pods with its own permissions, from the target's pod template. First it checks the developer who created the preview against their RBAC, and fails the preview with the first permission they lack:

1. `get` and `proxy` on the target in the `targets` resource of the `operator.metalbear.co` group, the permissions any mirrord session on the target needs. A Role that scopes either verb to some targets by name, as in [How do I limit user access to a specific target?](security.md#how-do-i-limit-user-access-to-a-specific-target), scopes previews the same way.
2. `get` on the target workload, which the Operator also asks before any mirrord session on it. For a label target that is `list` on pods, for a Service target `list` on pods as well, since the Operator reads the template from the pods it selects, and for a preview without a target `get` on its namespace, which a Role in that namespace can grant (`resources: ["namespaces"]`, `verbs: ["get"]`). An Argo Rollout that takes its template from another object through `workloadRef` also needs `get` on that Deployment, ReplicaSet, StatefulSet or PodTemplate.
3. `get` on every ConfigMap and Secret the template names, in env variables, `envFrom`, volumes and image pull Secrets.

From Operator `3.245.0` this holds for every creator: developers logged in through SSO, developers with a kubeconfig, and CI identities bound to the `mirrord-operator-ci` role. Before, only SSO developers were checked, on the workload and on ConfigMaps and Secrets, and a preview created directly was not checked at all. The chart's `mirrord-operator-user` and `mirrord-operator-ci` roles grant only the first. The workload `get` comes from your own roles, as it does for every mirrord session, and so does the third: to let a group or a CI identity preview a workload that reads a Secret, grant it `get` on that Secret in its namespace. The pods run as the target's ServiceAccount, as every preview does, so they reach what that account may reach. Through SSO, a developer also needs `get` on `pods/log` for `mirrord preview logs`, and cannot use database branches or `--resource` manifests in a preview. The check runs when the Operator prepares the preview's pods: at the start, after an Operator restart, and when a mirrord session that paused the preview ends. It does not run on a wake, so a binding revoked later keeps working for a running preview until one of those. On GKE, a creator whose reads come only from IAM, with no Kubernetes RoleBinding, passes the check when the preview starts and fails at the next of those reruns, because the sign-in details GKE checks an IAM grant with expire within minutes. With multi-cluster, a Primary's checks at its start and 10 minutes later are such reruns too. So grant preview creators their reads through RoleBindings. With multi-cluster, see [Multi-cluster previews](#multi-cluster-previews) for which cluster checks.

### Multi-cluster previews

With multi-cluster previews, the chart's `operator.multiCluster.preview.creatorCheck` says which cluster checks the creator. Each cluster reads its own value. The creator check needs Operator `3.245.0` or later on the Primary and on every workload cluster: an older Primary does not record the creator of a preview created directly, and an older workload cluster checks only creators logged in through SSO.

- With `primary`, the default from Operator chart `3.248.0`, the Primary decides, as a single cluster does for a mirrord session. It refuses the create unless the creator may `get` and `proxy` the target in `targets` in the target's namespace on the Primary, which has to exist there to hold the Role.
- The Primary checks again when an edit changes the preview's creator, its target or the namespace of its workloads, and records each check on the preview. An edit whose creator or target fails is refused.
- A workload cluster set to `primary` runs a copy that carries the Primary's record without checking the creator. So a developer who may use a target can preview it there even when its pods read ConfigMaps or Secrets they may not `get`.
- A Primary that is also the [Default cluster](../using-mirrord/multi-cluster.md#default-cluster) runs the pods of its own preview the same way when the preview carries its record.
- A workload cluster set to `eachCluster` checks steps 1 to 3 against its own RBAC for every copy, one that only runs the preview's queue split included, so bind the developer's group there. It checks the user name the Primary's API server gave the creator, so when the clusters authenticate users differently, bind that name or one of its groups.
- A Primary set to `eachCluster` records nothing. It removes every record on its previews when it starts, 10 minutes after that, and at a later spec or Operator write, so every workload cluster checks the creator itself.
- A workload cluster also checks every copy itself when it runs an Operator older than `3.248.0`, or an Operator `3.248.0` under an older chart, and when the Primary does.
- A preview created before the Primary's upgrade carries no record, so every cluster checks its creator until the Primary records its check. It records it at an update its webhook sees: a spec change, or an Operator-written key added or changed, such as the list of clusters it copies to. A status edit does not record it.

A binding revoked on the Primary keeps working for the copies that carry its record, until the Primary's next start or its pass 10 minutes later removes the record. A Primary on `primary` checks the creator of every preview that carries a record again when it starts and 10 minutes after that. It removes the record when the creator fails, and keeps it while the check gets no answer, an authorizer that fails to decide included. Each copy on a cluster set to `primary`, or on a Primary that is also the Default cluster, whose record goes starts again and checks the creator against its own cluster's RBAC. With `primary`, where creators are usually bound on the Primary only, that copy then fails unless the creator is bound on its workload cluster. To revoke access, remove the creator's binding on every cluster that grants it.

To upgrade a multi-cluster fleet to `3.248.0`:

1. Grant each preview creator `get` and `proxy` on `targets` in the target's namespace on the Primary, or the upgraded Primary refuses their creates.
2. To keep the ConfigMap and Secret checks of `3.245.0` to `3.247.0` on every cluster, set `creatorCheck` to `eachCluster` on the Primary in the same upgrade.
3. Upgrade the Primary first. One older than `3.239.0` copies a preview as it is, record included, and one from `3.239.0` to `3.247.0` accepts a record a developer writes.
4. Then upgrade the workload clusters in any order. A workload cluster trusts only a record that names the Primary's preview its copy came from, which a Primary older than `3.248.0` never writes.

To switch a running Primary to `eachCluster` later, bind the creators on the workload clusters first: each running copy starts again when its record goes, and fails where its creator has no binding.

A Primary from `3.239.0` to `3.247.0` accepts a record a developer writes on a preview, and an upgraded Primary's copies trust it until its start check removes it. A developer can also write one when they create a preview, so blocking `update` and `patch` does not close that gap: upgrade such a Primary first, and the start check covers what was written before.

`mirrord preview logs` follows the Primary's value: with `primary` it checks `pods/log` on the Primary only, with `eachCluster`, or on a Primary older than `3.248.0`, on every cluster that holds a copy of the preview, and refuses the request when one of them denies it. With `eachCluster`, that check needs the Operator chart `3.241.0` or later on every member cluster. From Operator `3.247.0`, on a primary that is not the Default cluster, the developer also needs `create` on `previewsessions` in the target's namespace on the primary, see [Access Control](../using-mirrord/multi-cluster.md#access-control).

From Operator `3.245.0`, on a multi-cluster Primary that is not the [Default cluster](../using-mirrord/multi-cluster.md#default-cluster), which is always so with `managementOnly: true`, the chart default, the `pods/log` check of `mirrord preview logs` also covers developers with a kubeconfig and CI jobs with the `mirrord-operator-ci` role. There mirrord keeps previews in the Operator's namespace, and the pods run in the target's. With `creatorCheck: primary`, the default from Operator `3.248.0`, the Primary checks that the caller may `get` `pods/log` in the target's namespace on the Primary, which has to exist there to hold a RoleBinding. With `eachCluster`, and on `3.245.0` to `3.247.0`, every cluster that holds a copy of the preview, a cluster that only runs its queue split included, checks it, and one refusal fails the whole command, so grant it on every workload cluster. The check uses the user name and groups the Primary knows the caller by, so where the workload clusters check, a binding to a group there, such as `system:authenticated` or `system:serviceaccounts:staging`, grants it too. For a CI ServiceAccount, see the Role and RoleBinding in [Cluster Access for CI](https://metalbear.com/mirrord/docs/guides/ci-and-preview-environments/preview-environments-in-ci#cluster-access-for-ci).

The `pods/log` check runs on every `mirrord preview logs` read, not only when the preview starts. Without the grant, `mirrord preview logs` fails with `` ... may not get `pods/log` in namespace ... ``, and `mirrord preview start` prints no pod output when a preview fails. On a Primary that is its own Default cluster, previews stay in the target's namespace, and only SSO callers get the `pods/log` check.

From Operator `3.252.0` on the Primary, and `3.244.0` or later on every workload cluster, a failed preview that runs on another cluster leaves no pod output in the Primary's `PreviewSession`. Its status has no `failureLogs`. Its failure message is the first line, which says why the preview failed, for example the container and its exit code, and a pointer to `mirrord preview logs`, which prints the rest. On an earlier Primary, anyone with a kubeconfig who may `get`, `list` or `watch` that `PreviewSession` can read the output in it, and `previews` and `previews/wake` return the end of it to SSO callers too. After the upgrade, the Primary removes the output from the previews it still syncs.

The cluster that runs the preview keeps the output until the preview is deleted. This includes a Primary that runs the preview itself, where the failure message can also quote a replica on another cluster. On that cluster, give access to `previewsessions`, `previews`, `previews/logs`, `previews/sync` and `previews/wake` only to people who may read the pods' logs. The `mirrord-operator-user` and `mirrord-operator-ci` roles of its chart have that access, and so does every per-namespace Role that `roleNamespaces` creates.

## Sessions and seats

From Operator `3.236.0`, an SSO login is the same person as a kubeconfig login with the same Kubernetes username, everywhere mirrord names or counts users:

- `mirrord operator status` and the session list show the SSO username as the session's Kubernetes user.
- The cloud dashboard shows it too, under the same conditions as any username: identity sharing on for the operator's API key and `cloud.anonymizeData` not set to `true` (see [Cloud Setup](dashboard/cloud.md#new-customers-set-up-the-cloud-dashboard)). With identity sharing off, SSO sessions show anonymized like every other session. The [license server dashboard](dashboard/license-server.md) shows it as it shows every username.
- With seat tracking by **Kubernetes user** (see [Licensing](licensing.md#what-counts-as-a-seat)), a developer who uses a kubeconfig on one day and SSO on the next takes one seat, as long as both give the same username. For that, set `usernameClaim` and `usernamePrefix` to produce the name the kubeconfig produces, as in [Usernames and groups](#usernames-and-groups).
- With seat tracking by **client machine**, the default, the seat follows the mirrord credentials on the developer's machine as before, whichever login they use.

Each session records how its developer authenticated, in the `authMethod` field of the `MirrordClusterSession` resource: `kube` for a kubeconfig, `sso` for an SSO login. `kubectl get mirrordclustersessions -o wide` shows it in the `AUTH` column.

## Checking the setup

Log in as a developer would, with the same URL as `sso.url`:

```bash
mirrord login --url https://mirrord.example.com
mirrord whoami
```

`mirrord login` names what is missing before the browser opens: an Operator without SSO, a license without it, or a URL that is not the Operator's. A browser page starting with `mirrord could not complete the login` names what the identity provider or the Operator refused, for example a redirect URI the provider does not know, an issuer or audience that does not match the values, a missing username claim, or a name in the reserved `system:` space. A `403` on a command after the login names the user, verb and resource that RBAC denied; check the RoleBindings against that username and the groups your provider puts in the ID token, with the prefixes from `usernamePrefix` and `groupsPrefix` applied (see [Usernames and groups](#usernames-and-groups)). The account `mirrord whoami` shows is the email when the provider sends one, which is the Kubernetes username only with `usernameClaim: email` and no prefix; with the default `usernameClaim: sub` the RoleBinding subject is `<issuerUrl>#<sub>`. A `503` means the Operator could not reach the provider's discovery document, token endpoint or signing keys from inside the cluster; check egress from the Operator pod to the issuer URL. The Operator's log has the same reasons at `debug` level.

You can also check the API with an ID token issued for mirrord's client ID, obtained from the provider in any other way:

```bash
curl -H "Authorization: Bearer $ID_TOKEN" https://mirrord.example.com/apis/operator.metalbear.co/v1/mirrordoperators/operator
```

A valid token for a user with the RBAC above returns the Operator status. A refused one returns a `401` with a message that starts with `SSO login refused:` and names the reason.
