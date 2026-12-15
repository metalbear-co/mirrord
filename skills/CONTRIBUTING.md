# Contributing

Paths in this file are relative to this directory of the mirrord repository.

## Fence tags for json and yaml blocks

Every fenced `json` or `yaml` block in a Markdown file carries one tag after the language in the fence info string, for example ` ```json mirrord `. The tag says whether the block is mirrord config and, for fragments, where it sits in the schema. Fences in other languages (`bash`, `toml`, `text`, ...) are not covered.

`.github/scripts/check_fence_tags.py` runs on every pull request, as the `skills-fence-tags` check of the mirrord repository's `bazel run //:lint`, and fails on an untagged block, a tag outside the set below, or a config block (`mirrord`, `mirrord=`, `mirrord-up`, `mirrord-up=`) that does not parse as strict JSON or YAML or contains a `...` placeholder. Fragment paths and the fragment's root keys are resolved against the schemas, so a path that does not exist or a key that is not a property at that path also fails. Config blocks are then validated against the same schemas (JSON Schema Draft 7): a complete block as a whole, a fragment as the subtree at its path. A fragment may leave out required sibling keys, but every value it has must validate. A failure names the file, the line and the path inside the block where validation failed. Run it locally with `bazel run //:lint -- skills-fence-tags` from the repository root, as CI does, and its tests with `bazel test //skills:check_fence_tags_test`.

The schemas default to the copies listed under [Fragment paths](#fragment-paths), which nothing updates in the mirrord repository. `--mirrord-schema <file>` and `--mirrord-up-schema <file>` replace them, and CI passes the `mirrord-schema.json` and `mirrord-up-schema.json` that the mirrord build generates at the repository root.

### Tag set

| Tag | Use for |
| --- | --- |
| `mirrord` | A complete `mirrord.json` (or its YAML form with `yaml mirrord`) |
| `mirrord=<path>` | A fragment of `mirrord.json` |
| `mirrord-up` | A complete `mirrord-up.yaml` |
| `mirrord-up=<path>` | A fragment of `mirrord-up.yaml` |
| `mirrord-invalid` | Config that is wrong on purpose, for example in troubleshooting docs |
| `chaos-rule` | A `mirrord chaos` rule, or part of one |
| `crd` | A mirrord custom resource (`MirrordPropertyList`, `MirrordSplitConfig`, ...), or part of one |
| `helm-values` | Helm values for the operator chart |
| `k8s` | Any other Kubernetes manifest (RBAC, ServiceAccount, ...) |
| `workflow` | CI pipeline config (GitHub Actions, GitLab CI, CircleCI) |
| `output` | Command output |
| `other` | Anything else. Prefer a specific tag when one fits |

Config blocks must parse: no `...` placeholders, no `//` comments, no trailing commas. Put explanations in the prose above the block. Template strings such as `"{{ key }}"` are fine inside quoted values.

### Fragment paths

`<path>` is the dotted schema path of the object the block's top-level keys belong to. Use `[]` for array items and `*` for map values. `mirrord=<path>` resolves against the schema given with `--mirrord-schema`, and `mirrord-up=<path>` against the schema given with `--mirrord-up-schema`. CI gives both flags the schemas at the repository root, as the start of this file says. Without the flags, both resolve against the copies in [`skills/mirrord-config/references/schema.json`](skills/mirrord-config/references/schema.json) and [`skills/mirrord-up/references/schema.json`](skills/mirrord-up/references/schema.json).

A block whose root keys are `copy` and `connection` sits inside one entry of `feature.db_branches`:

```json mirrord=feature.db_branches[]
{ "connection": { "url": "DATABASE_URL" }, "copy": { "mode": "schema" } }
```

A block whose root key is `run` sits inside one service of `mirrord-up.yaml`:

```yaml mirrord-up=services.*
run:
  command: ["node", "app.js"]
```

### Examples

| Info string | Example body |
| --- | --- |
| `json mirrord` | `{ "target": "deployment/api", "feature": { "network": { "incoming": "steal" } } }` |
| `yaml mirrord` | `target: deployment/api` |
| `json mirrord=feature.network.incoming` | `{ "mode": "steal" }` |
| `yaml mirrord-up` | `services: { api: { run: { command: ["node", "app.js"] } } }` |
| `yaml mirrord-up=services.*` | `target: { path: deployment/api }` |
| `json mirrord-invalid` | `{ "feature": { "network": { "incoming": "stael" } } }` |
| `json chaos-rule` | `{ "name": "slow db", "priority": 10, "selector": { "upstream": "db" }, "effect": { "latency": { "read_ms": 750 } } }` |
| `yaml crd` | `kind: MirrordPropertyList` |
| `yaml helm-values` | `operator: { kafkaSplitting: true }` |
| `yaml k8s` | `kind: ClusterRoleBinding` |
| `yaml workflow` | `on: [push, pull_request]` |
| `json output` | `{ "type": "Success", "warnings": [] }` |
| `json other` | `{ "globalPassThroughEnv": ["MIRRORD_*"] }` (a `turbo.json`) |

### Exempt files

These files are verbatim copies of files generated elsewhere (the operator chart's `values.yaml`, the mirrord config schemas and the configuration reference), so they are not tagged and the check skips them. Nothing in the mirrord repository updates them. Keep this list in sync with `EXEMPT` in `.github/scripts/check_fence_tags.py`. The docs sync keeps away from these files through the list in `.github/docs-sync-prompt.md` and the step "Check the files that Claude changed" of the root `.github/workflows/docs-sync.yaml`, so keep those in sync too.

- `skills/mirrord-config/references/configuration.md`
- `skills/mirrord-config/references/schema.json`
- `skills/mirrord-operator/references/values.yaml`
- `skills/mirrord-up/references/schema.json`

## Plugin version

A pull request that changes `skills/` or `.claude-plugin/`, the files that Claude Code installs, must raise `version` in `.claude-plugin/plugin.json`, because Claude Code caches an installed plugin by its version and updates it only when the version changes. `npx skills add` and `install.sh` clone the repository, so they get every change either way. The version check in the `plan` job of the mirrord repository's CI fails a pull request that changes either directory without raising the version above the one at its base. A pull request that only raises the version passes it.

Keep the version in `plugin.json` only. Don't set `version` in the plugin's entry in `.claude-plugin/marketplace.json`: [Claude Code's plugin marketplace docs](https://code.claude.com/docs/en/plugins/host-marketplace#release-a-new-version) say not to set it in both files, because `plugin.json` wins and the entry's copy is ignored. Leave `.codex-plugin/plugin.json` and `.cursor-plugin/plugin.json` at their own versions: nothing shows that Codex or Cursor cache a plugin by version.

## Docs sync

`.github/docs-sync-prompt.md` is the prompt for the root `.github/workflows/docs-sync.yaml`, which runs Claude weekly to update `skills/` for docs changes merged since the commit in `.github/docs-sync-sha` and opens a pull request from `auto/docs-sync`. The prompt repeats the fence tag rules and the exempt files list above, so update it when either changes. It leaves `.claude-plugin/plugin.json` alone because the workflow raises the plugin version itself. Leave `.github/docs-sync-sha` to that workflow, and edit it by hand only when a run fails because the recorded commit is missing from `main` (see "Syncing the skills with the docs" in the root `CONTRIBUTING.md`).

When the version check fails in the merge queue after the pull request passed, another pull request that changes the plugin took the same or a higher version first: it either merged or is ahead in the queue. Raise the version above the one that the error names, which is the base's. Once the other pull request has merged, merge `main` into the branch first, so that the branch has its version.
