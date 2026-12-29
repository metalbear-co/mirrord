# Metalbook

A docs site built from the same Markdown files that GitBook uses: `docs/` and `guides/` of this repository, the generated configuration pages on the `docs` branch, and the changelogs in `metalbear-co/docs-changelog`. Nothing here changes those files.

It's a trial. `metalbear.com/mirrord/docs` is served by GitBook, and every page here tells search engines to stay away until `published: true` is set in `sites/mirrord/metalbook.yaml`.

Cloudflare Pages builds a preview for branches whose name starts with `docs-preview/`, when this folder, `docs/` or `guides/` changes, and links it on the pull request. The branch needs this folder to build. The project is in `environments/cloudflare/docs_previews.tf` of the infra repository. The address of a preview is `<branch>.mirrord-docs.pages.dev/mirrord/docs`, with a hyphen for each character of the branch name that isn't a letter or a digit. A preview shows the `docs/` and `guides/` of its own branch.

## Run it

It needs Node.js at the version in `.node-version`. Run `npm ci` once in this folder, then:

| Command | What it does |
| --- | --- |
| `npm run build` | Builds the whole site into `dist/`, a few seconds |
| `npm run preview` | Shows the built site on http://localhost:4401/mirrord/docs |
| `npm run dev` | Shows edits to the pages as you save them, on http://localhost:4400/mirrord/docs. Search needs a build |
| `npm run sync` | Fetches the newest pages, changelogs and release tags |
| `npm run check` | Compares the build with the live docs (addresses, titles, headings, links), and checks what search engines read |
| `npm run numbers` | Finds version numbers that were guessed before a release and are wrong, and writes a patch that corrects them |
| `npm run versions` | Writes a patch that deletes version notes older than 12 months from the docs. `-- --older-than 6` picks another age |

The first run also does `npm run sync`. The version numbers of operator tickets need a checkout of the operator repository next to this one, and stay "Not released yet" without it.

## Change something

| To change | Edit |
| --- | --- |
| A page, a picture or the sidebar | The Markdown and `SUMMARY.md` in `docs/` and `guides/`, as for GitBook |
| A changelog | Nothing. The changelog files are read as they are, and What's new, the feed and the version list follow |
| A diagram | `sites/mirrord/stages/*.stage.yaml` |
| A before and after block | `sites/mirrord/compares/*.compare.yaml` |
| A support table | `sites/mirrord/support/*.support.yaml` |
| The page "Features by plan" | `sites/mirrord/plans.yaml`: one line per feature. The build compares it with the plan tags of the pages, and names a paid page that has no line |
| Preview pictures for shared links | Nothing. Each page gets one from its title, description and first diagram |
| What Google shows for a page | `sites/mirrord/search.yaml`: a title and a description per page. The page keeps its own title |
| The tiles above the menu, the icons in it | `pins` and `groups` in `sites/mirrord/metalbook.yaml` |
| The stage of a feature | The table on the Feature Support Matrix page, as today. The cards are drawn from it |
| Colors, fonts, logo | `sites/mirrord/theme/` |
| Tabs, products, redirects, broken links | `sites/mirrord/metalbook.yaml` |

A page that says "operator 3.170.0 or later" gets a version badge by itself, as long as the changelog has that release.

## Version numbers in the text

Write them as today. The build takes them out of the sentence when it is safe:

| In the file | On the page |
| --- | --- |
| From operator 3.248.0, a copy is faster. | `3.248+` A copy is faster. |
| You can set a limit (operator 3.241.0 or later). | You can set a limit `3.241+`. |
| The mode exists. It needs CLI 3.258.0 or later. | The mode exists. `CLI 3.258+` |
| It needs CLI 3.298.0 and operator 3.245.0 or later. | `CLI 3.298+` `3.245+` |
| Operators before 3.241.0 have no limit. | nothing |

A small colored tag stands where the number was. A number alone is the operator, and every other product has its name in front (`tag` in `metalbook.yaml`). When a reader points at a tag or taps it, a card shows the full version, its release date and a link to what changed, and the sentence it is about lights up. A tag goes away for a reader who picked a version that already has it. A paragraph that only says what a feature needs becomes one line, such as "Needs Operator 3.222.0, mirrord CLI 3.275.0 or later". When it is about two settings, each gets a line of its own. A Helm value that has to be set stays in the line. A number in the middle of a sentence is taken out as well: "does it from operator 3.247.0" reads "does it", and the tag says `3.247+`. What only older versions do is hidden, until a reader picks such a version. A number stays in its sentence in a list of what you need, in advice about upgrading, and where the sentence would be wrong without it. The rules are in `engine/lib/quiet.mjs` and `engine/lib/quiet-rest.mjs`. After six months (`versions: forget`) the tag goes too, and only the list at the top of the page keeps the version.

Numbers stay in "Prerequisites", in tables, and in sentences that would mean something else without them. Once in a while, `npm run versions` cleans the files themselves. It writes one patch per docs branch and lists the notes only a person can change.

When a reader picks a version, sentences and sections that need a newer one fold behind a "needs Operator 3.241.0" button. This happens in the browser, so the page itself always holds the full text.

## Write about something that is not released yet

Never guess the number. Name the product, and put the ticket in braces:

```md
This needs operator {version: INT-1606} or later.
```

Until the release, the page says "the next operator release" with a "Not released yet" badge. After it, the build puts the real version there. Git tells which one: it is the first release that has the ticket's code. Only commits with a changelog note for users count, so a test for the same ticket changes nothing.

| In the braces | Use it when |
| --- | --- |
| `INT-1606` | Almost always |
| `#3212`, the pull request in the product's repository | The ticket comes out in several parts |
| `when Pub/Sub is slow to answer`, words from the changelog entry | There is no ticket |

