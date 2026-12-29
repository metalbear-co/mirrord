---
title: MSSQL
description: Spin up an isolated Microsoft SQL Server branch of your remote database with mirrord
tags:
  - team
  - enterprise
---

# MSSQL

This page covers DB branching for Microsoft SQL Server (MSSQL). For the general concepts, the full list of config fields, and how a session behaves, see the [DB Branching overview](../db-branching.md).

{% hint style="info" %}
MSSQL branching requires operator `3.150.0`, mirrord CLI `3.195.0`, and operator Helm chart `1.57.0` with the `operator.mssqlBranching` value set to `true`.
{% endhint %}

{% hint style="warning" %}
SQL Server images refuse to start until their license is accepted, so the operator starts every MSSQL branch database with `ACCEPT_EULA=Y`. Setting `operator.mssqlBranching` to `true` means you accept Microsoft's license terms for the SQL Server edition the branch image runs. This holds for any image a branch uses: the default `mcr.microsoft.com/mssql/server`, a registry set in `mssqlBranchConfig.dbPod.image`, a [profile](../db-branching.md#branch-config-profiles), or a [per-branch `image`](../db-branching.md#custom-branch-image). The default image runs SQL Server Developer, which is licensed for non-production use only. Read the [SQL Server Developer license terms](https://go.microsoft.com/fwlink/?linkid=857698) before you enable it.
{% endhint %}

## Basic Configuration

```json
{
  "feature": {
    "db_branches": [
      {
        "id": "users-mssql-db",
        "type": "mssql",
        "version": "2022-latest",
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

The `copy` field controls what data gets cloned when creating an MSSQL branch.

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

From operator `3.250.0`, filtering can also be combined with `"mode": "empty"`, in which case only the specified tables (and their filtered data) are copied, while all others are excluded. An earlier operator ignores `tables` in this mode and creates an empty database, which stays empty until the branch is recreated. In this mode:

- A key that matches no table the source user can see fails the branch, with the message `` `copy.tables` entries that match no table on the source ``. Keys name tables of the `dbo` schema, without the schema in front. Tables of another schema can't be listed.
- The source user needs the same access as in `schema` mode, also to the tables you don't list.
- The branch gets no views, no foreign keys that reference a table you didn't list, and no function or procedure created `WITH SCHEMABINDING` that uses a view or such a table.
- A listed [system-versioned table](#system-versioned-tables) brings its history table.
- If a security policy, constraint, or computed column of a listed table uses a function that reads another table, list that table too. Otherwise the branch fails to start, or, if the function isn't schema-bound, queries on the listed table fail. If the function uses a view or a table outside `dbo`, use `schema` mode.
- Other procedures, and the triggers on listed tables, are copied unchanged. If a trigger uses another table, list that table too, or your application's writes fail. If it uses a view, use `schema` mode.
- If your application or its migrations create the listed tables, remove `tables` to keep starting from an empty database.

From operator `3.250.0`, if a policy blocks databases of this engine by name, only plain conditions are allowed as filters. See [Row filters under a name rule](../policies.md#row-filters-under-a-name-rule).

Note: Filtering is not compatible with `"mode": "all"`.
If both are specified, mirrord ignores the `tables` configuration.

{% hint style="info" %}
The `dump_args` field is not supported for MSSQL. MSSQL branches use their own internal dump mechanism, so only MySQL, MariaDB, and PostgreSQL branches accept custom dump arguments.
{% endhint %}

## System-versioned tables

From operator `3.250.0`, a branch copies the rows of system-versioned (temporal) tables with the period times they have on the source. The same goes for a table that has a `PERIOD FOR SYSTEM_TIME` and no history.

With an earlier operator, a branch that copies the rows of a history table fails with `Failed to import data for table`. A branch that copies only the current rows starts, but they get the time of the copy, and keep it until the branch is recreated.

- Mode `all` copies the current rows and the history. With listed tables, a history table has rows only when you list it too, next to its current table. It takes a `filter` of its own, and the one on the current table doesn't apply to it.
- If the history table was created without a name, SQL Server made one up. To get it, run `SELECT OBJECT_NAME(history_table_id) FROM sys.tables WHERE name = '<table>'` on the source.
- Rows are copied only from the `dbo` schema. If either table is in another schema, mode `all` fails, unless `dbo` has a table with the same name. It then copies the `dbo` table only, and doesn't report the other one. Use `schema` or `empty` mode, and don't list the table that is outside `dbo`.
- If a security policy covers the table, or a view or function created `WITH SCHEMABINDING` reads the table or its history, SQL Server can refuse the source's times and the old rows. The branch starts, but its current rows get the time of the copy and its history table is empty. The log of the branch pod's `branch-setup` container has SQL Server's reason. To avoid this for views, use `empty` mode and list the tables, since that branch gets no views. A security policy on a listed table stays in that mode.
- The current table and its history are read one after the other. A row that changes in between can be in both, or its last old version can be missing.
