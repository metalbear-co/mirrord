---
title: ClickHouse
description: Spin up an isolated ClickHouse branch of your remote database with mirrord
tags:
  - team
  - enterprise
---

# ClickHouse

This page covers DB branching for ClickHouse. For the general concepts, the full list of config fields, and how a session behaves, see the [DB Branching overview](../db-branching.md).

{% hint style="info" %}
ClickHouse branching requires operator `3.182.0`, mirrord CLI `3.230.0`, and operator Helm chart `3.182.0` with the `operator.clickhouseBranching` value set to `true`.
{% endhint %}

## Basic Configuration

```json
{
  "feature": {
    "db_branches": [
      {
        "id": "users-clickhouse-db",
        "type": "clickhouse",
        "version": "26.8",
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

The `connection` field describes how mirrord locates the source database connection details - a full connection URL or individual parameters (host, port, user, password, database). ClickHouse uses port `9000` and user `default` when these are not specified. See [Connection Modes](connection.md) for all supported sources, including Kubernetes Secrets, Google Secret Manager, literal values, and composite environment variables.

## Copy Modes

The `copy` field controls what data gets cloned when creating a ClickHouse branch.

| Mode | What gets cloned | Best for |
| --- | --- | --- |
| `"empty"` (default) | Nothing - an empty database with no schema or data, unless you [list tables](#filtered-data-clone) | Workflows where your application initializes the schema or runs migrations as part of startup |
| `"schema"` | Only the table structures (schemas) from the source database, without any data | Testing schema changes or local development where structure is needed but data is not |
| `"all"` | Everything from the source database - both schema and data | A full clone of your environment data for debugging or reproducing production-like scenarios |

{% hint style="warning" %}
Use `"mode": "all"` with caution.
It’s only recommended for very small or empty databases.
Copying large datasets can significantly increase branch creation time and storage usage.
{% endhint %}

{% hint style="info" %}
A branch is a single ClickHouse server, so copied tables get the plain counterpart of a replicated engine, with the engine's own arguments kept: `ReplicatedReplacingMergeTree` becomes `ReplacingMergeTree`, as does `SharedReplacingMergeTree`, one of the `Shared*` engines ClickHouse Cloud gives every MergeTree table. Branching a ClickHouse Cloud database requires mirrord operator `3.235.0` or later. Migrations that run against a branch, by your application or with [`migrations`](migrations.md#clickhouse), must name the plain engines too.
{% endhint %}

{% hint style="info" %}
Some tables take messages or files: the Kafka, RabbitMQ, NATS, S3Queue, AzureQueue, and FileLog ones. On a branch created by operator `3.252.0` or later, their copies are not connected to anything, and they have no rows to copy in any mode. To test the materialized views that read such a table, insert rows into it on the branch. An insert can also set a column that the Kafka engine adds, such as `_topic`, with the setting `insert_allow_materialized_columns = 1`.

A branch created by an earlier operator with `"mode": "schema"` keeps the source's settings for these tables. It can take part of the source's messages or files, and rows you insert into a Kafka, RabbitMQ, or NATS table can go to the source's queue. [Destroy the branch](management.md#destroy-branches) and create it again after the upgrade.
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

Filtering can also be combined with `"mode": "empty"`, in which case only the specified tables (and their filtered data) are copied, while all others are excluded.

From operator `3.250.0`, if a policy blocks databases of this engine by name, only plain conditions are allowed as filters. See [Row filters under a name rule](../policies.md#row-filters-under-a-name-rule).

Note: Filtering is not compatible with `"mode": "all"`.
If both are specified, mirrord ignores the `tables` configuration.

{% hint style="info" %}
The `dump_args` field is not supported for ClickHouse. Only MySQL, MariaDB, and PostgreSQL branches accept custom dump arguments.
{% endhint %}
