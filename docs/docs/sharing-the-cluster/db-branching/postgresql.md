---
title: PostgreSQL
description: Spin up an isolated PostgreSQL branch of your remote database with mirrord
tags:
  - team
  - enterprise
---

# PostgreSQL

This page covers DB branching for PostgreSQL. For the general concepts, the full list of config fields, and how a session behaves, see the [DB Branching overview](../db-branching.md).

{% hint style="info" %}
PostgreSQL branching requires operator `3.131.0`, mirrord CLI `3.175.0`, and operator Helm chart `1.40.2` with the `operator.pgBranching` value set to `true`.
{% endhint %}

## Basic Configuration

```json
{
  "feature": {
    "db_branches": [
      {
        "id": "users-pg-db",
        "type": "pg",
        "version": "16",
        "name": "users-database-name",
        "connection": {
          "url": "DATABASE_URL"
        },
        "copy": {
          "mode": "empty"
        }
      }
    ]
  }
}
```

The `connection` field describes how mirrord locates the source database connection details - a full connection URL or individual parameters (host, port, user, password, database). See [Connection Modes](connection.md) for all supported sources, including Kubernetes Secrets, Google Secret Manager, literal values, and composite environment variables.

## Copy Modes

The `copy` field controls what data gets cloned when creating a PostgreSQL branch.

