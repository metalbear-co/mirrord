---
title: Schema Migrations
description: "Run schema migrations against a mirrord DB branch automatically, before your local code connects."
tags:
  - team
  - enterprise
---

# Schema Migrations

A DB branch includes the source database's schema as of when it was cloned - or starts with no schema at all, depending on `copy.mode`. Either way, it won't include migrations that exist only in your working tree and haven't been applied to the source database yet.

The `migrations` field closes that gap: mirrord runs your schema migrations against the branch automatically when it's created, so the branch comes up with the schema your code expects.

This page covers the `migrations` field of a DB branch config for MySQL, MariaDB, PostgreSQL, CockroachDB, MSSQL, and ClickHouse, which runs only the [`container`](#clickhouse) flavor. For general concepts and the full list of config fields, see the [DB Branching overview](../db-branching.md).

{% hint style="info" %}
Minimum versions per capability:

| Capability | mirrord CLI | Operator | Helm chart |
| --- | --- | --- | --- |
| Schema migrations (Flyway, local `path`) | `3.230.0` | `3.182.0` | `3.182.0` |
| Migrations on MariaDB branches | `3.235.0` | `3.186.0` | `3.186.0` |
| Image-native Flyway (`locations`), `container` flavor | `3.238.0` | `3.187.0` | `3.187.0` |
| Inherited target environment (`container` flavor) | `3.238.0` | `3.191.0` | `3.191.0` |
| Liquibase migrations (`liquibase` flavor) | `3.257.0` | `3.207.0` | `3.207.0` |
| `container` migrations on ClickHouse branches | `3.302.0` | `3.187.0` | `3.187.0` |
| `migrations` in a ClickHouse entry of a [`MirrordSplitConfig`](../db-branching.md#branches-defined-on-the-workload) | `3.302.0` | `3.253.0` | `3.253.0` |
| Each session waits for its own migrations on a shared ready branch | `3.295.0` | `3.182.0` | `3.182.0` |
| One migration Job at a time per branch | `3.230.0` | `3.242.0` | `3.242.0` |
| Local code in a `container` migration (`path`, `remote`) | `3.302.0` | `3.253.0` | `3.253.0` |
{% endhint %}

## How it works

When your session starts a branch whose config has `migrations`:

1. The operator creates the branch database pod and clones the source schema/data into it, per `copy.mode`. Migrations are not involved in this step.
2. Once the branch database accepts connections, the operator runs your migrations as a one-shot Kubernetes Job next to it. The Job connects to the branch - never to the source database - using the branch's own admin credentials.
3. The branch becomes ready only after the Job succeeds, and your session starts against the fully migrated branch. If the Job fails, your session aborts and mirrord prints the Job's log output, so your app never runs against a half-migrated schema.

When a session reuses an existing branch with a changed migration set, the operator runs a new Job for the delta. A migration that conflicts with one already applied (for example, an edited already-applied Flyway file or Liquibase changeset) fails your session only; the branch stays usable for other sessions. With an operator older than `3.242.0`, the failed set fails the whole branch once its database pod is replaced (below).

Sessions that share a ready branch can set different migrations at the same time. Each session waits for the result of its own migrations, from mirrord CLI `3.295.0`. When the run that finishes ran another session's migrations, the session sets its own again, prints a line saying so, and waits for that run.

When its own run doesn't finish within the session's timeout, the session fails. The error says when another session replaced its migrations; otherwise it says that, from operator `3.242.0`, the run also waits for an earlier Job on the branch. That timeout is the largest `creation_timeout_secs` among the session's branches, counted again for each branch.

A failed migration run fails the whole branch in these cases:

* The run that completes the branch's creation fails.
* The branch's database pod is replaced, and a run fails that was still going when the pod went, or that a session set before the new pod was ready.
* With an operator older than `3.242.0`, the branch's database pod is replaced after a set had already failed on it.

Sessions still waiting for the branch, and every later session on it, then fail with that run's error. Sessions already running on a ready branch keep running and aren't told, and lose the branch when its TTL runs out.

A failed branch stays failed: fix the migrations if their own error failed the run, delete the branch with `mirrord db-branches destroy`, and start the sessions again. The operator runs no more migrations on it, since a tool can record the failed migration on the database and then fail every later run that reaches it. Flyway does that for a migration it runs outside a transaction.

From operator `3.242.0`, a branch also runs one migration Job at a time. A new set waits up to 10 minutes for the previous Job to finish instead of failing on the migration tool's lock.

A failed run keeps the migrations it applied before the one that failed, since Flyway and Liquibase commit each migration on its own. A `container` run keeps whatever its command committed. The sets that run after it start from there.

With an older mirrord CLI, a session can take another session's run as its own. It then starts with the other's migrations instead of its own, or fails with the other's error. Give sessions on older CLIs that share a branch the same migrations, or start them one after another.

The `flavor` field selects what the Job runs. Pick by where your migrations live:

| Your migrations are... | Use |
| --- | --- |
| Flyway SQL files in the repository you're working in | `flavor: flyway` with `path` |
| Flyway SQL files baked into an image your CI publishes | `flavor: flyway` with `image` + `locations` |
| Liquibase changelogs in the repository you're working in | `flavor: liquibase` with `path` |
| Liquibase changelogs baked into an image your CI publishes | `flavor: liquibase` with `image` + `search_path` |
| Part of your app's own tooling (a migration script or framework CLI baked into the image) | `flavor: container` |
| Run by your app's own tooling, and import code from the repository you're working in (for example Alembic) | `flavor: container` with `path` + `remote` |

Using `migrations` requires the branch's `name` field to be set.

The branch's `creation_timeout_secs` covers the whole startup: cloning the source, pulling the migration image, and running the migrations. Raise it if your migrations are slow or your migration image is large. For a [copy-on-write](../db-branching.md#copy-on-write-branches) branch, the CLI also waits while its snapshot is built or pulled, and once that wait ends, the timeout starts over for the rest of the start.

## Carrying migration history onto the branch

`"copy": { "mode": "schema" }` copies table definitions and no rows—including the table (or tables) your migration tool records applied migrations in.

To carry the migration history onto the branch, name the history table under `tables` so its rows are copied along with its definition:

```json
{
  "copy": {
    "mode": "schema",
    "tables": {
      "flyway_schema_history": {}
    }
  }
}
```

Liquibase keeps two tables, and both have to come across:

```json
{
  "copy": {
    "mode": "schema",
    "tables": {
      "DATABASECHANGELOG": {},
      "DATABASECHANGELOGLOCK": {}
    }
  }
}
```

## Flyway migrations

Set `"flavor": "flyway"` to run versioned SQL files (`V1__create_users.sql`, `V2__add_orders.sql`, ...) with [Flyway](https://documentation.red-gate.com/flyway). Flyway records applied migrations in a `flyway_schema_history` table inside the branch, so re-runs apply only what's new.

Mind the interaction with `copy.mode`: Flyway refuses to migrate a schema that already has objects but no `flyway_schema_history` table. If your source database isn't itself Flyway-managed, use `"copy": { "mode": "empty" }` and let the migrations build the branch schema from scratch. If the source is Flyway-managed, `all` brings the history table's rows across with everything else and the Job applies only your newer files, and `schema` needs [special configuration](#carrying-migration-history-onto-the-branch).

| Field | Description |
| --- | --- |
| `path` | Local directory of migration files, resolved relative to your working directory. In [`services.<name>.migrations`](../db-branching.md#branches-defined-on-the-workload) of `mirrord-up.yaml`, resolved relative to the directory of that file, and in a service's `config_patch`, relative to its `run.directory` when set in `mirrord up`, or to the directory you run `mirrord preview up` or `mirrord preview sync` from, since they don't use `run`. Mutually exclusive with `locations`. |
| `locations` | Flyway locations inside `image` holding the migration files, for images with the SQL baked in. Mutually exclusive with `path`, and requires `image`. |
| `image` | Migration runner image. Optional with `path` (defaults to `ghcr.io/metalbear-co/mirrord-flyway` tagged with the operator's version from operator `3.248.0`, `flyway/flyway:13` on `3.232.0` through `3.247.0`, `flyway/flyway:12` on `3.182.0` through `3.231.0`), required with `locations`. |

Exactly one of `path` or `locations` is required. From operator `3.248.0` the default image carries the PostgreSQL, MariaDB and SQL Server drivers, and Flyway reaches MySQL branches over `jdbc:mysql://` with the MariaDB driver; a custom `image` must carry the driver for your dialect.

### From a local directory

With `path`, mirrord uploads the directory (up to 1 MiB compressed) and the Job runs the default Flyway image against it. This is the fit when the migration files live in the repository you're working in:

```json
{
  "feature": {
    "db_branches": [
      {
        "type": "pg",
        "version": "17",
        "name": "users-database-name",
        "connection": { "url": "DATABASE_URL" },
        "migrations": {
          "flavor": "flyway",
          "path": "./migrations"
        }
      }
    ]
  }
}
```

### From a migration image

With `locations`, nothing is uploaded: the SQL is already baked into a migration image (typically published by CI), and the Job runs that image with Flyway pointed at the in-image paths. This is the fit when your deployment pipeline already migrates the shared database by running such an image, and previews should run exactly the same artifact:

```json
{
  "migrations": {
    "flavor": "flyway",
    "image": "registry.example.com/my-migrations:latest",
    "locations": ["filesystem:/flyway/sql"]
  }
}
```

`locations` accepts multiple entries, joined into `FLYWAY_LOCATIONS`.

## Liquibase migrations

Set `"flavor": "liquibase"` to run [Liquibase](https://docs.liquibase.com) changelogs, in XML, YAML, JSON or formatted SQL. Liquibase records applied changesets in a `DATABASECHANGELOG` table inside the branch, so re-runs apply only what's new.

Liquibase starts from a single root changelog rather than scanning a directory, so `changelog_file` is required.

| Field | Description |
| --- | --- |
| `changelog_file` | Root changelog file, resolved inside the search root. Recorded in `DATABASECHANGELOG`, so changing it re-runs every changeset. |
| `path` | Local directory of changelog files, resolved relative to your working directory. In [`services.<name>.migrations`](../db-branching.md#branches-defined-on-the-workload) of `mirrord-up.yaml`, resolved relative to the directory of that file, and in a service's `config_patch`, relative to its `run.directory` when set in `mirrord up`, or to the directory you run `mirrord preview up` or `mirrord preview sync` from, since they don't use `run`. Mutually exclusive with `search_path`. |
| `search_path` | Liquibase search path inside `image`. Mutually exclusive with `path`, and requires `image`. |
| `image` | Migration runner image. Optional with `path` (defaults to `ghcr.io/metalbear-co/mirrord-liquibase` tagged with the operator's version from operator `3.248.0`, `liquibase/liquibase:4.33` before), required with `search_path`. |

Exactly one of `path` or `search_path` is required. The default image runs Liquibase 4.33 with the PostgreSQL, MariaDB and SQL Server drivers; a custom `image` must carry the driver for your dialect, and MySQL branches are reached over `jdbc:mariadb://`.

From operator `3.248.0` the default image prints `License service not loaded, cannot determine Liquibase Pro license status` at start. It has no Liquibase Pro jars, so the warning is expected and the migration goes on.

Mind the interaction with `copy.mode`: if your source database isn't itself Liquibase-managed, use `"copy": { "mode": "empty" }` and let the changelogs build the branch schema from scratch. If the source is Liquibase-managed, `all` brings both history tables across with everything else, and `schema` needs [special configuration](#carrying-migration-history-onto-the-branch).

### From a local directory

With `path`, mirrord uploads the directory (up to 1 MiB compressed) and the Job runs the default Liquibase image against it. `changelog_file` names the root changelog inside that directory, and `include` / `includeAll` paths resolve against it:

```json
{
  "feature": {
    "db_branches": [
      {
        "type": "pg",
        "version": "17",
        "name": "users-database-name",
        "connection": { "url": "DATABASE_URL" },
        "migrations": {
          "flavor": "liquibase",
          "path": "./changelog",
          "changelog_file": "db.changelog-master.xml"
        }
      }
    ]
  }
}
```

### From a migration image

With `search_path`, nothing is uploaded: the changelogs are already baked into an image, and the Job runs that image with Liquibase pointed at the in-image paths:

```json
{
  "migrations": {
    "flavor": "liquibase",
    "image": "registry.example.com/my-migrations:latest",
    "search_path": ["/liquibase/changelog"],
    "changelog_file": "db.changelog-master.xml"
  }
}
```

`search_path` accepts multiple entries, joined into `LIQUIBASE_SEARCH_PATH`; Liquibase looks for `changelog_file` under each in turn.

## Container migrations

Set `"flavor": "container"` to run your own image as the migration Job. This is the fit when migrations aren't standalone SQL files but part of your application's own tooling - for example an app image whose setup script runs the framework's migration command:

```json
{
  "migrations": {
    "flavor": "container",
    "image": "registry.example.com/my-app:latest",
    "command": ["bundle", "exec", "rake", "db:migrate"]
  }
}
```

| Field | Description |
| --- | --- |
| `image` | Full image reference for the migration container, including the tag. |
| `path` | *(Optional)* Local directory to upload into the container before `command` runs. Resolved like the [Flyway `path`](#flyway-migrations). Requires `remote`. See [Running your local code](#running-your-local-code). |
| `remote` | *(Optional)* Absolute path in the container that holds the uploaded directory. It can't be `/`, end with `/`, or be under a directory that mirrord uses, such as `/mirrord`. Requires `path`. |
| `ignore` | *(Optional)* More paths to leave out of the upload, as the lines of a `.gitignore` file in `path`. Requires `path`. |
| `command` | *(Optional)* Entrypoint command override. When unset, the image's own entrypoint runs. |
| `args` | *(Optional)* Entrypoint args override. |
| `env` | *(Optional)* Extra environment variables for the container. Entries here override inherited values of the same name. |

The container must exit 0 when migrations succeed; any other exit code fails the Job (and your session) with the container's logs as the error.

`command` and `args` are the Kubernetes container `command`/`args`, so anything a pod spec can run works here - as long as the image has it, or the [directory you upload](#running-your-local-code) does. Common shapes:

```json
"command": ["/app/bin/migrate"]
```

```json
"command": ["sh", "-c", "/app/bin/migrate && /app/bin/seed"]
```

Chain multiple scripts with `&&` so the first failure stops the chain and fails the Job.

### Running your local code

Some migration tools import your service's code. Alembic, for example, loads your models through `env.py`, so new migration files alone aren't enough. With `path` and `remote`, mirrord uploads a local directory into an image you already have, and the Job runs your working tree without a new image. This needs mirrord CLI `3.302.0` or later and operator `3.253.0` or later; with an older operator, the session fails with an error that says so.

```json
{
  "migrations": {
    "flavor": "container",
    "image": "registry.example.com/my-app:dev",
    "path": ".",
    "remote": "/app",
    "ignore": ["tests/", "docs/"],
    "command": ["alembic", "upgrade", "head"]
  }
}
```

The image still provides the interpreter and the installed dependencies, so build a new one when those change. It needs no shell and no `tar`, and it can run as a non-root user with a read-only root filesystem. That user must be able to read what the image has at `remote`.

**What the container sees.** `remote` becomes a mirror of your directory: your files replace the image's, and files that only the image has are gone, such as a migration from another branch. Paths that the ignore rules match keep the image's content, so an ignored `.venv` in `remote` still works. If the image keeps dependencies in `remote`, make sure an ignore rule matches them, or they're gone too. Nothing outside `remote` changes. Symlinks are uploaded as links, so what they point to must be in the directory or in the image.

The command starts in the image's own working directory. If that isn't where your tool expects to run, change it in the command: `["sh", "-c", "cd /app/service && alembic upgrade head"]`.

**What is left out.** The upload leaves out `.git`, `.jj`, `.env` and `.env.*` files, and every path that your git ignore rules match (`.gitignore`, `.git/info/exclude` and your global excludes file), even one that git tracks. `ignore` adds more, and its lines take precedence, so `"ignore": ["!.env.example"]` uploads a file that the other rules leave out. As in git, a `!` line can't bring back a file whose directory is ignored.

{% hint style="warning" %}
The operator keeps the upload in the cluster, on the branch and in a ConfigMap. Anyone who can read either one can read the uploaded files, so leave out files that hold credentials. The upload also carries the lines of your ignore files.
{% endhint %}

**Image pulls.** The Job also pulls the operator's image, for the program that unpacks the upload. If that image is in a private registry, the Job's pod needs a pull secret for it.

**Size limit.** The upload can be at most 1 MiB compressed. Above that, the session fails before it creates the branch, and the error names the largest paths. Leave out what the migrations don't import with `ignore`.

**Reusing a branch.** When a session reuses the branch and an uploaded file or an ignore rule changed, the migrations run again. An unchanged folder doesn't start a new run.

### The Job runs with your app's environment

The Job inherits the target container's `env` and `envFrom` (ConfigMaps and Secrets) automatically. This matters when the migration command boots your whole application - a Rails `rake db:migrate`, a Django `manage.py migrate` - and the app needs its full configuration to start: the Job gets the same environment as the app's own pods, with nothing copied into `migrations.env`. Secret-backed values stay Kubernetes refs; the operator never reads them.

The inherited environment includes your app's real database connection values, so the operator redirects them: every variable named in the branch's `connection` is set to the branch's value on the Job, taking precedence over the inherited one. Your migration tool reads its usual variable (`DATABASE_URL` for the Rails example above) and lands on the branch - the source database stays out of reach through every variable mirrord knows about.

If the operator cannot tell which variables carry the connection - a `connection` declared through a `secret`, `gcp_secret_manager`, or `aws_secrets_manager` source without `env_var_name` - the migration fails with an error rather than run with the source connection in the environment. Add `env_var_name` to the source, declare env-based connection params, or have the cluster admin disable `migrationEnv.inherit`.

On multi-container targets, the Job inherits from the container your target path names (`deployment/app/container/main`). Without a named container, it uses the container that defines one of the declared connection variables, falling back to the first container - so a sidecar listed ahead of your app doesn't donate its environment.

The Job's environment merges five layers; when the same name appears in several, the winner is, strongest first: your `migrations.env`, the injected `MIRRORD_DB_*`, the branch-redirected connection variables, the admin's `migrationEnv`, the inherited target environment. So a `migrations.env` entry is the escape hatch for any inherited or admin value that shouldn't apply to migrations (for example forcing `RAILS_ENV`).

### Admin control over the Job's environment

Cluster admins tune this behavior per database type - and per branch-config profile - with `migrationEnv` in the operator's Helm values:

```yaml
mysqlBranchConfig:
  dbPod:
    migrationEnv:
      inherit: true             # the default; set to false to give the Job only MIRRORD_DB_* and migrations.env
      env:
        - name: RAILS_ENV
          value: development
        - name: API_KEY
          valueFrom:
            secretKeyRef:
              name: migration-secrets
              key: api-key
      envFrom:
        - configMapRef:
            name: shared-migration-config
```

| Field | Description |
| --- | --- |
| `inherit` | Whether the Job inherits the target container's `env`/`envFrom`. Defaults to `true`. |
| `env` | Extra variables for every migration Job, in the plain Kubernetes `env` shape - `valueFrom` works, so secret values stay in-cluster. Entries override inherited values of the same name, but never the branch-redirected connection variables. |
| `envFrom` | Extra ConfigMap/Secret refs, appended after the target's own so their keys win on collisions. |

This is useful for values every migration needs but the target doesn't carry, or - with `inherit: false` - for handing the Job a fully admin-curated environment instead of the app's.

### Reaching the branch from your container

The operator injects the branch connection into the container as environment variables:

| Variable | Value |
| --- | --- |
| `MIRRORD_DB_HOST` | Branch database host. |
| `MIRRORD_DB_PORT` | Branch database port. |
| `MIRRORD_DB_USER` | The branch engine's default admin user. |
| `MIRRORD_DB_PASSWORD` | The branch's root password. Omitted when the branch has none. |
| `MIRRORD_DB_NAME` | The branch database name. |

Most tools don't need them: the app's usual connection variables are inherited and already redirected to the branch. The `MIRRORD_DB_*` vars are for explicit wiring when that's not enough:

- **Compose variables your tool reads**, with Kubernetes [`$(VAR)` expansion](https://kubernetes.io/docs/tasks/inject-data-application/define-interdependent-environment-variables/) in `env`, `command`, or `args` - for example `"env": { "DATABASE_URL": "mysql://$(MIRRORD_DB_USER):$(MIRRORD_DB_PASSWORD)@$(MIRRORD_DB_HOST):$(MIRRORD_DB_PORT)/$(MIRRORD_DB_NAME)" }`. This needs no changes to the image.
- **Read them from the environment in your script**: `psql -h "$MIRRORD_DB_HOST" ...` or an updated `db_setup.sh` that prefers `MIRRORD_DB_*` when present.

Note that these are the *branch's* credentials, deliberately not your source database's: the Job needs admin rights on the branch, and it must never touch the shared database.

### ClickHouse

ClickHouse branches run only `flavor: container`. mirrord refuses `flyway` and `liquibase` on them before it creates the branch.

A branch serves both ClickHouse protocols, and the operator injects the port of the native one:

| Your tool connects over | Port on the branch | Where it comes from |
| --- | --- | --- |
| The native protocol (`clickhouse-client`, `clickhouse+native://`) | `9000` | `MIRRORD_DB_PORT`, and the variables named in `connection` |
| HTTP (`clickhouse+http://`, `clickhousedb://`) | `8123` | Not injected, write it in `migrations.env` |

For example, for an app that connects over the native protocol with `DATABASE_URL`, and an Alembic setup that reads an HTTP address for `clickhouse-sqlalchemy` from `ALEMBIC_DATABASE_URL`:

```json
{
  "feature": {
    "db_branches": [
      {
        "type": "clickhouse",
        "name": "events",
        "connection": { "url": "DATABASE_URL" },
        "migrations": {
          "flavor": "container",
          "image": "registry.example.com/my-app:latest",
          "command": ["alembic", "upgrade", "head"],
          "env": {
            "ALEMBIC_DATABASE_URL": "clickhouse+http://$(MIRRORD_DB_USER):$(MIRRORD_DB_PASSWORD)@$(MIRRORD_DB_HOST):8123/$(MIRRORD_DB_NAME)"
          }
        }
      }
    ]
  }
}
```

`connection` must name a variable with the native address of the source. The operator connects to the source over it, also for `copy.mode: empty`.

{% hint style="warning" %}
The Job inherits a variable that `connection` doesn't name unchanged. If your migration tool reads the source's HTTP address from one, set that variable in `migrations.env`, or the migrations run against the source database.
{% endhint %}

On a ClickHouse entry of a `MirrordSplitConfig`, set `migrations` only once every developer who uses the entry has mirrord CLI `3.302.0` or later. Older CLIs refuse an entry that has it.

ClickHouse doesn't roll back schema changes, so a migration that fails halfway leaves its earlier statements on the branch.

### Composing the config in CI

A preview pipeline usually decides the image tag and the command when it prepares the config - what mirrord ultimately receives is a plain config like:

```json
{
  "migrations": {
    "flavor": "container",
    "image": "registry.example.com/my-app:build-1234",
    "command": ["bin/migrate"]
  }
}
```

How the pipeline fills those values in is up to it; mirrord config files also support [Tera templating](https://metalbear.com/mirrord/docs/config) for reading them from the environment in place.

## When migrations fail

A failed migration aborts your session, and the error mirrord prints is the Job's own log output - a Flyway error, or whatever your container wrote before exiting non-zero. To dig deeper in the cluster:

- The branch resource records the outcome: `kubectl get branchdatabases -n <namespace>` and look at `status.migrations` (phase, and the error text on failure).
- The Jobs are named `mirrord-migrations-<branch-uid>-<generation>`; `kubectl logs job/<name>` shows the full run, including successful ones.

Failures you may hit: a migration with a SQL error (fix the file and start again, after destroying a branch that failed as a whole), an edited already-applied Flyway file or Liquibase changeset on a reused branch (checksum conflict - fails your session only), an image rejected by the admin's `allowedImages` list, an image that can't be pulled, a `DATABASECHANGELOGLOCK` row left held by an interrupted Liquibase migration, a `container` upload over the size limit, a `remote` directory in the image that the Job's user can't read, or a `container` migration whose `connection` variables the operator cannot redirect (see [The Job runs with your app's environment](#the-job-runs-with-your-apps-environment)).

## Restricting migration images

Cluster admins can restrict which images are accepted with the per-database `dbPod.allowedImages` list in the operator's Helm values. The list applies to every migration image a user supplies — the `container` flavor's `image`, and any `migrations.image` override on the `flyway` or `liquibase` flavors, whether the migration files are uploaded or baked into the image — the same way it applies to branch database images. A disallowed image fails the migration with a clear error before anything runs.

The flavor defaults are not matched against the list; `dbPod.migrationImages.<tool>.registry` controls where those come from.

## Serving your own migration images

From operator `3.248.0` the default migration images come from `ghcr.io`, where earlier operators pulled them from Docker Hub. A cluster that can't pull from `ghcr.io` fails every Flyway and Liquibase migration with `ImagePullBackOff` after that upgrade, unless it mirrors the images first as below.

Point the chart at a registry that holds a mirror of the default runners, or your own build of one. `migrationImages.<tool>.registry` replaces the repository, and the operator pulls `<registry>:<tag>`. Without `migrationImages.<tool>.tag`, a setting of operator `3.248.0` and later, the tag is the upstream image's: `4.33` for Liquibase, `13` for Flyway from operator `3.232.0` and `12` on `3.182.0` through `3.231.0`. Without a `registry`, `tag` replaces the operator's version on the default image.

For a mirror of the upstream images, leave `tag` unset.

From operator `3.248.0` the defaults are MetalBear's own images, tagged with the operator's version. To mirror them, copy `ghcr.io/metalbear-co/mirrord-flyway:<operator version>` and `ghcr.io/metalbear-co/mirrord-liquibase:<operator version>` under that version before each upgrade, and set `migrationImages.<tool>.tag` to it in the same upgrade; each release's new tag reaches every node without `imagePullPolicy: Always`. An older operator ignores `tag` in the default `dbPod` and pulls the upstream tag, and refuses branches that use a profile setting it. The [image table](../../managing-mirrord/operator.md#feature-specific-images) lists the current defaults. A private registry also needs `imagePullSecrets`:

```yaml
operator:
  pgBranchConfig:
    dbPod:
      migrationImages:
        flyway:
          registry: registry.example.com/flyway
          tag: "3.248.0" # the operator's version; change it on each upgrade. Omit for a mirror of the upstream images
        liquibase:
          registry: registry.example.com/liquibase
          tag: "3.248.0" # the operator's version; change it on each upgrade. Omit for a mirror of the upstream images
      imagePullSecrets:
        - name: migration-registry-secret
```

* Set the block under every engine that runs Flyway or Liquibase (`pgBranchConfig`, `mysqlBranchConfig`, `mariadbBranchConfig`, `mssqlBranchConfig`, `cockroachdbBranchConfig`). A [profile](../db-branching.md#branch-config-profiles) is a complete `dbPod` of its own, so set it again in each profile that runs migrations.
* Publish the new tag before the upgrade that moves to it: an operator release that bumps an upstream tag, as `3.232.0` did for Flyway, or a new `tag`. A tag the registry lacks fails every migration on that tool with `ImagePullBackOff`.
* Pushing a rebuilt image under the same tag does not reach nodes that already hold it under the default `imagePullPolicy: IfNotPresent`. Set `dbPod.imagePullPolicy: Always`, the only cluster-wide option, which also makes every branch database pod pull its image again on each start. Otherwise publish the rebuild under a new tag and select it per branch with `migrations.image`.
* A rebuild runs `flyway` or `liquibase` from the `PATH`, has `/bin/sh` and `tar` to unpack the uploaded files, and carries the JDBC drivers your dialects need. Flyway reaches MySQL branches over `jdbc:mysql://`, which, without the MySQL driver, only the 2.x MariaDB driver accepts. With `bash` and `timeout`, Liquibase waits for the branch before it migrates; without them it starts at once. Run `flyway -v` or `liquibase --version` and one migration against the image before publishing it.

A single branch can instead name the full image, any tag, with `migrations.image`. Like every user-supplied image it must pass `dbPod.allowedImages` when the admin set that list:

```json
{
  "feature": {
    "db_branches": [
      {
        "type": "pg",
        "version": "17",
        "name": "users-database-name",
        "connection": { "url": "DATABASE_URL" },
        "migrations": {
          "flavor": "liquibase",
          "image": "registry.example.com/liquibase:4.33-patched",
          "path": "./changelog",
          "changelog_file": "db.changelog-master.xml"
        }
      }
    ]
  }
}
```
