---
title: "DB Branching"
description: "How to use mirrord to spin up an isolated DB branch for safe development and testing DB migrations"
date: 2025-08-31T00:00:00+03:00
lastmod: 2025-08-31T00:00:00+03:00
draft: false
menu:
  docs:
    parent: "using-mirrord"
toc: true
tags: ["team", "enterprise"]
---
# DB Branching

{% hint style="info" %}
This feature is available to users on the Team and Enterprise pricing plans.
{% endhint %}

The `db_branches` feature in mirrord lets developers spin up an isolated DB branch that mirrors the remote DB, while running safely in isolation. This allows schema changes, migrations, and experiments without impacting teammates or shared environments.
The supported database engines are listed under [Choose Your Database](#choose-your-database) below.

**When is this useful?**

1. **Running schema migrations safely**  
    Developers can test migrations and schema changes without risking corruption of the remote databases.

2. **Experimenting locally**  
    Developers get a branch of the remote DB connected to their local app automatically - no admin setup required.

3. **Collaborating with teammates**  
    If a branch already exists (with the same ID), mirrord reuses it. Developers can share branches as needed.

4. **Validating AI-generated database changes**
    If your AI coding agents need to generate migrations or schema updates, DB branching provides a safe environment to test those changes without risking the shared environment.

## Choose Your Database

Copy modes, version requirements, [branch location](#branch-location), and engine-specific behavior differ per database.
Pick yours to see the full guide:

| Database | Config `type` | Branch location |
| --- | --- | --- |
| [ClickHouse](db-branching/clickhouse.md) | `"clickhouse"` | Remote (k8s) |
| [CockroachDB](db-branching/cockroachdb.md) | `"cockroachdb"` | Remote (k8s) |
| [DynamoDB](db-branching/dynamodb.md) | `"dynamodb"` | Remote (k8s) |
| [Google Spanner](db-branching/spanner.md) | `"spanner"` | Remote (k8s) |
| [MariaDB](db-branching/mariadb.md) | `"mariadb"` | Remote (k8s) |
| [MongoDB](db-branching/mongodb.md) | `"mongodb"` | Remote (k8s) |
| [MSSQL](db-branching/mssql.md) | `"mssql"` | Remote (k8s) |
| [MySQL](db-branching/mysql.md) | `"mysql"` | Remote (k8s) |
| [PostgreSQL](db-branching/postgresql.md) | `"pg"` | Remote (k8s) |
| [Redis](db-branching/redis.md) | `"redis"` | Remote (k8s) or local |
| [S3](db-branching/s3.md) | `"s3"` | Remote (provider) |
| [turbopuffer](db-branching/turbopuffer.md) | `"turbopuffer"` | Remote (provider) |
| [Generic](db-branching/generic.md) (any other service, using your own image) | `"generic"` | Remote (k8s) |

### Branch Location

DB branches can live in various locations, depending on the exact database engine:

1. **Remote (k8s)**  
    Temporary Pod in the same Kubernetes cluster as the session's target.

2. **Local**  
    Container runtime on the developer's machine.

3. **Remote (provider)**  
    Your account with the database provider, for example your AWS account for Amazon S3.

### Network Access to the Source

The `"schema"` and `"all"` copy modes read from the source database, so the branch Pod must be able to reach it. The `"empty"` copy mode copies no schema or data, but some engines still connect to the source when the branch is created. Allow that traffic when you plan Kubernetes NetworkPolicies:

| Database | Connects to the source in `"empty"` mode |
| --- | --- |
| MySQL, MariaDB | Yes. Reads the source server's settings and accounts. |
| PostgreSQL, MSSQL | Yes. Waits for the source to accept connections. |
| ClickHouse | Yes. Waits for the source to accept connections. |
| MongoDB, Redis, DynamoDB, CockroachDB, Google Spanner | No. |

## Prerequisites

Before you start, make sure you have:  
1. The minimum operator, mirrord CLI, and operator Helm chart versions for your database engine, with the engine's branching value enabled in the chart. The exact versions are listed at the top of each database page above.  
2. Your local application is using environment variables or Kubernetes Secrets to store DB connection strings or individual connection parameters.  
3. mirrord installed and working.  

## Configuring `db_branches`
Developers define branches in their `mirrord.json`:
```json
{
  "feature": {
    "db_branches": [
      {
        "id": "users-mysql-db",             // Optional
        "location": "remote",               // Optional, default is "remote", Available options [remote | local]
        "type": "mysql",                    // See "Choose Your Database" above for supported values
        "version": "8.4",
        "name": "users-database-name",      // Optional
        "ttl_secs": 60,                     // Optional, mutually exclusive with `ttl_mins`
        "creation_timeout_secs": 20,        // Optional, Defaults to 60 if not specified
        "connection": {
          "url": "DATABASE_URL"
        },
        "copy": {
          "mode": "empty"                   // Defaults to "empty" if not specified
        }
      }
    ]
  }
}
```

MySQL `8.4` is the default from operator `3.232.0`. On an older operator, a branch pinned to `8.4` can fail or leave the source user without its login - see the MySQL page's [Limits](db-branching/mysql.md#limits).

### Key Fields

| Field | Description |
| --- | --- |
| `id` | When reused, mirrord reattaches to the same branch as long as the time-to-live (TTL) has not expired. This allows multiple sessions to share the same database branch. To prevent accidental reuse of another user's branch, it is recommended to assign a unique value (for example, a UUID) as the identifier. Give two entries of the same type their own `id`s: from mirrord CLI `3.267.0`, entries that would be the same branch make mirrord refuse to start the session. All `generic` entries count as one type. This field is not used for `local` instances and has no effect on branch selection or reuse. |
| `location` | Supported values are `remote` and `local`. The default is `remote`. See the [Choose Your Database](#choose-your-database) table for per-engine support. |
| `type` | The database engine to branch. See the [Choose Your Database](#choose-your-database) table for supported values. |
| `version` | Database engine version, used as the tag on the operator's default image (or the registry an admin configured for this engine). Mutually exclusive with `image`. Does not apply to branches created in your account with the provider. |
| `image` | Full image reference for the branch container, including the tag (for example `registry.example.com/postgresql:15-partman`). Overrides the operator's default image and any admin-configured registry entirely. Mutually exclusive with `version`, since the tag is part of the reference. Cluster admins can restrict which images are accepted - see [Restricting Branch Images](#restricting-branch-images). For `generic` branches the image is required and lives in the same field - see the [Generic](db-branching/generic.md) page. Does not apply to branches created in your account with the provider. |
| `profile` | Name of a branch config profile the cluster admin defined for this engine. Selects which pod settings the branch runs with - image registry, pull secrets, TLS mode, resources. When omitted, the operator's default settings apply. See [Branch Config Profiles](#branch-config-profiles). Does not apply to branches created in your account with the provider. |
| `namespace` | When `true`, the branch runs in its own namespace (`mirrord-<key>` by default), instead of the target's namespace. Branches started under the same session `key` and operator namespace pattern share it. Needs the operator Helm chart value `operator.dbBranchNamespaces`. See [A Namespace per Key](#a-namespace-per-key). Does not apply to branches created in your account with the provider. |
| `name` | Remote database name to clone, the override URL uses `name` so the connection URL looks like .../dbname. If name is ommited, the override URL just points to the database server; the application must select the DB manually in that case. For Redis, `name` is the database **index** Redis uses to select a logical database rather than a name, so it must be a valid non-negative number. If omitted, it defaults to index `0`. Does not apply to branches created in your account with the provider. |
| `ttl_secs` / `ttl_mins` | Override for branch time-to-live (TTL), expressed in seconds or minutes. The two fields are mutually exclusive — set whichever is more convenient. The default is 5 minutes. |
| `connection` | Describes how to locate the source database connection details. Supports a full connection URL or individual connection parameters. See [Connection Modes](db-branching/connection.md) for details. For DynamoDB, `connection` names the env var that holds the DynamoDB endpoint, usually `AWS_ENDPOINT_URL_DYNAMODB`. See [DynamoDB](db-branching/dynamodb.md#connection). |
| `copy.mode` | Allows developers to control how the database is cloned when creating a branch. Available modes and filtering options differ per engine - see the Copy Modes section on your [database's page](#choose-your-database). Some engines connect to the source even in `"empty"` mode; see [Network Access to the Source](#network-access-to-the-source). |
| `copy.dump_args` | (MySQL, MariaDB & PostgreSQL only) Customize the arguments passed to `mysqldump`, `mariadb-dump`, or `pg_dump`. See [MySQL](db-branching/mysql.md#custom-dump-arguments), [MariaDB](db-branching/mariadb.md#custom-dump-arguments), or [PostgreSQL](db-branching/postgresql.md#custom-dump-arguments) for details. |
| `creation_timeout_secs` | Override for branch creation timeout, in seconds. If the branch isn't ready within this time, the mirrord session fails and returns a timeout error, except while a [copy-on-write](#copy-on-write-branches) branch waits for its snapshot to be built or pulled: the CLI keeps waiting meanwhile, and once that wait ends, the timeout starts over for the rest of the start. Use this field to avoid hanging operations when branch creation takes too long or fails. The default is 60 seconds. Unrecoverable pod failures (for example a bad image reference stuck in `ImagePullBackOff`) fail the branch immediately with the underlying error instead of waiting for this timeout. With operator `3.247.1` or newer, so does a branch whose pod the namespace's ResourceQuota can never admit; see [ResourceQuota refusals](#resourcequota-refusals). |
| `iam_auth` | Optional IAM authentication for AWS RDS or GCP Cloud SQL. See [IAM Authentication](db-branching/iam-authentication.md) for details. For DynamoDB, `iam_auth` is **required** when using copy mode `all`, since DynamoDB has no password-based auth. |
| `local.port` | Currently only for Local Redis. Sessions that use the same port share a single local Redis database. When a new session starts on that port, it creates a new database instance that replaces the existing one. |
| `migrations` | (MySQL, MariaDB, CockroachDB, PostgreSQL, MSSQL & ClickHouse only) Automatically run schema migrations on the branch so it comes up with the schema your code expects. See [Schema Migrations](db-branching/migrations.md) for details. |
| `additional_databases` | (PostgreSQL only) More databases from the same source server, copied into the same branch pod, each with its own optional `connection` and `copy`. See [Several Databases in One Branch](db-branching/postgresql.md#several-databases-in-one-branch). |

### Custom Branch Image

By default, mirrord runs each branch on the operator's built-in image for that engine (optionally pointed at an admin-configured registry). Setting `image` on a branch overrides that with a full image reference you supply, including the tag:

```json
{
  "feature": {
    "db_branches": [
      {
        "type": "pg",
        "image": "registry.example.com/postgresql:15-partman",
        "connection": {
          "url": "DATABASE_URL"
        }
      }
    ]
  }
}
```

This is useful when your service depends on a database image that differs from the stock one - e.g. a Postgres build with extra extensions. `image` and `version` are mutually exclusive: the tag is already part of the image reference.

The same image is used for the branch's main container and for the init container that seeds it, so it must be able to run the engine and its client tools (for example `pg_dump`/`psql` for PostgreSQL).

With mirrord operator `3.216.0` or later, the branch pod pulls the image with the target's `imagePullSecrets`, as well as any set in the operator's branch config.

## Restricting Branch Images

Cluster admins can restrict which images are accepted, per database engine, with the `allowedImages` list in the operator's Helm values. Each entry is a glob pattern where `*` matches any substring:

```yaml
operator:
  pgBranchConfig:
    dbPod:
      allowedImages:
        - "registry.example.com/postgresql:*"
        - "docker.io/library/postgres:*"
```

A branch whose `image` matches no pattern is rejected and the session fails with an error. When `allowedImages` is **absent**, all images are allowed - restricting is an explicit, opt-in choice per cluster and engine. A [copy-on-write](#copy-on-write-branches) branch is the exception: one with its own `image` fails unless `allowedImages` is set and lists it. Each engine has its own `<engine>BranchConfig` block (`pgBranchConfig`, `mysqlBranchConfig`, `genericBranchConfig`, and so on); the list only affects branches that supply a custom `image`, so branches that rely on the default image are always allowed.

To block branching for specific databases or copy modes, use the [db branching policy](policies.md#db-branching-policy).

## Branch Pod Labels and Annotations

Cluster admins can put labels and annotations on every branch pod of an engine with `dbPod.labels` and `dbPod.annotations` in the operator's Helm values. This is useful when a cluster-wide tool reads pod metadata - for example Karpenter, which otherwise deletes a branch pod while it consolidates an underutilized node, ending the session's database mid-run:

```yaml
operator:
  pgBranchConfig:
    dbPod:
      annotations:
        karpenter.sh/do-not-disrupt: "true"
      labels:
        team: platform
```

The operator puts them on the branch database pod and, from operator 3.219.0 on, on the pods of the branch's [schema migration](db-branching/migrations.md) and copy Jobs, so the whole branch falls under the same rules; earlier versions set them on the database pod only. Each engine has its own `<engine>BranchConfig` block, and a [profile](#branch-config-profiles) is a complete `dbPod`, so set them again in each profile that needs them. Only branches created after the change pick them up.

## Reaching a Branch From Another Cluster

Apps in a cluster that isn't connected to the branch's cluster in a [multi-cluster setup](../using-mirrord/multi-cluster.md#database-branching-in-multi-cluster) can use a branch through a Service of your own in front of the branch pod, such as an internal load balancer that the other cluster reaches over your network. Connected clusters don't need it: sessions run from the branch's cluster, and [previews on another cluster](../using-mirrord/multi-cluster.md#previews-with-a-branch-on-another-cluster) reach the branch through the operators.

Every branch pod carries the label `db-owner-name`, set to the name of its branch resource. Among the pods the operator creates, only the branch pod carries it, so a Service that selects it reaches that branch's pod and not the pods of the branch's copy and migration Jobs. Don't set `db-owner-name` in `dbPod.labels`. The name comes from the branch's `type`, `id`, and target namespace (for PostgreSQL, `additional_databases` can change it too). So with mirrord CLI `3.267.0` or later and operator `3.150.0` or later on the branch's cluster, a branch created again for the same `id` gets the same name, and the Service reaches the new branch without a change. Use it for branches in the target's namespace: with [`namespace: true`](#a-namespace-per-key), the operator deletes the branch's namespace, and a Service in it, soon after the last branch there is gone.

Run these steps on the cluster where the branch pod runs. In a multi-cluster setup, that's the Default cluster, unless the Primary's chart sets [`dbBranches.location`](../using-mirrord/multi-cluster.md#where-branches-are-built) to `target-cluster`.

1. Start a session with a fixed `id`, so the branch exists. For [branches defined on the workload](#branches-defined-on-the-workload), the id includes the session key, so use a fixed `key`.
2. Find the branch's name. The pod runs in the target's namespace:

    ```bash
    kubectl get branchdatabases.dbs.mirrord.metalbear.co -n <target-namespace> -l mirrord-branch-id=<id> \
      -o 'custom-columns=NAME:.metadata.name,DATABASES:.spec.postgresOptions.additionalDatabases[*].name'
    ```

    For PostgreSQL branches in a session's own `db_branches`, sessions with the same `id` but different `additional_databases` get different branches, so the list can hold several. Pick the row whose `DATABASES` match your session's `additional_databases`. `<none>` is the branch without them. When two rows show the same databases, compare their `spec.postgresOptions` with `-o yaml`.

3. Create the Service in the target's namespace, with every port the apps use. Most engines serve one port. ClickHouse also serves HTTP on `8123`, CockroachDB its console on `8080`, and the Spanner emulator REST on `9020`. Write the Service yourself rather than with `kubectl expose pod`, which copies the pod's labels onto the Service. Operators `3.220.0` to `3.246.0` can then send sessions to that Service instead of the branch's own. For example, an internal Network Load Balancer on EKS with the AWS Load Balancer Controller:

    ```yaml
    apiVersion: v1
    kind: Service
    metadata:
      name: orders-db-branch
      namespace: <target-namespace>
      annotations:
        service.beta.kubernetes.io/aws-load-balancer-type: external
        service.beta.kubernetes.io/aws-load-balancer-nlb-target-type: ip
        service.beta.kubernetes.io/aws-load-balancer-scheme: internal
    spec:
      type: LoadBalancer
      loadBalancerSourceRanges:
        - 10.20.0.0/16 # the other cluster's addresses
      selector:
        db-owner-name: mirrord-pg-branch-070081bc40967ac9
      ports:
        - port: 5432
          targetPort: 5432
    ```

    On GKE, the annotation for an internal load balancer is `networking.gke.io/load-balancer-type: "Internal"`.

4. Point the apps in the other cluster at the load balancer's address, for example with `feature.env.override` in their mirrord config, and leave this database out of their `db_branches`, or they get a branch of their own. A [`mirrord preview up`](../use-cases/preview-environments.md#how-each-preview-is-set-up) preview of a single workload gets the branches of its `MirrordSplitConfig` even without `db_branches`. So does a `mirrord up` service in `split` or `mirror` mode, or whose mode sets `db_branching`. Set `feature.db_branches` in their `config_patch` to `[]`, or to the ids of the other entries. They connect with the same credentials as a session on the branch: `mirrord exec -f mirrord.json -- env` with the branch's config runs a short session on the branch and prints the variables its app connects with, when the branch's connection is set through environment variables.

Keep in mind:

- Connections through the Service don't keep the branch alive. The branch is deleted once no session uses it and its TTL has passed. Keep a session on it running, or create the branch with a longer `ttl_secs` or `ttl_mins` (`ttlSecs` on the `MirrordSplitConfig` entry for branches defined on the workload): the TTL is read when the branch is created. Operators before `3.156.0` cap it at 15 minutes.
- A branch created again for the same `id` is a new branch. What was written to the deleted branch is gone.
- The branch holds your data, and its database's admin login is the same on every branch, so the network is what keeps others out. Limit who can reach the load balancer, for example with `loadBalancerSourceRanges`. A branch uses TLS only when its `dbPod` or a [profile](#branch-config-profiles) sets it up, so encrypt the link between the clusters, or set up TLS for the branch.
- Only branches with a pod in the cluster can be reached this way, not branches in your account with the provider or on the developer's machine. Redis branches with `"cluster": true` don't work either: cluster clients connect to the pod address the branch announces, which the other cluster can't reach.

## Branch Pod Scheduling

Cluster admins can decide where branch pods run with `dbPod.tolerations`, `dbPod.nodeSelector` and `dbPod.affinity` in the operator's Helm values. They take the same shapes as the fields of a pod spec. This is useful when every node in the cluster carries a taint - for example on EKS with Karpenter, where each NodePool is tainted `NoSchedule`. Without a matching toleration the branch pod never gets a node, stays `Pending` with `node(s) had untolerated taint(s)`, and the session fails with `operator operation timed out: database branching`:

```yaml
operator:
  pgBranchConfig:
    dbPod:
      tolerations:
        - key: workload
          operator: Equal
          value: dev
          effect: NoSchedule
      nodeSelector:
        karpenter.sh/nodepool: dev-pool
      affinity:
        nodeAffinity:
          requiredDuringSchedulingIgnoredDuringExecution:
            nodeSelectorTerms:
              - matchExpressions:
                  - key: kubernetes.io/arch
                    operator: In
                    values: ["amd64"]
```

The operator puts all three on the branch database pod and on the pods of the branch's [schema migration](db-branching/migrations.md) and copy Jobs, so a Job pod is never the one left `Pending` while the database pod runs. As with labels and annotations, each engine has its own `<engine>BranchConfig` block, a [profile](#branch-config-profiles) is a complete `dbPod` that needs its own copy, and only branches created after the change pick them up.

{% hint style="info" %}
`dbPod.tolerations`, `nodeSelector` and `affinity` require operator and Helm chart `3.230.0` or later. Earlier operators log `branch config contains a key the operator does not recognize; it has no effect` for them and schedule branch pods without any of the three.
{% endhint %}

## Branch Pod Security

The containers that run the operator's image in a branch pod, the `copy-binary` init container and the Redis, DynamoDB and Spanner setup containers, run as non-root, without privilege escalation, with every capability dropped, the `RuntimeDefault` seccomp profile and a read-only root filesystem. They run as the operator image's user, uid 1000, unless the pod's security context names another. MSSQL's mssql-tools containers get the same settings except `runAsNonRoot`, and run as their image's user. The database image and the images of migration and copy Jobs keep their own defaults.

To run branches in a namespace that enforces the `restricted` Pod Security Standard, cluster admins set the rest with `dbPod.podSecurityContext` and `dbPod.securityContext` in the operator's Helm values. They take the same shapes as the fields of a pod spec:

* `podSecurityContext` goes on the branch database pod and on the pods of its migration and copy Jobs. On the branch pod it is laid over the context the engine sets for its data volume (an `fsGroup` on MSSQL and DynamoDB); a Job pod gets the admin's context alone.
* `securityContext` goes on every container of those pods, init containers and sidecars included, laid over each container's own.

A field you set wins, and a field you leave unset keeps the operator's value; objects such as `capabilities` and `seccompProfile` are replaced whole. An `fsGroup` without `fsGroupChangePolicy` gets `OnRootMismatch`. The operator's own containers keep their `runAsNonRoot`: a pod-level `runAsUser: 0` leaves them on uid 1000, while a container-level `runAsUser: 0` also needs `runAsNonRoot: false`.

For PostgreSQL, whose `postgres` user is uid and gid 999, so the branch can run as it from the start:

```yaml
operator:
  pgBranchConfig:
    dbPod:
      podSecurityContext:
        runAsUser: 999
        runAsGroup: 999
        runAsNonRoot: true
        fsGroup: 999
        # Only for the `liquibase/liquibase` image: see below.
        supplementalGroups: [1001]
        seccompProfile:
          type: RuntimeDefault
      securityContext:
        allowPrivilegeEscalation: false
        capabilities:
          drop: ["ALL"]
```

Migration Jobs get the same pod context, so the migration container runs as uid 999 too. From operator `3.248.0`, the default Flyway and Liquibase images work as it. The `liquibase/liquibase` image, the Liquibase default before `3.248.0` and what a registry mirror of it still serves after, keeps its install in a directory only its own group, 1001, can read, so it needs `supplementalGroups: [1001]`. A migration image of your own has to work as uid 999.

Other engines need their image's own uid:

* **MSSQL:** set `podSecurityContext.runAsUser: 10001`, the `mssql` user of the SQL Server image, with `runAsNonRoot: true`, and add `NET_BIND_SERVICE` back after dropping `ALL` in `securityContext`: SQL Server fails to start without it. The mssql-tools containers then run as uid 10001 too. The operator sets no `runAsNonRoot` on them: the default mssql-tools image follows the operator's version, but one set with the `MSSQL_TOOLS_IMAGE` variable in `operator.extraEnv` may be an older image that runs as root.
* **CockroachDB:** the operator mounts [source TLS](db-branching/cockroachdb.md#source-tls-and-mutual-tls) files readable by root only, so a non-root branch needs an `fsGroup` to read them. That works for a CA certificate alone, but a branch whose source TLS uses a client key can't run under the `restricted` standard yet: the `fsGroup` makes the key group-readable, which the `cockroach` CLI refuses.

`readOnlyRootFilesystem: true` breaks PostgreSQL, which writes its socket to `/run/postgresql`, and migration Jobs that unpack an archive into `/tmp/migrations`.

As with scheduling, each engine has its own `<engine>BranchConfig` block, and only branches created after the change pick the settings up. A [profile](#branch-config-profiles) that leaves either field out inherits it whole from the default `dbPod`. A profile that sets it replaces it whole: the field-by-field rule above is only between these settings and the operator's own, so a profile that sets only `fsGroup` loses the default's `runAsNonRoot` and `seccompProfile`, and a `restricted` namespace rejects its pods.

{% hint style="info" %}
`dbPod.podSecurityContext` and `securityContext`, and the hardened operator containers, require operator and Helm chart `3.240.0` or later. Earlier operators don't apply the two fields. From `3.201.0` on, they log `branch config contains a key the operator does not recognize; it has no effect` for them in the default `dbPod` and fail branches whose profile sets them; before `3.201.0`, they ignore them silently.
{% endhint %}

## A Namespace per Key

By default, a branch pod runs in the same namespace as the session's target. Setting `namespace: true` on a branch runs it in a namespace of its own instead, named after the session key: `mirrord-<key>` by default. This is useful when you want everything a developer's session created in one place, to see it, to put a quota on it, or to clean it up in one go.

```json
{
  "key": "alice-checkout",
  "feature": {
    "db_branches": [
      {
        "type": "pg",
        "namespace": true,
        "connection": {
          "url": "DATABASE_URL"
        }
      }
    ]
  }
}
```

With the default operator namespace pattern, the branch runs in the namespace `mirrord-alice-checkout`. The operator creates the namespace when the first branch needs it, and deletes it a few minutes after its last branch is gone. Branches started under the same key and operator namespace pattern share that namespace, whichever target they branch.

A few things to know:

- Set `key` explicitly. Without one, mirrord generates a new key for every run, and with it a new namespace.
- **Reusing an existing branch does not change its namespace.** If you reuse an explicit `id` created under another key, the branch stays in the original key’s namespace, and mirrord displays a warning. For example, a branch created under `alice` remains in `mirrord-alice` when reused under `bob`. Switching `namespace` on or off for an existing branch fails. To change its placement, use a new `id`, or destroy the existing branch and recreate it; destroying it deletes its branch data.
- A key with characters a namespace name cannot hold (uppercase letters, `_`, a long key) gets a cleaned-up name with a short hash at the end.
- The branch's `BranchDatabase` resource stays in the target's namespace, so `mirrord db-branches -n <target namespace>` still lists it. Only the branch pod, its Service, storage and Jobs move.
- The branch pod reads the Secrets, ConfigMaps and service account of the target's namespace. The operator copies the ones it uses into the key's namespace, and resolves the source's short Service names (for example `postgres:5432`) in the target's namespace.
- Cloud workload identity (GKE Workload Identity, AWS IRSA, EKS Pod Identity) is bound to a namespace. If the branch uses [IAM authentication](db-branching/iam-authentication.md) or a secret manager source, bind the service account in the generated branch namespaces too.
- If the generated namespace already exists and the operator did not create it, the branch fails instead of running there.
- Network policies that only let the target's namespace reach the source database have to allow the key's namespace as well.

Cluster admins enable this in the operator Helm chart:

```yaml
operator:
  dbBranchNamespaces: true
  dbBranchNamespacePattern: "mirrord-{{key}}"
```

Set `operator.dbBranchNamespacePattern` to `"t-{{key}}"` to create `t-alice-checkout` for key `alice-checkout`. The pattern must contain exactly one `{{key}}` placeholder, with at most 53 lowercase letters, digits, or hyphens around it. For example, `"{{key}}-test"` is also supported. Invalid key characters are replaced and long names shortened, with a hash suffix to distinguish keys.

Changing the pattern applies to new branches. Existing branches retain their recorded namespace, including when reused or restarted. While old and new branches coexist, the same key can therefore have branches in namespaces from both patterns. Keep any workload identity bindings and network policies for the old namespaces until those branches are gone.

This lets the operator create, list and delete namespaces. It only deletes namespaces it created, which carry the label `operator.metalbear.co/db-branch-namespace: "true"`. The setting has no effect on an operator installed with `namespaced: true`. Without it, a session that sets `namespace: true` fails with an error naming the missing feature.

## Branch Storage

By default, each branch stores its database on its own PersistentVolumeClaims: one for the data directory and one for staging the dump during the copy, 20Gi each. The claims are provisioned with the cluster's default StorageClass when the branch is created and deleted together with it, so branching a large database does not depend on how much spare disk the node happens to have.

On clusters without a default StorageClass, branches automatically fall back to node-local `emptyDir` volumes, capped at 1Gi for data and 100Mi for the dump.

### Pod replacement

A branch pod can be deleted out from under a branch: a Karpenter consolidation, a node drain, an eviction under memory pressure. Branch pods have no controller, so `kubectl drain` evicts them only with `--force`. When the branch's data lives on its PersistentVolumeClaim (the default), the operator starts a new pod on that claim, so a PostgreSQL, MySQL, MariaDB, ClickHouse or MongoDB branch keeps everything written to it and comes back `Ready` on a new pod. A [copy-on-write](#copy-on-write-branches) branch is the exception: its clone lives on one node, so it survives a pod deletion but not losing that node: a branch whose node is removed (consolidation, scale-down) fails, and one whose node is drained waits for the node to be uncordoned, and is deleted like any other pending branch once its `ttl_secs` runs out first. A branch whose pod stops on its own, rather than being shut down by the node, while that node is shutting down (`NotReady`, being deleted, or tainted for shutdown or scale-down) waits up to about five minutes for the node: it fails with a message saying the node is gone if the node is removed, and otherwise with the pod's own failure. A branch with `migrations` fails instead when a run that was going, or set, while the pod was being replaced fails, and with an operator older than `3.242.0` also when a set had already failed on it ([Schema Migrations](db-branching/migrations.md#how-it-works)). A branch on node-local `emptyDir` storage (a cluster without a default StorageClass, or an explicit `emptyDir` opt-out) loses its data with the pod and is marked `Failed` instead.

From operator `3.252.0`, the new pod does not copy the source again, so the branch comes back even while the source is down. The source is still copied again, and must be up, when an admin set `dbPod.initVolume`, and when a branch lost its pod before the operator was upgraded to that version. A branch is marked `Failed` instead when it loses its pod during its first copy, since its volume holds only part of the data, or when an admin moved its data to another volume (`dbPod.volume` or `dbPod.storage`) before its pod was replaced.

Sessions reach such a branch through a per-branch Service rather than the pod's address, so a session attached before the replacement stays attached and finds the branch at the same address once it is `Ready`. Branches that cannot be rebuilt (below) keep the pod's address, which reaches every port the image serves. Open database connections do not survive the pod: the application has to reconnect or retry, as it would after any database restart.

Engines whose setup copies the source again on every start (Redis, DynamoDB, CockroachDB, MSSQL, Spanner) and generic branches cannot be rebuilt without losing what the branch holds, so such a branch is marked `Failed` with the reason, and a new session creates a fresh one.

### ResourceQuota refusals

Branch pods and claims count against the namespace's ResourceQuota like any other. With operator `3.247.1` or newer, a refusal plays out by whether waiting can help:

| The quota | A new branch | A running branch whose pod is replaced |
| --- | --- | --- |
| can never admit the pod: it asks for more than the quota allows, lacks requests or limits the quota asks for, or no quota covers a resource or a scope, such as a PriorityClass | fails at once with the quota's refusal and what to ask an admin | keeps trying, and the operator logs the refusal at `WARN` every 30 minutes until an admin changes the quota |
| is full of other pods | waits until some of them end, with the refusal on its `Ready` condition, and fails with it if its `ttl_secs` runs out first | keeps trying until there is room, and the operator logs the refusal at `WARN` every 30 minutes |
| can never admit a claim, or is full of claims | fails at once with the refusal and what to ask an admin. Older operators failed it too, but retried a refusal for a scope no quota covers until the TTL | fails at once, when the claim has to be made again |

If `creation_timeout_secs` runs out while a new branch waits, mirrord `3.295.0` or newer prints the quota's refusal with the timeout. If the branch's `ttl_secs` runs out first, the branch fails with the refusal, and the CLI prints it. The failed branch is deleted a minute later. With mirrord `3.256.0` or newer, a rerun with the same branch ID within that minute stops with the failure and the command that destroys the branch. After that minute, a rerun starts a new branch. A branch that fails at once stays until its `ttl_secs` runs out, so destroy it to rerun with the same ID sooner.

If the pod gets room but the branch's Service then fails, for example under a full `services` quota, the `Ready` condition shows the Service's failure instead of the refusal. Such a branch is deleted when its `ttl_secs` runs out, without failing first. A Service refused on a branch whose pod got in without a wait leaves no reason on the branch, which stays unstarted until its TTL.

A waiting branch keeps the first refusal for the whole wait. After an admin raises the quota it names, or raises it too little, the CLI still prints that quota and its old amounts.

The clone claim of a [copy-on-write](#copy-on-write-branches) branch fails on a quota's refusal. A refusal for a scope no quota covers is the exception: the claim is tried again until the branch's TTL.

While a replacement pod waits, sessions that reuse the branch cannot connect. A `Ready` branch with no session attached is deleted at its TTL, which ends the wait.

A branch still `Pending` whose pod is gone waits for a replacement only when its volumes can rebuild the pod. That is a copy-on-write branch whose pod is deleted while it pulls its snapshot, or a branch whose earlier replacement has not come back yet. Such a branch waits on any refusal without showing it, since its `Ready` condition keeps its earlier reason, such as the snapshot pull. It is deleted at its TTL without failing, even with sessions attached.

A plain new branch whose pod is lost before it is first ready fails at once, since there is nothing to rebuild the pod from. So does a branch whose engine cannot rebuild from its volumes.

A quota created moments before the branch starts may first answer that its usage is not counted yet. The pod or claim refused that way is tried again until the quota controller counts the usage, and then the quota's real answer applies. If the quota controller can't count at all, the branch keeps trying until its TTL deletes it, with no reason on the branch. The clone claim of a copy-on-write branch fails instead.

The table does not cover the pods of Jobs that run in the branch's namespace. When the quota refuses one, nothing names the refusal on the branch:

- A [migration](db-branching/migrations.md) Job on a new branch: the branch stays Pending until the Job runs or its TTL runs out. mirrord `3.295.0` or newer times out with ``branch database `<name>` is not ready: waiting for the branch database pod to become ready``, and older CLIs with no reason.
- A migration Job on a reused branch: the branch stays `Ready`, and the session that changed its migrations fails at its timeout.
- The copy Job of a generic branch: the session fails at its timeout, the branch after the copy deadline (`dbPod.copyDeadlineSecs`, an hour by default) with "copy job did not finish". It keeps its pod and room in the quota for its TTL after that, unless you destroy it.

In the migration line, `<name>` is the BranchDatabase resource's name (such as `mirrord-pg-branch-070081bc40967ac9`), not the id in your config.

The Job's events hold the refusal: `kubectl describe job <job> -n <namespace>`. The `mirrord-operator-user` role cannot read Jobs, so ask an admin if your own roles don't either.

### Upgrading from older versions

{% hint style="warning" %}
Since operator `3.194.0`, per-branch PVCs are the default; older versions always ran branches on node-local `emptyDir` volumes. Upgrading needs **no config change**, and every explicit setting keeps its meaning. On clusters **without a default StorageClass**, branches keep running on `emptyDir` exactly as before (the operator logs a warning). Note that PVCs are provisioned storage: each branch now requests 20Gi for data and 20Gi for dump staging by default, billed by your cloud until the branch is deleted - tune the sizes below if that is too much.
{% endhint %}

| | Before | After |
| --- | --- | --- |
| Data volume | Node disk (`emptyDir`), 1Gi cap | Own PVC per branch; `databasePodVolumeLimit` if set, else 20Gi |
| Dump staging | Node disk (`emptyDir`), 100Mi cap | Own PVC per branch; `initPodVolumeLimit` if set, else 20Gi |
| Default memory limit | 512Mi | 2Gi |
| Cluster without a default StorageClass | n/a | Same `emptyDir` behavior as before, warning in the operator log |
| Explicit `dbPod.volume` / `initVolume` | Used as given | Unchanged - still overrides everything |

Sizing a branch for a large database used to mean raising the `emptyDir` caps and hoping the branch lands on a node with that much spare disk:

```yaml
# Before: caps on node-local scratch space, shared with everything on the node.
operator:
  dbBranching:
    initPodVolumeLimit: "1Gi"
    databasePodVolumeLimit: "50Gi"
```

Now the branch gets its own disk of the requested size, on any node:

```yaml
# After: provisioned per branch, deleted with it.
operator:
  dbBranching:
    databasePvcSize: "50Gi"
    initPvcSize: "50Gi"
```

The old `initPodVolumeLimit` / `databasePodVolumeLimit` values keep working after the upgrade: on the PVC path they size the claims (so a cluster tuned for 50Gi databases gets 50Gi PVCs, not the 20Gi default), and on `emptyDir` - the `kind: "emptyDir"` opt-out below, or the automatic fallback - they stay the size caps they always were. The new `databasePvcSize` / `initPvcSize` win when both are set.

### Tuning storage

Cluster admins can tune the storage per engine in the operator's Helm values:

```yaml
operator:
  dbBranching:
    # Cluster-wide default PVC sizes, per branch.
    databasePvcSize: "50Gi"
    initPvcSize: "50Gi"
  pgBranchConfig:
    dbPod:
      storage:
        # "pvc" (default) or "emptyDir".
        kind: "pvc"
        # Unset means the cluster's default StorageClass.
        storageClassName: "fast-ssd"
        # Per-engine overrides of the sizes above.
        dataSize: "100Gi"
        initSize: "100Gi"
```

To keep an engine's branches on node-local storage instead, opt out with `emptyDir`; the volumes are then capped by the `operator.dbBranching` limits:

```yaml
operator:
  dbBranching:
    # emptyDir caps: only used when branches run on emptyDir.
    initPodVolumeLimit: "100Mi"
    databasePodVolumeLimit: "1Gi"
  pgBranchConfig:
    dbPod:
      storage:
        kind: "emptyDir"
```

Setting `storageClassName` to a class that does not exist fails the branch with an error naming the fix, rather than leaving it stuck. An explicit `dbPod.volume` overrides the `storage` block entirely. The dump staged on the init volume is roughly the size of the copied data, so size both volumes for the database you branch.

Copying a large database also needs memory: the branch container's default memory limit is 2Gi, and admins can raise it per engine with `<engine>BranchConfig.dbPod.resources`.

### Copy-on-write branches

Copying a large source into every branch takes as long as the copy does, each time, and every branch stores its own full copy. With copy-on-write branching, the first branch of a configuration copies the source into a snapshot instead, and every later branch with the same configuration starts on a copy-on-write clone of it, within seconds on a node that already holds the snapshot. A clone shares the snapshot's data and only stores what the branch changes; migrations still run on each branch.

Branches in one namespace share a snapshot when everything that decides what they copy is the same: the engine and its version or image, the copy settings (`mode`, `items`, dump arguments), the source and its credentials, roles, the branch pod's settings that reach its containers (such as `dbServerArgs`), the pod's and its containers' security contexts, the contents of the Secrets and ConfigMaps it mounts (such as source TLS files), the service account, and the operator version. A different copy filter, source or credential gets a snapshot of its own. mirrord policies are not part of that: every branch is checked against the policies that apply to it, with the sources its snapshot was copied from, and a branch they block fails without a snapshot of its own. The namespace that counts is the target's, where the branch is created: branches of different targets' namespaces never share a snapshot, while branches that run in their own [namespace per key](#a-namespace-per-key) share one when they target the same namespace. Copy-on-write branching supports PostgreSQL, MySQL, MariaDB, MongoDB and ClickHouse. For MySQL, MariaDB, MongoDB and ClickHouse, the branch image must start through the official image's entrypoint (`docker-entrypoint.sh`, or `/entrypoint.sh` for ClickHouse): a snapshot build runs it to seed the data and stops it before the server starts serving. A branch image that starts another way works without `cow`, and fails its snapshot build with it. With `cow`, the branch container runs that entrypoint with the official image's default command (`mysqld` or `mariadbd`, `mongod`), so flags that a custom image sets in its own `CMD` are not applied: pass them in `dbServerArgs`.

It needs:

* Kubernetes 1.24 or newer.
* A cluster that admits privileged pods on the labelled nodes: the snapshot driver runs privileged, which rules out EKS Fargate and GKE Autopilot.
* Nodes with the `dm_thin_pool` kernel module and a raw block device the snapshot driver can own entirely, such as a local NVMe disk (`cowDbBranching.storage.device`), labelled for the operator to use. If the nodes run LVM themselves, it must be lvm2 2.03.12 or newer. On a test cluster without a spare disk, `cowDbBranching.storage.loopFile` names a sparse file under `cowDbBranching.hostDir` (`/var/lib/mirrord-cow`) to use instead, `cowDbBranching.storage.loopSize` (20Gi) in size; it is not meant for production data.
* An S3 bucket, or an S3-compatible one, that holds the snapshots. The operator writes, reads and deletes there (`s3:PutObject`, `s3:GetObject`, `s3:DeleteObject` and `s3:ListBucket`) through its own AWS credentials (for example an IRSA role on the operator's service account), or through an access key in the Secret `cowDbBranching.store.operatorCredentialsSecret` names (keys `accessKeyId` and `secretAccessKey`). The nodes only read (`s3:GetObject` and `s3:ListBucket`), through the `mirrord-cow-csi` service account, which `cowDbBranching.serviceAccount.annotations` gives an identity, such as a read-only IRSA role, or through a read-only key passed in `cowDbBranching.store.driverEnv`. Set an S3-compatible store's endpoint in `cowDbBranching.store.endpoint`. Snapshot builds look its host up in the branch's source namespace first, so the operator does not start with a host that namespace could answer for: a name of one or two labels, a Service port's name `<port>.<tcp|udp|sctp>.<service>`, or any name with a label `any` or `*`. IP addresses and names ending in a dot are accepted; for a store in the cluster, use `<service>.<namespace>.svc.cluster.local`. The same holds for an endpoint the operator's AWS environment or profile sets when `cowDbBranching.store.endpoint` is unset, such as an `AWS_ENDPOINT_URL` set for queue splitting: set `cowDbBranching.store.endpoint` to override it. Set the bucket's region in `cowDbBranching.store.region`. Neither the endpoint nor the region affects the operator's other AWS clients. On a bucket with versioning, deleting an object keeps it as a noncurrent version, so add a lifecycle rule that expires noncurrent versions, or deleted snapshots keep taking space. If a rule deletes a ready snapshot's objects, the next branch of its configuration builds the snapshot again, branches already running on it keep their clones, and branches still waiting for a node to pull it fail. The same happens when a node's pull finds one of the objects missing, shorter than the build wrote it, or corrupt: the branches waiting for that pull fail at once, and the next branch builds the snapshot again.
* Operator 3.243.0 and operator Helm chart 3.243.0 or newer, and mirrord 3.295.0 or newer on developer machines: older CLIs stop waiting for the first branch of a configuration after `creation_timeout_secs`, while its snapshot is still building.
* Branching turned on for at least one of those engines (`operator.pgBranching`, `operator.mysqlBranching`, `operator.mariadbBranching`, `operator.mongodbBranching` or `operator.clickhouseBranching`): the chart refuses `cowDbBranching` without one. `cow` is set per engine, in its `<db>BranchConfig.dbPod`, and other engines ignore it.
* A cluster-wide install: the chart refuses `cowDbBranching` with `namespaced: true`, since the snapshot driver's provisioner needs access to claims in every namespace.

```yaml
cowDbBranching:
  enabled: true
  # Nodes carrying this label keep snapshots and run copy-on-write branches.
  nodeSelector:
    mirrord.metalbear.co/cow-db-branching: "true"
  storage:
    device: /dev/nvme1n1
  store:
    bucket: my-branch-snapshots
    region: eu-west-1
operator:
  pgBranching: true
  pgBranchConfig:
    dbPod:
      cow: true
```

{% hint style="warning" %}
The snapshot driver runs as a privileged DaemonSet on the labelled nodes: it manages device-mapper devices and mounts volumes into branch pods.
{% endhint %}

To keep other workloads off those nodes, taint them, give the driver a matching toleration in `cowDbBranching.tolerations`, and give branch pods one in `dbPod.tolerations`. Branch pods go only to nodes that run the driver. Each driver serves Prometheus metrics on port 9809 at `/metrics`, including how full its node's pool is.

Snapshots are built by a Job in the operator's namespace, which reads copies of the Secrets and ConfigMaps the branch would read, deleted once the build ends. Its volumes follow `dbPod.storage` as a branch's do, as claims that go with the build's pod. On a cluster without a default StorageClass they fall back to node-local `emptyDir`, capped by `operator.dbBranching.databasePodVolumeLimit` (1Gi) for the data and `operator.dbBranching.initPodVolumeLimit` (100Mi) for the dump, and a build whose source does not fit is evicted and fails; set a StorageClass in `dbPod.storage.storageClassName`, or raise those limits. One more, the work volume, holds the image and the layers being uploaded: it is the size of the data volume plus 8 GiB. A build uploads at most the size its data volume requests (`dbPod.storage.dataSize`, the request of an ephemeral `dbPod.volume`, or an `emptyDir`'s `sizeLimit`), rounded up to 4 GiB, plus 4 GiB, compressed, and 1 TiB at most: on a StorageClass that does not enforce the requested size (local-path, NFS, EFS) or rounds it up, a database larger than that fails its build until that size is raised. A data volume of no known size, such as an `emptyDir` without `sizeLimit`, may upload up to 1 TiB, but the work volume then follows `dbPod.storage.dataSize`, so a database larger than `dataSize` runs it out of space or gets the build evicted. Its database and snapshot containers take `dbPod.resources`; the init containers that copy the source set none, as in a branch's pod, since the memory they need follows the size of the source. The snapshot container compresses on up to four cores, as many as its CPU limit allows. If a ResourceQuota in the operator's namespace requires every container to set requests or limits, add a LimitRange there, or the build fails after 10 minutes without a pod. Its default memory limit then caps those init containers, so set it with room for your largest source's dump. At most `cowDbBranching.maxConcurrentBuilds` builds (2) run at once; a snapshot whose build waits for a slot shows as `Building`, and a build running longer than `cowDbBranching.buildTimeoutSeconds` (6 hours) fails. Because the build runs outside the branch's namespace, it cannot use the target's cloud identity: a source read with IAM authentication or from a secret manager cannot be snapshotted, and its branches fail with a message saying to turn `cow` off for that database. A pod volume configured as a PersistentVolumeClaim (`dbPod.volume` or `dbPod.initVolume`) belongs to the branch's namespace as well, and fails its branches the same way. For the same reason, a branch that sets its own `image` fails unless `dbPod.allowedImages` is set and lists that image. A source with so many databases that the build's report of them runs past a few kilobytes cannot be snapshotted either: the build fails, saying to turn `cow` off for it, where a branch copying the source itself still works.

The build connects to the source from the operator's namespace, so the source has to accept connections from there, and the build pod needs to reach the bucket, as do the labelled nodes. Network policies of the branch's namespace do not apply to the build, and what it copies becomes the branch's data, so the chart limits builds with a NetworkPolicy of their own: they reach DNS, the bucket (HTTPS anywhere by default, narrowed in `cowDbBranching.buildNetworkPolicy.store`) and the sources you list, nothing else. List each database builds may copy from as an egress rule:

```yaml
cowDbBranching:
  buildNetworkPolicy:
    sources:
      - to:
          - namespaceSelector:
              matchLabels:
                kubernetes.io/metadata.name: databases
        ports:
          - port: 5432
            protocol: TCP
    # For an S3-compatible store on another port, or to narrow the bucket's addresses:
    # store:
    #   - to: [{ ipBlock: { cidr: 10.0.0.0/8 } }]
    #     ports: [{ port: 9000, protocol: TCP }]
```

A build whose source is not listed fails to connect, unless the store rule allows its address and port: by default, a source on port 443 is reachable. NetworkPolicies add up, so another policy in the operator's namespace that allows broad egress to all its pods lets builds out too. The policy takes effect only on clusters whose network plugin enforces NetworkPolicies. On EKS with the Amazon VPC CNI, the CNI's default `standard` value of `NETWORK_POLICY_ENFORCING_MODE` lets a new pod's traffic through until the policy is applied to it, so a build can reach sources not listed here in its first moments; `strict` blocks that traffic from the start. `cowDbBranching.buildNetworkPolicy.enabled: false` leaves it out. A short source host (`postgres`) resolves in the target's namespace, as it does for a branch. The first branch of a configuration waits while its snapshot is built, which takes as long as copying the source, settling the copy (so that clones do not each rewrite their tables later: PostgreSQL vacuums it, MySQL and MariaDB shut down slowly, ClickHouse merges the parts of each partition, where the volume has room to) and uploading it, and while its node pulls the snapshot; the mirrord CLI keeps waiting past `creation_timeout_secs` meanwhile. A branch whose clone is not made within `cowDbBranching.cloneTimeoutSeconds` (an hour) of its pod's creation, mostly the time a node without the snapshot takes to pull it, fails; raise it for snapshots that take longer to download. A branch whose clone the driver can never make, because its snapshot was deleted meanwhile for example, fails within seconds, saying why. Either way, if the clone is not made yet, the failed branch's pod and its clone claim are deleted; a pull already under way still finishes, but no clone is made from it. Later branches start with the source's data as it was when the snapshot was built, not as it is now. A snapshot no branch used for `cowDbBranching.snapshotIdleTtlSeconds` (a week by default) is deleted with its objects in the bucket, and a snapshot older than `cowDbBranching.snapshotMaxAgeSeconds` (30 days), counted from the start of its build (time it waited for a build slot does not count), is rebuilt for the next branch, without touching the branches already running on it. The chart refuses a max age that is not more than `buildTimeoutSeconds`, since a build that took longer would be too old once ready and be built again forever.

Each snapshot is a cluster-scoped `BranchDatabaseSnapshot` resource: `kubectl get branchdatabasesnapshots` shows each build's phase, and with `-o wide`, why a build failed. Deleting one deletes its objects in the bucket, and the next branch of its configuration builds it again with the source's current data; branches already running on it keep their clones.

A clone has the snapshot's size: the copied data times `cowDbBranching.headroomRatio` (1.5) plus `cowDbBranching.headroom` (2Gi), plus a few percent for the filesystem itself. A branch can write about the part added on top of the data. `headroomRatio` cannot be below 1. The size is fixed when the snapshot is built, so changing either reaches existing snapshots only once they are rebuilt. Each clone books `cowDbBranching.booking.ratio` (1.5) times the data its snapshot stores, plus `cowDbBranching.booking.overhead` (0), against its node's pool, never more than its size; the snapshot itself is booked once per node. The scheduler places a clone only on a node where its booking fits. A lower booking fits more clones on a node, but once the clones on a node write more than the pool holds, writes fail for every clone there, so set the booking to the writes your branches make. A clone lives on one node, so a branch whose node goes away is marked `Failed` rather than started again elsewhere. A node that has not pulled the snapshot yet needs room for the snapshot too; for that the operator keeps one StorageClass per snapshot, named `cowDbBranching.storageClassPrefix` (`mirrord-cow`) followed by the snapshot's name and deleted with it. After the prefix changes, a snapshot's class under the earlier prefix stays until the snapshot is deleted. A branch whose clone no node has room for, because the nodes' pools are full for example, keeps waiting and gives the scheduler's or the driver's reason in its `Ready` condition, which also shows how far a node's pull of the snapshot is. A branch already on a clone stays on it if `cow` is turned off for its database; if copy-on-write branching is turned off in the operator, it fails instead of copying its source again.

A node pulls at most `cowDbBranching.maxConcurrentPulls` snapshots (2) at once, each with `cowDbBranching.pullConcurrency` (8) requests to the bucket in flight; clones needing another wait for a slot. Each request holds up to about 8 MiB of the driver's memory, and the chart refuses settings whose requests together could take more than half of `cowDbBranching.limits.memory` (1Gi). It skips that check when the limit is unset or not a whole number with an optional unit, such as `1Gi` or `512M`. A clone waiting for its node's pull stays on the snapshot build it started on, even if the snapshot is rebuilt meanwhile, and keeps the pulled snapshot on the node, while the driver is trying to make its clone and for `cowDbBranching.pinTtlSeconds` (an hour, at least 60) after its last try ended. A node is above its high watermark while its thin pool's data or metadata is 80% full or more: it takes no new clones then, and the driver puts a `PoolHighWatermark` Warning event on the Node, repeated every 10 minutes while it stays above. A node removes its copy of a snapshot once no clone has used it for `cowDbBranching.baseRetentionSeconds` (a day), checking every `cowDbBranching.baseRetentionIntervalSeconds` (5 minutes), and sooner, least recently used first, while it is above the high watermark. It records a copy's last use at most every `cowDbBranching.baseLastUsedResolutionSeconds` (an hour), so a copy can go up to that much sooner.

`helm uninstall` deletes the branches and the snapshots, whose objects in the bucket go with them, and then waits up to two minutes for the clones and the running snapshot builds to be gone before it removes the driver and the operator. The volume group stays on each node's device, with the snapshot copies it holds, and a later install takes it up again. To use the device for something else, remove the volume group on the node (`vgremove` with the name in `cowDbBranching.storage.vg`, `mirrord-cow` by default), or delete the loop file. A clone still mounted after that stays on its node, and a build still running may leave objects in the bucket. Turning `cowDbBranching.enabled` off keeps the snapshots, for turning it on again, and keeps the driver running while `cowDbBranching.store` is set, so branches still on a clone can end and their volumes be removed. Keep the store set while any snapshots are left: the operator needs it to delete their objects when you delete them (`kubectl delete branchdatabasesnapshots --all`) or uninstall the chart. With the store unset, the objects stay in the bucket, and the driver is removed, so unset it only once no branch is on a clone: a clone still mounted then keeps its pod terminating and stays on its node. Each node also removes clones left on it whose volume no longer exists, unless `cowDbBranching.sweepDryRun` is set, which only logs them.

On OpenShift, the chart adds a SecurityContextConstraints object that admits the privileged `mirrord-cow-csi` driver.

## Branch Config Profiles

A profile is a named preset of branch pod settings that a cluster admin defines for an engine. A branch picks one with `profile` and runs with those settings.

Profiles are useful for two reasons:

* **Less to write in `mirrord.json`.** Settings that developers would otherwise repeat in every config - a custom image, a registry, pull secrets, resource limits - live in the profile instead. The branch names the preset and nothing else.
* **More than one baseline per cluster.** `<engine>BranchConfig.dbPod` is a single cluster-wide baseline: one registry, one set of pull secrets, one TLS mode. With profiles an engine can have several, so teams that need different branch pods can share a cluster - for example one team's Redis branches run a custom TLS image while another team's run a plain image from a different registry.

The admin defines profiles next to the default `dbPod`. A profile takes the same fields as `dbPod`, so an existing block can be moved into one unchanged:

```yaml
operator:
  redisBranchConfig:
    dbPod:
      allowedImages:
        - "registry.example.com/plain/redis:*"
    profiles:
      tls:
        dbPod:
          image:
            registry: "registry.example.com/tls/redis"
          imagePullSecrets:
            - name: "tls-registry-secret"
          allowedImages:
            - "registry.example.com/tls/redis:*"
          tls: true
          dbServerArgs:
            - "--tls-port"
            - "6379"
            - "--port"
            - "0"
            - "--tls-cert-file"
            - "/certs/tls.crt"
            - "--tls-key-file"
            - "/certs/tls.key"
```

A branch selects it by name, and needs no image, registry, or pull secret of its own:

```json
{
  "feature": {
    "db_branches": [
      {
        "type": "redis",
        "profile": "tls",
        "connection": {
          "url": "REDIS_URL"
        }
      }
    ]
  }
}
```

Branches that set no `profile` run with the default `dbPod`, so existing configs are unaffected. Naming a profile the operator does not define fails the session with an error listing the profiles that exist, rather than falling back to the default.

A profile is a complete `dbPod`, not a patch on the default one: fields it leaves unset fall back to the operator's built-in defaults, not to the values in the default `dbPod`. So a profile that sets only `resources` runs the operator's default image, not the registry configured in the default `dbPod`. The exceptions are `allowedImages`, `copyDeadlineSecs`, `podSecurityContext` and `securityContext`, which a profile inherits from the default `dbPod` when it leaves them unset.

Besides pod settings, a profile can carry source-side defaults for the copy connection: `sourceSslmode` and `sourceTlsPropertyList` for engines with source TLS, and `sourceConfigMap` for apps whose connection details live in a ConfigMap-mounted config file (see [ConfigMap Source](db-branching/connection.md#configmap-source)).

Every profile setting lives under the profile's `dbPod` key, exactly as in the example above. A key placed beside `dbPod` instead - `profiles.tls.tls` rather than `profiles.tls.dbPod.tls` - is not a valid profile setting, and a branch selecting that profile fails with an error naming the misplaced key and where it belongs. Unrecognized keys outside profiles are ignored with a warning in the operator logs.

When a profile pins `image.registry`, the tag still comes from the branch's `version` or the engine's default tag. If your registry does not publish that default tag, developers set `version` and nothing else.

### Profiles and `allowedImages`

A profile inherits `allowedImages` when it leaves it unset, because leaving it unset means "any image is allowed" (except for [copy-on-write](#copy-on-write-branches) branches with their own `image`, which need it set) - a profile added for an unrelated reason should not quietly widen which images branches may run:

| `allowedImages` in the profile | Images the branch may run |
| --- | --- |
| not set | whatever the default `dbPod.allowedImages` allows, inherited unchanged |
| a list of globs | exactly those patterns - the default list does not apply |
| `["*"]` | any image |
| `[]` | none; the branch can only run the image the profile or operator provides |

The list only gates images a developer supplies with `image`. Branches that take their image from the profile or the operator's default registry are always allowed, so a profile with `allowedImages: []` still works for everyone who does not pin their own image.

Profiles work for every engine, each in its own `<engine>BranchConfig` block.

{% hint style="info" %}
Branch config profiles require operator and Helm chart `3.190.0` or later, and mirrord CLI `3.244.1` or later. Against an older operator, a branch that sets `profile` fails with a clear error instead of silently running the default settings.
{% endhint %}

## Branches Defined on the Workload

A cluster admin can define a workload's branches once, on its `MirrordSplitConfig`, and let every session take them from there with `"db_branches": "*"`. This is useful when several services share a database and their branches should match, or when `mirrord exec` and `mirrord up` must not drift: the definition lives next to the workload, not in each developer's `mirrord.json`.

The entries go under `dbBranches` on the workload's `MirrordSplitConfig` (the same resource that defines its queues for [queue splitting](queue-splitting.md); it needs no `queues`). Each entry is a `db_branches` entry with camelCase keys, an `id` sessions refer to, and a `copy` block that also lists the `allowedModes` a session may pick:

An entry differs from an inline `db_branches` entry in three ways, because it lives on the cluster rather than on a developer's machine:

* `location` is not accepted: a split config only branches databases that run in the cluster, never a local Redis.
* `migrations` need `name` (the source database they run against) and cannot use `path`, a local directory the operator cannot read; bake the files into an image and use `image` with `locations` (flyway) or `searchPath` (liquibase), or the container flavor without `path`.
* `generic` entries have no `copy.mode` or `copy.allowedModes`; a generic branch either runs a copy Job or starts empty.

```yaml
apiVersion: queues.mirrord.metalbear.co/v1
kind: MirrordSplitConfig
metadata:
  name: cake-maker
  namespace: bakery
spec:
  targetRef:
    apiVersion: apps/v1
    kind: Deployment
    name: cake-maker
  dbBranches:
    - id: orders-pg
      type: pg
      version: "16"
      ttlSecs: 1800
      connection:
        url: DATABASE_URL
      copy:
        mode: schema
        allowedModes: [schema, empty]
```

The operator checks every entry when the resource is applied and reports the verdict on its `Accepted` condition, so a typo shows up in `kubectl describe` instead of at the first session.

A session asks for every entry with `"*"`, or for some of them by id:

```json
{
  "feature": {
    "db_branches": "*"
  }
}
```

```json
{
  "feature": {
    "db_branches": ["orders-pg", "sessions-redis"]
  }
}
```

* An id that matches no entry fails the session, naming the ids the workload has. A workload with no `dbBranches` gives no branches, and the session continues without them, unless it requests `migrations` (below).
* Inline entries in `mirrord.json` win entirely: with them, the session ignores the workload's `dbBranches` and says which `MirrordSplitConfig` it passed over.
* The branch id is the entry id plus the session key (`orders-pg-a1b2c3`), so every service started under one key that points at the same entry shares one branch. The first session creates it from its own entry; later ones attach, and only their copy mode is checked: a service whose entry asks for a different mode than the branch was created with fails, naming the service that created it. `mirrord up` compares the copy modes its services ask for on these entries, and fails before any of them starts. `mirrord preview up` and `mirrord preview sync` do the same from mirrord `3.295.0`. Two sessions that ask for the same branch at once end up on one branch.
* A session can ask for one of the `allowedModes` instead of the entry's `copy.mode`, for example with [`db_branching`](../using-mirrord/multiple-concurrent-sessions.md#custom-modes) in `mirrord up`. The rest of the entry stays the same, with one exception from operator `3.250.0`: a session that switches an entry to `empty` gets it without the entry's `copy.tables` or `copy.collections`. An entry whose own mode is `empty` keeps them.
* Each branch records the source it was copied from (host, port, database) in its status, as far as the operator can see it without reading Secrets. When two branches under one key were copied from the same database, the session that got the second one is told; if they were meant to be one branch, give both entries the same id.
* The feature needs a mirrord Operator that resolves `dbBranches`; against an older one the session fails before it starts, naming the operator version.

In `mirrord up`, `mirrord preview up` and `mirrord preview sync`, from mirrord CLI `3.295.0`, a service can run its own [migrations](db-branching/migrations.md) on a branch instead of the entry's. `services.<name>.migrations` in `mirrord-up.yaml` is keyed by entry id, and each value takes any `migrations` flavor the entry's database runs. A relative `path` resolves against the directory of `mirrord-up.yaml`, and mirrord uploads it from your machine:

```yaml
services:
  cake-maker:
    migrations:
      orders-pg:
        flavor: flyway
        path: ./migrations
```

* Only the entries named under `migrations` change. The other entries keep their own `migrations`.
* The entry must set `name`, the database the migrations run against.
* When the workload has exactly one SQL entry, the value can be the migrations object itself, without the entry id. A ClickHouse entry gets them only when the workload has no other SQL entry.
* These stop the run before any service starts, and the message says what to fix: a key that names no entry of the workload, an entry whose database runs no migrations, a `path` that is missing or over the upload limit, and `migrations` on a workload with no `dbBranches`.
* Services that point at the same entry share one branch and start together, and each waits for a run of its own `migrations`. A failed run fails the whole branch, and every service still waiting for it, in the cases [Schema Migrations](db-branching/migrations.md#how-it-works) lists, such as the run that completes the branch's creation and a run that was going, or set, while the branch's database pod was being replaced.
* A service whose `config_patch` sets `feature.db_branches` to `"*"` or a list of entry ids still gets its `migrations` on those branches. `migrations` is ignored, with a message, for a service that requests no DB branches, whose `config_patch` defines `feature.db_branches` inline, or whose request sets `migrations` itself. The same goes for a request the run drops because the operator can't serve it. When the run drops one because an entry's engine is turned off, the keys of `migrations` are still checked against the entries, but not their files.

A single session asks for the same with `migrations` next to `entries` in `feature.db_branches`, where `copy` can be left out. There a relative `path` resolves against the directory the session runs in:

```json
{
  "feature": {
    "db_branches": {
      "entries": "*",
      "migrations": { "orders-pg": { "flavor": "flyway", "path": "./migrations" } }
    }
  }
}
```

## Running With DB Branches

1. Run your app with mirrord and set the `db_branches` field in [the mirrord configuration file](https://metalbear.com/mirrord/docs/config/options#feature-db_branches).

2. mirrord will spin up a database branch according to the following rules:
 - Reusing an existing branch:
    If you provide an ID that matches an existing branch and its TTL hasn’t expired, mirrord will reuse that branch.
    When this happens, mirrord will notify you:
    ```
    A branch with this ID already exists for the target database.
    You’re about to use it! 
    ```
    *This means you’re connecting to an existing branch, not a fresh isolated one.*
 - Creating a new branch:
    If no ID is specified, or if you choose a new, non-existing ID, mirrord will create a fresh, empty database branch.

3. mirrord will override your DB environment variable with the branch's connection URL, so the app connects to the branch, not to the source db.
    This setup reduces the risk of accidental writes reaching the source database by directing activity toward an isolated branch.

4. The branch will be destroyed automatically when the TTL is reached and the branch is not in use (reconnecting to the same branch again extends its lifetime).

---

## Portforwards
When DB branching is enabled, mirrord will also automatically set up portforwards to the branch pod while the session is active. This can be used to, for example, access the branch database with a GUI SQL client like DBeaver or DataGrip. To list currently active DB branch portforwards, run `mirrord db-branches connections`. Branches provisioned in your cloud account, such as [S3](db-branching/s3.md), have no pod, so no portforward is set up for them.

---

## FAQ

**Q: Why does my connection time out?**
A: By default, branch databases have SSL disabled. Check if your client is specifically requesting SSL.

**Q: How do I use IAM authentication instead of passwords?**
A: mirrord supports IAM authentication for AWS RDS and GCP Cloud SQL, using the standard credential env vars already present on your target pod. See [IAM Authentication](db-branching/iam-authentication.md) for setup and examples.

## What's next?

Next, pick your database from [Choose Your Database](#choose-your-database) for engine-specific copy modes and configuration, check out [Connection Modes](db-branching/connection.md) for all the ways mirrord can locate your connection details, and see [Branch Management](db-branching/management.md) for CLI commands to inspect and destroy branches.
