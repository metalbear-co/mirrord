// Review gate: does this pull request qualify for approval on the AI reviews alone?
// The answer is posted as a neutral "Review gate" check. In enforce mode a cleared
// pull request is also approved by the cubby-mb app; in shadow mode nothing else
// happens. The policy (limits and path lists) is .github/review-gate.json.
//
// `collect` reads the pull request through the GitHub API, `judge` turns what it read
// into the list of reasons a human review is needed (empty means cleared), and the
// export posts the check and withdraws approvals that no longer hold. `approve` runs
// as a separate workflow step with the app's token. No code from the pull request runs
// here.
'use strict'

// The two reviewers. `login` is the author login GraphQL reports for the app, `rest`
// the one REST reports. `summary` is how the comment each posts per review begins;
// that comment names the commit it reviewed. `blocking` and `known` match the severity badge on an
// inline finding: Greptile uses P0 to P3 plus a security badge, Qodo High to Low.
const GREPTILE = { login: 'greptile-apps', summary: '<!-- greptile_summary -->', blocking: /alt="(P0|P1|security)"/, known: /alt="P[0-3]"/ }
const QODO = { login: 'qodo-code-review', rest: 'qodo-code-review[bot]', summary: '<h3>Code Review by Qodo</h3>', blocking: /badge\/(High|Medium)-/, known: /badge\/(High|Medium|Low)-/ }
// Greptile ends its summary with its confidence that the change is safe to merge, 0 to 5.
const CONFIDENCE = /<!-- greptile_confidence_score:(\d) -->/g
// The gate's approvals are the reviews by this app that start with this text. Other
// workflows approve through the same app.
const APPROVER = 'cubby-mb[bot]'
const APPROVAL = 'Review gate:'

module.exports = async ({ github, context, core }) => {
  const { owner, repo, number } = context.issue
  const enforce = process.env.REVIEW_GATE_MODE === 'enforce'
  let pr, reasons
  const evaluate = async () => {
    pr = (await github.rest.pulls.get({ owner, repo, pull_number: number })).data
    try {
      reasons = judge(await collect(github, { owner, repo, pr }), require('../review-gate.json'))
    } catch (error) {
      reasons = [`the gate could not evaluate it: ${error.message}`]
    }
    return enforce && pr.state === 'open' && reasons.length === 0
  }
  let cleared = await evaluate()
  if (pr.state !== 'open') return core.info('Not open; nothing to do.')

  // An approval by the gate stands only for the head commit, while that commit is cleared,
  // in enforce mode. Every run withdraws the others with the workflow token, so withdrawing
  // never depends on the app.
  const stands = (review) => cleared && review.commit_id === pr.head.sha
  const approvals = (await github.paginate(github.rest.pulls.listReviews, { owner, repo, pull_number: number, per_page: 100 }))
    .filter((r) => r.user?.login === APPROVER && r.state === 'APPROVED' && r.body?.startsWith(APPROVAL))
  // A bot posts its summary a few seconds before its inline findings, so a pull request
  // about to be approved is judged again once they have had time to arrive.
  if (cleared && !approvals.some(stands)) {
    await new Promise((resolve) => setTimeout(resolve, 30000))
    cleared = await evaluate()
  }
  for (const review of approvals.filter((r) => !stands(r))) {
    await github.rest.pulls.dismissReview({ owner, repo, pull_number: number, review_id: review.id, message: `${APPROVAL} this approval no longer holds, see the Review gate check.` })
  }
  // Names the commit for the workflow's approve step.
  if (cleared && !approvals.some(stands)) core.setOutput('approve', pr.head.sha)

  const verdict = reasons.length === 0
    ? 'This pull request could be approved on the AI reviews alone.'
    : `This pull request needs a human review:\n- ${reasons.join('\n- ')}`
  core.info(verdict)
  // Neutral never blocks a merge. In shadow mode the title is the same for every verdict,
  // so the check steers no reviewer; the verdict is on the details page and in the external id.
  await github.rest.checks.create({
    owner, repo, name: 'Review gate', head_sha: pr.head.sha, status: 'completed', conclusion: 'neutral',
    external_id: `pr=${number};cleared=${reasons.length === 0 ? 1 : 0}`,
    output: {
      title: !enforce ? 'shadow mode, see details' : cleared ? 'cleared on the AI reviews' : 'needs a human review',
      summary: verdict.slice(0, 60000),
    },
  })
}

