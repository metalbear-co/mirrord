# mirrord docs

This directory of the mirrord repository contains the source for the [mirrord docs site](https://metalbear.com/mirrord/docs) Documentation tab, built by [GitBook](https://gitbook.com/) from the Markdown under `docs/`.

> **NOTE** The Configuration tab is generated from doc comments in `mirrord/config/src` (published onto the `docs` branch by the release workflow), and the Changelog tab comes from each product's `CHANGELOG.md`. Fix them there rather than here.

## Structure

The root of the GitBook docs is `./docs`, as defined in `.gitbook.yaml`. See [the GitBook docs](https://gitbook.com/docs/getting-started/git-sync/content-configuration) for more info.

- When creating a new page, update `./docs/SUMMARY.md`. New folders should have a `README.md` overview page.
- A page's label in `docs/SUMMARY.md` is its title, and an optional quoted title after the path is its sidebar text. GitBook ignores `title` front matter, but `mirrord mcp` shows it, so keep it equal to the label.
- `description` front matter is the meta description and subtitle: one sentence on what the page is for, in 200
  characters or fewer (GitBook cuts a longer description at 200 characters, in the middle of a word).
- Open the body with a `# Title` line matching the label; without it, GitBook renders `##` as `<h3>`. Do not skip heading levels.
- A moved or renamed page gets a redirect in `.gitbook.yaml`. Point it at an existing page, never at another redirect.

## Plan tags and linting

Every feature page under `docs/using-mirrord`, `docs/sharing-the-cluster`, and `docs/use-cases` must list at least one of `oss`, `team`, or `enterprise` in its `tags` front matter, alongside `alpha` or `beta` where relevant. `mirrord mcp` reads these tags to tell users which plan a feature needs. Run `bazel run //:lint -- docs-plan-tags` (or `python3 .github/scripts/check_plan_tags.py` from this directory) to verify.

## Publishing and previews

GitBook syncs `docs/` on `main` (and the Guides space syncs root `guides/` the same way). A merged change goes live once GitBook imports its merge commit, while `mirrord mcp` gets it with the next mirrord release. Because pages go live before a release ships, a page for an unreleased change (including operator features) must name the versions expected to ship it.

There is no local site build; a pull request into `main` from a branch of this repository gets a `GitBook (./docs) - metalbear.com/mirrord/docs/` preview status (visible to GitBook account holders; fork PRs get no preview). Space settings live in the [GitBook platform](https://app.gitbook.com). GitBook cannot push directly to `main`, so always make content changes here rather than in the GitBook editor.

GitBook reports imports as two commit statuses: `GitBook (./docs)` and `GitBook (./docs) - metalbear.com/mirrord/docs/` (and the `guides` equivalents). No CI job waits for them. If an import fails, trigger a resync from the space's Git Sync settings in GitBook, or merge a subsequent commit changing `docs/` (or `guides/`), which re-imports all content. To take a page off the site, merge a revert of its PR. If GitBook cannot sync `main`, point the space's Git Sync back at `docs-published` or `guides-published` (no project directory, GitHub -> GitBook initial sync direction).

## Changes That Reach Several Pages

A change in behavior can make pages false that it does not touch: search `docs/` for the config field, flag, or Helm value it alters, and fix every page that describes it.

A new database engine or queue service goes into every list of its siblings, including a row in `docs/reference/feature-matrix.md` and the lists in `docs/sharing-the-cluster/queue-splitting.md`. Some lists name only a few siblings, so search for several (`grep -rliE 'MariaDB|ClickHouse|Spanner' docs`, `grep -rliE 'RabbitMQ|BullMQ|Temporal' docs`). An engine with a default branch image also gets a row in the default images table in `docs/managing-mirrord/operator.md`.

## Diagrams and style

All diagrams use one style — read [DIAGRAMS.md](DIAGRAMS.md) before adding or changing one.

Readers are engineers scanning for an answer. Write terse and factual prose:

- Change as little as possible. Tighten or correct a sentence before adding one, and leave a sentence alone once it is true.
- State the behavior without rationale asides or consequences that already follow from the page.
- Mirror the closest sibling page: its sections, their order, and its hints.
- Use plain English, American spelling, and Oxford commas.