| Mode | What gets cloned | Best for |
| --- | --- | --- |
| `"empty"` (default) | Nothing - an empty database with no schema or data, unless you [list tables](#filtered-data-clone) (operator `3.250.0` or later) | Workflows where your application initializes the schema or runs migrations as part of startup |
| `"schema"` | Only the table structures (schemas) from the source database, without any data | Testing schema changes or local development where structure is needed but data is not |
| `"all"` | Everything from the source database - both schema and data | A full clone of your environment data for debugging or reproducing production-like scenarios |

{% hint style="warning" %}
Use `"mode": "all"` with caution.
It’s only recommended for very small or empty databases.
Copying large datasets can significantly increase branch creation time and storage usage.
{% endhint %}

### Filtered Data Clone

Developers can customize what gets copied per table. This allows copying only specific rows or subsets of data using SQL query filters.
For tables outside the `public` schema, use a schema-qualified key in `copy.tables`, such as `schema_a.orders`.

```Json
{
  "copy": {
    "mode": "schema",                   // Or "empty" as explained below
    "tables": {
      "users": {
        "filter": "name = 'alice' OR name = 'bob'"
      },
      "orders": {
        "filter": "created_at > 1759948761"
      }
    }
  }
}
```

#### In this example

The schema for all tables is cloned.
The `users` table copy includes only rows for `alice` and `bob`.
The `orders` table copy includes only rows created after a certain timestamp.

From operator `3.250.0`, filtering can also be combined with `"mode": "empty"`, in which case only the specified tables (and their filtered data) are copied, while all others are excluded. An earlier operator ignores `tables` in this mode and creates an empty database. In this mode:

- A key that matches no table fails the branch, with the message `` `copy.tables` entries that match no table on the source ``.
- The source user needs the same access as in `schema` mode, also to the tables you don't list. Leave out what it can't read with [`dump_args`](#custom-dump-arguments).
- The branch image needs the extensions of the source, as in `schema` mode.
- The branch gets no views, and no foreign keys that reference a table you didn't list.
- A listed partition or `INHERITS` child brings its parent tables, without their other rows.
- If a row-level security policy or a rule on a listed table uses another table, list that table too, or the branch fails to start. If it uses a view, use `schema` mode.
- Triggers of a listed table come along, but not the other tables they use. List those tables too.
- A function tied to a table you didn't list, by an argument or return value of its row type or by a `BEGIN ATOMIC` body, is left out, with the defaults, checks and generated columns of listed tables that use it. If an index or a row-level security policy uses it, the branch fails to start, and so it does when a listed table has a column of that row type. List that table too, or use `schema` mode.
- If your application or its migrations create the listed tables, or types and functions that the source has, remove `tables` to keep starting from an empty database.

From operator `3.250.0`, if a policy blocks databases of this engine by name, only plain conditions are allowed as filters. See [Row filters under a name rule](../policies.md#row-filters-under-a-name-rule).

Note: Filtering is not compatible with `"mode": "all"`.
If both are specified, mirrord ignores the `tables` configuration.

From operator `3.248.0`, a filter is refused when it has:

- a `--` or `/*` comment outside a string, such as `id = 1 -- old` or `a -/* b */ 1` (`a --1` reads as a comment too, so write `a - -1`),
- a `$` outside a string, except in a dollar quote with no tag (`$$...$$`) or with a tag of letters, digits and `_` that starts with a letter or `_` (so `$1`, `$1$...$1$`, `$€$...$€$` and `$a€$...$a€$` are refused),
- a `?` or `&>` operator with no space after it,
- a backslash in a `b'...'`, `x'...'` or `n'...'` string.

The branch then fails when it copies data, with a message that names the entry (``the filter of '<table>' in `copy.tables` ``) and says what to change. When `connection_settings` or the source sets `standard_conforming_strings` to `off`, a plain string with a backslash and a `U&'...'` string are refused too. Write the string as `E'...'`, which reads a backslash as an escape (a `U&'...'` string's `\XXXX` becomes `\uXXXX` there), or set `standard_conforming_strings` to `on` in `connection_settings`, which reads every backslash in a plain string as a plain character. Neither helps under a policy that blocks databases by name: from operator `3.250.0` it blocks every filter with a backslash or an `E'...'` string, so rewrite the filter without them.

From operator `3.248.0`, a filtered copy of a table that other tables inherit from with `INHERITS` (not a partitioned table) copies only that table's own rows. Add each child table to `copy.tables` to copy its rows too, and each child of a child as well. A branch that an earlier operator created keeps the children's rows in the parent until it is recreated.

From operator `3.250.0`, a partitioned table listed without a filter is copied with the rows of its partitions. An earlier operator copies none of them unless the entry has a filter, such as `"filter": "true"`. Rows of a foreign partition are not copied: the branch's foreign table reads them from their own server.

The copy reads a partitioned table with all its partitions, also those whose rows it then leaves out: foreign partitions, and partitions with an entry of their own. That takes time, and the branch fails when a foreign partition's server can't be read. To skip them, do one of these:

- Add a filter on the partition key that rules those partitions out, such as `"filter": "created_at >= '2026-01-01'"`.
- List a pattern that matches every partition, such as `events*`.

An entry or a pattern that matches a partitioned table but not its partitions doesn't follow [`dump_args`](#custom-dump-arguments). The rows of a partition that `--exclude-table-data` leaves out are copied, those of a partition that `--table` names are copied twice, and the branch fails when `--exclude-table` or `--exclude-schema` keeps the partition itself off it. Rule the partition out with a filter too, or list a pattern that matches the partitions as well, which follows `--exclude-table` and `--exclude-table-data`.

From operator `3.250.0`, a row that several `copy.tables` entries cover is copied once. An earlier operator can copy it once per entry. An entry that names one partition decides over the entry of its partitioned table. Between two names for one table, such as `users` and `public.users`, a filter wins over no filter, and two filters copy the rows that match either. A filter with an `ORDER BY` or `LIMIT` is refused when another entry or a foreign partition holds some of that table's rows.

A branch that an earlier operator created keeps its rows until it is recreated.

## Custom Dump Arguments

The `dump_args` field lets you override the default arguments passed to `pg_dump`, the tool mirrord uses to copy the source database. It is available in all three copy modes (`empty`, `schema`, and `all`). In `empty` mode, it applies from operator `3.250.0` and only when you [list tables](#filtered-data-clone). An earlier operator ignores it there.

When `dump_args` is set, it **replaces** the defaults entirely. If you want to keep the defaults while adding your own flags, include them explicitly. The PostgreSQL defaults are `--no-owner` and `--no-acl`. An empty list (`[]`) removes all default dump arguments.

Leave these arguments out:

- `--section`. From operator `3.248.0`, it fails every branch whose copy runs `pg_dump`. To copy no rows, use `schema` mode without `tables`.
- `--table` (`-t`), when you list tables in `copy.tables`. With both, the branch can fail, or get rows you didn't list. To leave a table out, use `--exclude-table`.

### Example - exclude a large table from the dump

```json
{
  "copy": {
    "mode": "schema",
    "dump_args": ["--no-owner", "--no-acl", "--exclude-table=audit_logs"]
  }
}
```

This keeps the PostgreSQL defaults and adds `--exclude-table=audit_logs` so `pg_dump` skips the `audit_logs` table.

### Example - dump only one schema

```json
{
  "copy": {
    "mode": "schema",
    "dump_args": ["--no-owner", "--no-acl", "--schema=orders"]
  }
}
```

Without `--schema`, `pg_dump` reads every schema in the database. When the connection user can read only its own schema, the branch fails with `permission denied for schema <name>`. `--schema=orders` limits the dump to the `orders` schema.

#### Remove all default dump arguments

```json
{
  "copy": {
    "mode": "schema",
    "dump_args": []
  }
}
```

## Roles, Permissions, and Credentials

A branch pod is a fresh PostgreSQL instance, so mirrord recreates the source database's roles in it before restoring the schema. How much of them it recreates is controlled by the operator's Helm values, per cluster:

```yaml
operator:
  pgBranchConfig:
    dbPod:
      roles: "empty" # or "full"
```

`empty` (the default) creates each source role as a bare `NOLOGIN` shell - just enough for schema statements that reference roles (policies, user mappings) to restore. The copy strips table ownership and grants, and your app connects through mirrord's env overrides as the branch superuser.

`full` recreates roles with their real attributes (`LOGIN`, `CREATEDB`, connection limits) and `GRANT role TO role` memberships, and the copy keeps table ownership and grants. The branch then enforces the same permissions as the source: a table your role cannot read in the source stays unreadable in the branch. This is useful when your flows depend on role membership or you want branch testing to match production permission behavior. In `full` mode, mirrord's env overrides only redirect the connection address, so the app keeps using its own user and password (see the table below for how this interacts with `url`-style connections).

The branch copy runs `pg_dump` as the declared connection user, so that user must be able to read everything the copy includes. If it lacks access to some tables (a common setup with per-schema roles), either grant it read access, or exclude those tables with `dump_args`. If it can read only its own schema, [limit the dump to that schema](#example-dump-only-one-schema). Sequences count too: a `SERIAL` column's sequence follows its table's owner and needs its own `SELECT` grant.

### The source user's password

The user declared in the branch's `connection` config can log into the branch with its real password, in both modes. This is useful when your application loads its credentials at runtime (from a secret manager, for example) instead of reading env vars - the credentials it already holds simply work against the branch. Only a salted password hash is written into the branch, never the plaintext.

In `empty` mode this login is a superuser on the throwaway copy; in `full` mode it has the role's real permissions.

### Which credentials does my app end up using?

Two things decide it: the `roles` setting, and where your app gets its database credentials when it runs. Apps that read them from env vars get mirrord's rewritten values; apps that fetch them at runtime from somewhere mirrord cannot rewrite - a secret manager like AWS Secrets Manager or Google Secret Manager, Vault, or a config service - keep using the source credentials they fetched.

Your app needs no changes in any mode: whatever variable it reads (`DB_PASSWORD`, `DATABASE_URL`, ...) always holds credentials that work against the branch - mirrord's branch credentials in `empty` mode, your real ones in `full` mode.

| `roles` | Connection config | Where the app gets its credentials | App connects to the branch as |
| --- | --- | --- | --- |
| `empty` (default) | `params` or `url` | env vars | `postgres` superuser, mirrord's branch password |
| `empty` (default) | `params` or `url` | fetched at runtime (secret manager, Vault, ...) | the declared user, its real password (superuser on the branch) |
| `full` | `params` | env vars | the declared user, its real password, real permissions (mirrord leaves user/password vars untouched) |
| `full` | `params` | fetched at runtime (secret manager, Vault, ...) | the declared user, its real password, real permissions |
| `full` | `url` | env vars | `postgres` superuser (the URL var is replaced whole) |
| any | IAM auth | any | `postgres` superuser (IAM tokens are short-lived, so no source login is created) |

The "Connection config" column is how the branch's `connection` is declared in the mirrord config: individual `params` (host, user, password, ...) or a single `url` variable. In `empty` mode the two behave identically. In `full` mode only `params` lets the app keep its own user and password - a `url` variable is one opaque value, so mirrord can only replace it whole, with the superuser credentials inside.

The `postgres` superuser login with mirrord's branch password is available in every configuration.

When a branch does not behave the way you expect, check identity first: have the app log `SELECT current_user`, or compare the host it connected to against the branch's Service IP, the address in the overridden variables (the operator fronts every branch pod with a Service that survives [pod replacement](../db-branching.md#pod-replacement)). Most surprises turn out to be the app connecting as a different user - or to a different database - than assumed (for example, a `DATABASE_URL` exported in your local shell shadowing the overridden variables).

### Limits

- PostgreSQL never exposes role passwords (they live in a superuser-only catalog), so roles other than the declared connection user restore without one and cannot log in. To act as another role, connect as the branch superuser and use `SET ROLE`.
- Roles are recreated when a branch is created. Changing the Helm value or rotating the source password affects new branches, not ones already running.
- Cloud control-plane roles (`rdsadmin`, `cloudsqladmin`, and similar) are skipped.

## Connection Settings

`connection_settings` is a map of PostgreSQL settings that mirrord applies to every connection it opens to the source database while building the branch. Each entry is set before any schema dump or data copy runs.

Any PostgreSQL session variable works here (e.g. `role`, `search_path`, custom app settings). For example, if your source database uses [Row-Level Security (RLS)](https://www.postgresql.org/docs/current/ddl-rowsecurity.html) with a policy that reads `current_setting('...')`, mirrord's connection will fail without that setting.

```
ERROR: unrecognized configuration parameter "app.product_id"
```

Setting it through `connection_settings` makes the copy read past the policy:

```json
{
  "feature": {
    "db_branches": [
      {
        "type": "pg",
        "version": "16",
        "connection": { "url": "DATABASE_URL" },
        "connection_settings": {
          "app.product_id": "123456"
        },
        "copy": {
          "mode": "schema",
          "tables": {
            "kudos": { "filter": "product_id = 123456" }
          }
        }
      }
    ]
  }
}
```

These settings only apply while mirrord reads from the source, they are never written into the branch itself.

The schema dump and each filtered data copy run in a transaction on the source, so a source behind PgBouncer in `statement` pool mode can't be copied in `schema` or `all` mode, or in `empty` mode with `tables`. Connect through a `session` pool or to the server directly: `pg_dump` also runs `SET` statements before its transaction, which a `transaction` pool can send to another server connection.

## Several Databases in One Branch

`additional_databases` copies more databases from the same source server into the same branch. This is useful when your application talks to several databases on one PostgreSQL server: they all land on one branch pod, so the application keeps using a single host, just like it does against the source.

```json
{
  "feature": {
    "db_branches": [
      {
        "type": "pg",
        "name": "app",
        "connection": { "url": { "type": "env", "variable": "DATABASE_URL" } },
        "copy": { "mode": "all" },
        "additional_databases": [
          {
            "name": "analytics",
            "connection": { "url": { "type": "env", "variable": "ANALYTICS_DATABASE_URL" } },
            "copy": {
              "mode": "schema",
              "tables": {
                "events": { "filter": "created_at > now() - interval '1 day'" }
              }
            }
          },
          { "name": "audit" }
        ]
      }
    ]
  }
}
```

Each entry takes these fields:

| Field | Required | What it does |
| --- | --- | --- |
| `name` | yes | The database name on the source server. The branch creates a database with the same name. |
| `connection` | no | How the application connects to this database, in the same shape as the branch's own `connection`. mirrord points it at the branch pod with this database's name. Without it, the database is only created and copied, and the application has to switch to it on the branch host by itself. |
| `copy` | no | Copy mode and table filters for this database, in the same shape as the branch's own `copy`. Defaults to `empty`. |

Every database is read over the branch's own source connection: the same host, port, user, password, TLS settings, `iam_auth`, and `connection_settings`. Only the database name changes, so all of them must live on the server the branch's `connection` points at.

A few rules apply:

* Each `name` must be unique, differ from the branch's own database, fit PostgreSQL's 63-byte limit on identifiers, and not be a template database (`template0`, `template1`).
* Each `connection` needs its own URL or database variable, since such a variable can only name one database. Host, port, user and password variables may be shared: every database is on the same branch pod, so they get the same value anyway.
* A literal `value` set on the same variable by two connections must be the same value.
* With `dbPod.roles: full`, only the branch's own connection user gets a login on the branch (see [Roles, Permissions, and Credentials](#roles-permissions-and-credentials)). An additional connection that reads the same user and password variables keeps them; one with its own user and password variables is pointed at the branch superuser instead. Sharing only one of the two variables is rejected.
* Branches are reused by `id`, and the additional databases' names and connections are part of that match: a session that asks for a different set, or connects to one of them differently, gets its own branch instead of one that lacks a database or leaves a connection pointing at the source. Their `copy` is not part of it: a reused branch keeps the data it was first copied with.

{% hint style="info" %}
`additional_databases` requires operator and Helm chart `3.214.0` or later, and mirrord CLI `3.267.0` or later. An operator that does not support `additional_databases` refuses the config instead of creating a branch without the extra databases. Upgrade the operator if mirrord reports the feature is not supported.
{% endhint %}

## Server Arguments

`dbServerArgs` is a list of extra command-line flags for the branch's `postgres` server, set per cluster via the `operator.pgBranchConfig` value in the [mirrord-operator Helm chart](https://github.com/metalbear-co/charts/blob/main/mirrord-operator/values.yaml). This is useful when every branch needs a server setting the image's defaults don't provide - for example serving TLS with certificates baked into a custom image:

```yaml
pgBranchConfig:
  dbPod:
    image:
      registry: "myregistry/postgres-tls" # custom image with certificates baked in
    dbServerArgs:
      - "-c"
      - "ssl=on"
      - "-c"
      - "ssl_cert_file=/etc/ssl/certs/server.pem"
      - "-c"
      - "ssl_key_file=/etc/ssl/private/server.key"
```

Requirements:

* Any file a flag points at must exist inside the image - the operator does not mount certificate volumes into branch pods, and PostgreSQL requires the key file to be owned by the server user with `0600` permissions.
* Keep the listener on the default port `5432` - the seeding step, schema migrations, and the operator all connect there.
* The flags also apply to the temporary server the branch runs while it restores the copied data, so a flag the server cannot start with fails the branch at creation.
* The config applies when a branch is **created**; branches that already exist keep the flags they started with.
* `pgBranchConfig.dbPod` is one cluster-wide setting, so every PostgreSQL branch gets the same flags. To use different flags for different branches, define each set as a profile and let branches pick one - see [Branch Config Profiles](../db-branching.md#branch-config-profiles).

## IAM Authentication

PostgreSQL branches can authenticate to the source database with IAM instead of a password, on both **AWS RDS** and **GCP Cloud SQL**. See [IAM Authentication](iam-authentication.md) for setup and examples.