/** Its own workflow step, so that the app's token is minted only for a commit the gate has cleared. */
module.exports.approve = async ({ github, context }, commit) => {
  const { owner, repo, number } = context.issue
  await github.rest.pulls.createReview({ owner, repo, pull_number: number, commit_id: commit, event: 'APPROVE', body: `${APPROVAL} approved on the AI reviews alone. Greptile and Qodo reviewed this commit and the pull request meets every rule of the gate.` })
}

/** Everything `judge` needs, read from the GitHub API. */
async function collect(github, { owner, repo, pr }) {
  const of = { owner, repo, per_page: 100 }
  const permission = pr.user.type === 'User' && (await github.rest.repos.getCollaboratorPermissionLevel({ owner, repo, username: pr.user.login })).data.permission
  const { repository } = await github.graphql(
    `query($owner: String!, $repo: String!, $number: Int!) { repository(owner: $owner, name: $repo) { pullRequest(number: $number) {
      comments(first: 100) { pageInfo { hasNextPage } nodes { ...text } }
      reviewThreads(first: 100) { pageInfo { hasNextPage } nodes { comments(first: 1) { nodes { ...text } } } }
    } } }
    fragment text on Comment { author { __typename login } body userContentEdits(first: 100) { totalCount nodes { editor { __typename login } } } }`,
    { owner, repo, number: pr.number })
  const { comments, reviewThreads } = repository.pullRequest
  // `author` is set only for an app: a person's account can carry the same login as one.
  // A comment counts as the bot's own words only if nobody else ever edited it.
  const bot = (actor) => (actor && actor.__typename === 'Bot' ? actor.login : null)
  const text = (c) => {
    const author = bot(c.author)
    const edits = c.userContentEdits
    return { author, body: c.body, untouched: edits.totalCount === edits.nodes.length && edits.nodes.every((e) => author && bot(e.editor) === author) }
  }
  return {
    pr,
    authorCanWrite: permission === 'admin' || permission === 'write',
    events: await github.paginate(github.rest.issues.listEvents, { ...of, issue_number: pr.number }),
    reviews: await github.paginate(github.rest.pulls.listReviews, { ...of, pull_number: pr.number }),
    files: await github.paginate(github.rest.pulls.listFiles, { ...of, pull_number: pr.number }),
    comments: comments.nodes.map(text),
    findings: reviewThreads.nodes.map((t) => text(t.comments.nodes[0])),
    truncated: comments.pageInfo.hasNextPage || reviewThreads.pageInfo.hasNextPage,
  }
}

