// Review gate: does this pull request qualify for approval on the AI reviews alone?
// The answer is posted as a neutral "Review gate" check. In enforce mode a cleared
// pull request is also approved by the cubby-mb app; in shadow mode nothing else
// happens. The policy (limits and path lists) is .github/review-gate.json.
//
// `collect` reads the pull request through the GitHub API, `judge` turns what it read
// into the list of reasons a human review is needed (empty means cleared), and the
// export posts the check and withdraws approvals that no longer hold. `approve` is a
// separate workflow step with the app's token. No code from the pull request runs here.
'use strict'

const GREPTILE = 'greptile-apps'
const QODO = 'qodo-code-review'
// Greptile's summary comment ends with its confidence that the change is safe to merge,
// 0 to 5, and the commit it reviewed.
const GREPTILE_VERDICT = /<!-- greptile_confidence_score:(\d) -->\s*<sub>.*\/commit\/([0-9a-f]{40})\).*<\/sub>\s*$/
// The severity badge on a finding: Greptile uses P0 to P3 plus security, Qodo High to Low.
const BLOCKING = /alt="(P0|P1|security)"|badge\/(High|Medium)-/
const HARMLESS = /alt="P[23]"|badge\/Low-/
// The gate's approvals are the reviews by this app that start with this text; other
// workflows may approve through the same app.
const APPROVER = 'cubby-mb[bot]'
const APPROVAL = 'Review gate:'