| The build says | Do |
| --- | --- |
| The note is listed under "Not released yet" | Nothing. When the release is already out, check the ticket number |
| The ticket came out in several releases | Nothing when the first one is right, else name the pull request |
| "is a guess, it is not released yet" | Someone typed a number ahead of the release. Write a note instead |
| "was never released" | Correct the number |

### Check the numbers that are already there

```bash
npm run sync
npm run numbers
```

It looks at each number that was written around its release, reads the ticket from the commit that added it, and compares the number with the release that has the ticket's code. It writes the corrections to `version-numbers-<branch>.patch`, and replaces notes that are released by their number. Nothing in the docs is changed until you apply the patch. A commit without a ticket cannot be checked.

GitBook would show the braces as they are. Until the move, use notes only on a branch that waits for the release. Before it merges, `npm run numbers` on that branch writes a patch with the real numbers.

## Add a diagram

Copy a file in `sites/mirrord/stages/`. `replaces` names the picture it takes over (one name or a list). Two files with the same `replaces` are shown one after the other, for a picture that held too much; `after: {page, heading}` places a new one under a heading.

Look at it without the site. This draws every step into one picture and lists what does not fit:

```bash
npm run stage -- kafka-two-developers
```

Add `--dark` to see it in the dark theme. A diagram needs nothing extra for that: every color has a light and a dark value in `PALETTE`, at the top of `engine/lib/stage.mjs`.

- `->` is a normal arrow and `~>` is a mirrord arrow.
- A send that starts with `+` waits for the ones before it. Without it, sends on different arrows start together.
- A message that ends in `*` is copied, so one stays behind.
- `view` is what the reader sees first: `steps` or `full` (the whole picture).
- `like: kafka-two-developers` starts from another file. Write only what differs, use `words: {Kafka topic: queue}` to swap words, and set a key to `null` to drop it.

| Setting | What it does |
| --- | --- |
| `size` | Width and height of the picture. Keep the width near 980, so text stays readable |
| `zones` | A labeled area behind the parts, such as a cluster: `label`, `box: [x, y, width, height]`, `color`, `logo`, and `labelAt: [right, down]` when an arrow would run through the label |
| `actors: kind` | The shape: `service`, `browser`, `app`, `laptop`, `queue`, `router`, `database` or `card` |
| `actors: at`, `size` | The middle of the shape, and its width and height |
| `actors: color` | `violet`, `coral`, `sky`, `teal`, `yellow` or `ink`. One person or thing keeps one color |
| `actors: icon` | For a `service`: `shop`, `gear`, `user`, `globe`, `ai`, `git`, `cloud`, `file`, `key`, `clock`, `box`, `terminal`, `chart`, `test`, `gate` |
| `actors: slots`, `rules` | For a `router`: how many messages it holds, and its lines. `message` names what lights a line up |
| `actors: lines` | For a `card`: a few lines, in code letters unless `code: false`. Spaces at the start of a line indent it |
| `actors: chips` | Where messages rest inside the part, `[right, down]` from its middle, when they would cover its text |
| `actors: from`, `until` | The first and the last step that shows this part. Arrows take the same two |
| `arrows` | Per arrow, `sides: [bottom, top]`, `via` (corner points), `bend`, `shift`, `number` (where its step number sits, 0 to 1) |
| `messages` | The letter or short label, color and meaning of each thing that moves. `start` puts it somewhere before step 1 |
| `steps: point` | A speech bubble: `at`, `say`, `side`, `width` in letters, `shift`, and `late: true` to wait for the messages. Quote a text that has a comma |
| `steps: mark` | `ok`, `no` or `wait` on a part, once the messages have landed |
| `steps: clear` | Parts whose messages are done and disappear |

The build lists wrong names, texts that do not fit, parts that overlap, bubbles that cover something, and arrows that cross or run through a part. The speeds are at the top of `engine/src/scripts/stage.js`.

The page always contains the finished picture and the steps as text, so readers without JavaScript and search engines get everything.

## Change a support table

Each cell of `sites/mirrord/support/*.support.yaml` says yes, no, partly or unknown, links to a heading, and keeps the words of the docs that prove it:

```yaml
body: { is: yes, at: "#setting-a-filter", note: from operator 3.201.0, proof: "Use `jq_filter` to match on the message body" }
```

When somebody rewrites that sentence in the docs, the build names the cell, so the table cannot go stale unseen. `npm run support` runs only this check. The format is described at the top of `engine/lib/support.mjs`.

## Another book

`engine/` holds no mirrord pages or settings. Add `sites/<name>/metalbook.yaml` and run with `METALBOOK_SITE=<name>`. This has not been tried with a second book yet, and the mirrord mirror on laptops and routers still lives in the engine.

## Add a before and after block

Copy a file in `sites/mirrord/compares/`. It tells one short story twice, line by line:

```yaml
heading: With and without a DB branch
title: Alice tries a migration that drops a column
above: {page: /sharing-the-cluster/db-branching, heading: choose-your-database}
left: On the shared database
right: On a DB branch
rows:
  - same: Her migration drops the `email` column.
  - [The column is gone for the whole team., The column is gone in her branch only.]
result: [One test stops the team, Break anything you like]
```

`heading` is the name in the list on the right. `above` names the heading the block goes above, and a list there puts the block on several pages. A `same` line is true on both sides, and a pair is what differs. Quote a text that has a comma. The build lists missing or unknown settings, lines that are too long, and a heading that does not exist.

The block is a real table in the page, and a Markdown table in the plain copy for AI tools.