/** The reasons this pull request needs a human review; none means it is cleared. Pure: no I/O. */
function judge({ pr, authorCanWrite, events, reviews, files, comments, findings, truncated }, policy) {
  const head = pr.head.sha
  const sameRepo = pr.head.repo?.full_name === pr.base.repo.full_name
  // Events are the pull request's history, so these rules never clear: a human-review label
  // still counts after it is removed, and a request for changes after it is dismissed.
  const happened = (event, also = () => true) => events.some((e) => e.event === event && also(e))
  const person = (r) => r.user?.type === 'User'

  const names = (f) => [f.filename, f.previous_filename].filter(Boolean)
  const protectedFiles = files.filter((f) => names(f).some((n) => matchesAny(n, policy.protected)))
  // A file is left out of the line count only if it is generated or a changelog fragment under both its names.
  const lines = files.filter((f) => !names(f).every((n) => policy.uncounted.some((rule) => under(n, rule)))).reduce((n, f) => n + f.changes, 0)
  // No patch means GitHub shows no diff: a binary, or a change too large to render.
  // A rename that changes nothing has no patch either, and is fine.
  const opaque = files.filter((f) => f.patch === undefined && !(f.status === 'renamed' && f.changes === 0))

  // Each bot's newest summary of the head commit, written by the bot and edited by nobody else.
  const summaryOf = (bot) => comments.filter((c) => c.author === bot.login && c.untouched && c.body.trimStart().startsWith(bot.summary) && c.body.includes(head)).pop()
  const greptile = summaryOf(GREPTILE)
  const scores = greptile ? [...new Set(Array.from(greptile.body.matchAll(CONFIDENCE), (m) => Number(m[1])))] : []
  const qodo = summaryOf(QODO) || reviews.some((r) => r.user?.login === QODO.rest && r.commit_id === head)

  // A finding blocks if it carries a blocking badge, no badge the gate knows, or a person's edit.
  // It keeps blocking after it is fixed or its thread is resolved.
  const blocking = findings.filter((f) => [GREPTILE, QODO].some((bot) => f.author === bot.login && (bot.blocking.test(f.body) || !bot.known.test(f.body) || !f.untouched)))

  const list = (items) => items.map((f) => `\`${f.filename}\``).slice(0, 20).join(', ')
  return [
    [!authorCanWrite, 'it was opened by a bot or by someone without write access'],
    [!sameRepo, 'its branch lives in a fork'],
    [pr.draft, 'it is a draft'],
    [pr.base.ref !== pr.base.repo.default_branch, `it targets \`${pr.base.ref}\`, not the default branch`],
    [happened('base_ref_changed'), 'its base branch was changed since it was opened'],
    [happened('labeled', (e) => e.label.name === policy.humanLabel), `someone asked for a human review with the \`${policy.humanLabel}\` label`],
    [reviews.some((r) => person(r) && r.state === 'CHANGES_REQUESTED') || happened('review_dismissed', (e) => e.dismissed_review.state === 'changes_requested'), 'a person requested changes'],
    [happened('review_dismissed', (e) => e.actor?.type === 'User' && e.dismissed_review.state === 'approved'), 'a person dismissed an approval'],
    [files.length !== pr.changed_files, 'GitHub did not list all of its changed files'],
    [protectedFiles.length, `it touches a protected path: ${list(protectedFiles)}`],
    [opaque.length, `it changes files with no visible diff: ${list(opaque)}`],
    [lines === 0, 'it changes no lines outside generated and changelog files'],
    [lines > policy.maxLines, `it changes ${lines} lines; the limit is ${policy.maxLines}`],
    [truncated, 'it has more than 100 comments or review threads'],
    [happened('comment_deleted'), 'a comment on it was deleted'],
    [!greptile, 'Greptile has not reviewed the latest commit; comment `@greptileai` to ask'],
    [greptile && scores.length !== 1, 'Greptile gave no confidence score for the latest commit'],
    [scores.length === 1 && scores[0] < policy.minGreptileConfidence, `Greptile's confidence score is ${scores[0]}/5; the gate needs ${policy.minGreptileConfidence}/5`],
    [!qodo, 'Qodo has not reviewed the latest commit; comment `/agentic_review` to ask'],
    [blocking.length, `the bots raised ${blocking.length} blocking finding(s): Greptile P0, P1 or security, Qodo High or Medium, one with no badge the gate knows, or one edited by a person`],
  ].filter(([failed]) => failed).map(([, reason]) => reason)
}

// Path rules. A rule is a path from the repository root: a directory if it ends with a
// slash, otherwise one file. In the protected list, a rule without any slash instead
// matches a file or directory of that name anywhere in the tree.
const under = (path, rule) => (rule.endsWith('/') ? path.startsWith(rule) : path === rule)
const matches = (path, rule) => (rule.includes('/') ? under(path, rule) : path.split('/').includes(rule))
const matchesAny = (path, rules) => rules.some((rule) => matches(path, rule))

module.exports.judge = judge