module.exports = async ({ github, context, core }) => {
  const { owner, repo, number } = context.issue
  const { data: pr } = await github.rest.pulls.get({ owner, repo, pull_number: number })
  if (pr.state !== 'open') return core.info('Not open; nothing to do.')
  if (pr.head.repo?.full_name !== pr.base.repo.full_name) return core.info('From a fork, which always needs a human review.')

  let reasons
  try {
    reasons = judge(await collect(github, { owner, repo, pr }), require('../review-gate.json'))
  } catch (error) {
    reasons = [`the gate could not evaluate it: ${error.message}`]
  }

  // An approval by the gate stands only for the head commit, while that commit is cleared, in
  // enforce mode. Every run withdraws the others with the workflow token, so withdrawing never
  // depends on the app.
  const enforce = process.env.REVIEW_GATE_MODE === 'enforce'
  const cleared = reasons.length === 0
  const stands = (review) => enforce && cleared && review.commit_id === pr.head.sha
  const approvals = (await github.paginate(github.rest.pulls.listReviews, { owner, repo, pull_number: number, per_page: 100 }))
    .filter((r) => r.user?.login === APPROVER && r.state === 'APPROVED' && r.body?.startsWith(APPROVAL))
  for (const review of approvals.filter((r) => !stands(r))) {
    await github.rest.pulls.dismissReview({ owner, repo, pull_number: number, review_id: review.id, message: `${APPROVAL} this approval no longer holds, see the Review gate check.` })
  }
  // Names the commit for the workflow's approve step.
  if (enforce && cleared && !approvals.some(stands)) core.setOutput('approve', pr.head.sha)

  const verdict = cleared
    ? 'This pull request could be approved on the AI reviews alone.'
    : `This pull request needs a human review:\n- ${reasons.join('\n- ')}`
  core.info(verdict)
  // Neutral never blocks a merge. In shadow mode the title is the same for every verdict, so the
  // check steers no reviewer; the verdict is on the details page and in the external id.
  await github.rest.checks.create({
    owner, repo, name: 'Review gate', head_sha: pr.head.sha, status: 'completed', conclusion: 'neutral',
    external_id: `pr=${number};cleared=${cleared ? 1 : 0}`,
    output: {
      title: !enforce ? 'shadow mode, see details' : cleared ? 'cleared on the AI reviews' : 'needs a human review',
      summary: verdict,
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
  const all = (method, key = 'pull_number') => github.paginate(method, { owner, repo, [key]: pr.number, per_page: 100 })
  const { repository } = await github.graphql(
    `query($owner: String!, $repo: String!, $number: Int!) { repository(owner: $owner, name: $repo) { pullRequest(number: $number) {
      comments(first: 100) { nodes {
        author { __typename login } body
        edits: userContentEdits(first: 100) { totalCount nodes { editor { __typename login } } }
        oldest: userContentEdits(last: 1) { nodes { diff } }
      } }
    } } }`,
    { owner, repo, number: pr.number })
  // A bot's comments that nobody else ever edited: their text now, and as first posted.
  // The type matters because a person's account can carry the same login as an app.
  const commentsBy = (login) => {
    const isBot = (actor) => actor?.__typename === 'Bot' && actor.login === login
    return repository.pullRequest.comments.nodes
      .filter(({ author, edits }) => isBot(author) && edits.totalCount === edits.nodes.length && edits.nodes.every((e) => isBot(e.editor)))
      .map(({ body, edits, oldest }) => ({ body, original: edits.totalCount ? oldest.nodes[0].diff ?? '' : body }))
  }
  // Whoever opened the pull request, and the authors of its commits.
  const commits = await all(github.rest.pulls.listCommits)
  const authors = new Map([pr.user, ...commits.map((c) => c.author)].map((user) => [user?.login, user]))
  const canWrite = async (user) => user?.type === 'User' && ['admin', 'write'].includes((await github.rest.repos.getCollaboratorPermissionLevel({ owner, repo, username: user.login })).data.permission)
  return {
    pr, commits,
    authorsCanWrite: (await Promise.all([...authors.values()].map(canWrite))).every(Boolean),
    events: await all(github.rest.issues.listEvents, 'issue_number'),
    reviews: await all(github.rest.pulls.listReviews),
    files: await all(github.rest.pulls.listFiles),
    greptile: commentsBy(GREPTILE),
    qodo: commentsBy(QODO),
    // The comment that opens each review thread of a bot.
    findings: (await all(github.rest.pulls.listReviewComments)).filter((c) => !c.in_reply_to_id && [`${GREPTILE}[bot]`, `${QODO}[bot]`].includes(c.user?.login)),
  }
}

/** The reasons this pull request needs a human review; none means it is cleared. Pure: no I/O. */
function judge({ pr, commits, authorsCanWrite, events, reviews, files, greptile, qodo, findings }, policy) {
  // Events are the pull request's history, so these rules never clear: a human-review label
  // still counts after it is removed, and a request for changes after it is dismissed.
  const happened = (event, also = () => true) => events.some((e) => e.event === event && also(e))
  const person = (user) => user?.type === 'User'

  const names = (f) => [f.filename, f.previous_filename].filter(Boolean)
  const protectedFiles = files.filter((f) => names(f).some((n) => policy.protected.some((rule) => matches(n, rule))))
  // A file is left out of the line count only if it is generated or a changelog fragment under both its names.
  const lines = files.filter((f) => !names(f).every((n) => policy.uncounted.some((rule) => under(n, rule)))).reduce((n, f) => n + f.changes, 0)
  // No patch means GitHub shows no diff: a binary, or a change too large to render.
  // A rename that changes nothing has no patch either, and is fine.
  const opaque = files.filter((f) => f.patch === undefined && !(f.status === 'renamed' && f.changes === 0))

  const head = pr.head.sha
  const score = greptile.map(({ body }) => body.match(GREPTILE_VERDICT)).findLast((verdict) => verdict?.[2] === head)?.[1]
  // After a push Qodo changes its review comment to name the new commit, but only checks whether
  // its earlier findings are fixed. The commits it reviewed are the one that comment named when it
  // was first posted, and the one in each notice Qodo posts after a later review.
  const commit = `${pr.base.repo.html_url}/commit/${head}`
  const qodoReview = qodo.findLast(({ body }) => body.trimStart().startsWith('<h3>Code Review by Qodo</h3>'))
  const qodoReviewed = qodoReview && (qodoReview.original.includes(`<!-- ${commit} -->`)
    || qodo.some(({ body }) => body.startsWith('[Code review]') && body.trimEnd().endsWith(`updated up to the latest commit ${commit}`)))
  // A finding blocks if it carries a blocking badge or none that the gate knows, and keeps
  // blocking after it is fixed or its thread is resolved. Qodo's review comment lists its
  // findings too, and is there before they are.
  const blocked = qodo.some(({ body }) => BLOCKING.test(body)) || findings.some(({ body }) => BLOCKING.test(body) || !HARMLESS.test(body))

  const list = (items) => items.map((f) => `\`${f.filename}\``).slice(0, 20).join(', ')
  return [
    [!authorsCanWrite, 'it was opened by, or has a commit by, a bot or someone without write access'],
    [pr.draft, 'it is a draft'],
    [pr.base.ref !== pr.base.repo.default_branch, `it targets \`${pr.base.ref}\`, not the default branch`],
    [happened('base_ref_changed') || happened('automatic_base_change_succeeded'), 'its base branch was changed since it was opened'],
    [happened('labeled', (e) => e.label.name === policy.humanLabel), `someone asked for a human review with the \`${policy.humanLabel}\` label`],
    [reviews.some((r) => person(r.user) && r.state === 'CHANGES_REQUESTED') || happened('review_dismissed', (e) => person(e.actor)), 'a person requested changes or dismissed a review'],
    [happened('comment_deleted'), 'a comment on it was deleted'],
    [commits.length !== pr.commits || files.length !== pr.changed_files, 'GitHub did not list all of its commits and files'],
    [protectedFiles.length, `it touches a protected path: ${list(protectedFiles)}`],
    [opaque.length, `it changes files with no visible diff: ${list(opaque)}`],
    [lines === 0, 'it changes no lines outside generated and changelog files'],
    [lines > policy.maxLines, `it changes ${lines} lines; the limit is ${policy.maxLines}`],
    [!score, 'Greptile has not scored the latest commit; comment `@greptileai` to ask'],
    [score < policy.minGreptileConfidence, `Greptile's confidence score is ${score}/5; the gate needs ${policy.minGreptileConfidence}/5`],
    [!qodoReviewed, 'Qodo has not reviewed the latest commit; comment `/agentic_review` to ask'],
    [blocked, 'the bots raised a blocking finding: Greptile P0, P1 or security, Qodo High or Medium, or one with no badge the gate knows'],
  ].filter(([failed]) => failed).map(([, reason]) => reason)
}

// Path rules. A rule is a path from the repository root: a directory if it ends with a
// slash, otherwise one file. In the protected list, a rule without any slash instead
// matches a file or directory of that name anywhere in the tree.
const under = (path, rule) => (rule.endsWith('/') ? path.startsWith(rule) : path === rule)
const matches = (path, rule) => (rule.includes('/') ? under(path, rule) : path.split('/').includes(rule))

module.exports.judge = judge
