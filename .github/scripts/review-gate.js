// Review gate: does this pull request qualify for approval on the AI reviews alone?
// The answer is posted as a neutral "Review gate" check. In enforce mode the cubby-mb app
// also approves a cleared pull request. In both modes, an approval by the gate that no
// longer holds is withdrawn. The policy (limits and path lists) is .github/review-gate.json.
//
// `collect` reads the pull request through the GitHub API, `judge` turns what it read into
// the list of reasons a human review is needed (empty means cleared), and the export posts
// the check, withdraws approvals and names the commit to approve. `approve` is the
// workflow's last step. No code from the pull request runs here.
'use strict'

const GREPTILE = 'greptile-apps'
const QODO = 'qodo-code-review'
// Greptile's summary comment ends with its confidence that the change is safe to merge,
// 0 to 5, and the commit it reviewed.
const GREPTILE_VERDICT = /<!-- greptile_confidence_score:(\d) -->\s*<sub>.*\/commit\/([0-9a-f]{40})\).*<\/sub>\s*$/
// How Qodo's review comment says that Qodo skipped the latest commit as trivial: in words when it
// lists no findings, otherwise only as its review mode.
const QODO_SKIPPED = /Qodo did not complete this review|(Review mode: <code>|Review updated until commit ).*Skipped<\/code>/
// The severity badge on a finding: Greptile uses P0 to P3 plus security, Qodo High to Low.
const BLOCKING = /alt="(P0|P1|security)"|badge\/(?!Low-)/
const HARMLESS = /alt="P[23]"|badge\/Low-/
// The accounts of AI tools that commits credit as co-authors.
const AI = /^(claude|cursoragent)$|\[bot\]$/
// The gate's approvals are the reviews by this app that start with this text; other
// workflows may approve through the same app.
const APPROVER = 'cubby-mb[bot]'
const APPROVAL = 'Review gate:'

module.exports = async ({ github, context, core }) => {
  const { owner, repo, number } = context.issue
  const { data: pr } = await github.rest.pulls.get({ owner, repo, pull_number: number })
  if (pr.state !== 'open') return core.info('Not open; nothing to do.')
  if (pr.head.repo?.full_name !== pr.base.repo.full_name) return core.info('From a fork, which always needs a human review.')

  // Outside the try: without this list the gate cannot withdraw an approval, so the run must fail.
  const reviews = await github.paginate(github.rest.pulls.listReviews, { owner, repo, pull_number: number, per_page: 100 })
  let reasons
  try {
    reasons = judge({ ...await collect(github, { owner, repo, pr }), reviews }, require('../review-gate.json'))
  } catch (error) {
    reasons = [`the gate could not evaluate it: ${error.message}`]
  }
  const cleared = reasons.length === 0

  // An approval by the gate stands only for the head commit, while that commit is cleared,
  // in enforce mode. Every run withdraws the others with the workflow token, so withdrawing
  // never depends on the app.
  const enforce = process.env.REVIEW_GATE_MODE === 'enforce'
  const stands = (review) => enforce && cleared && review.commit_id === pr.head.sha
  const approvals = reviews.filter((review) =>
    review.user?.login === APPROVER && review.state === 'APPROVED' && review.body?.startsWith(APPROVAL))
  for (const review of approvals.filter((review) => !stands(review))) {
    await github.rest.pulls.dismissReview({
      owner, repo, pull_number: number, review_id: review.id,
      message: `${APPROVAL} this approval no longer holds, see the Review gate check.`,
    })
  }
  // Names the commit for the workflow's approve step.
  if (enforce && cleared && !approvals.some(stands)) core.setOutput('approve', pr.head.sha)

  // Neutral never blocks a merge. In shadow mode the title is the same for every verdict, so the
  // check steers no reviewer; the verdict is on the details page and in the external id. It stays
  // out of the job log, where a file name in it could pass for a workflow command.
  await github.rest.checks.create({
    owner, repo, name: 'Review gate', head_sha: pr.head.sha, status: 'completed', conclusion: 'neutral',
    external_id: `pr=${number};cleared=${cleared ? 1 : 0}`,
    output: {
      title: !enforce ? 'shadow mode, see details' : cleared ? 'cleared on the AI reviews' : 'needs a human review',
      summary: cleared ? 'This pull request could be approved on the AI reviews alone.' : `This pull request needs a human review:\n- ${reasons.join('\n- ')}`,
    },
  })
}

module.exports.approve = async ({ github, context }, commit) => {
  const { owner, repo, number } = context.issue
  await github.rest.pulls.createReview({
    owner, repo, pull_number: number, commit_id: commit, event: 'APPROVE',
    body: `${APPROVAL} approved on the AI reviews alone. Greptile and Qodo reviewed this commit and the pull request meets every rule of the gate.`,
  })
}

async function collect(github, { owner, repo, pr }) {
  const all = (method, key = 'pull_number') => github.paginate(method, { owner, repo, [key]: pr.number, per_page: 100 })
  const { repository: { pullRequest: { commits, comments } } } = await github.graphql(
    `query($owner: String!, $repo: String!, $number: Int!) { repository(owner: $owner, name: $repo) { pullRequest(number: $number) {
      commits(first: 100) { totalCount nodes { commit { authors(first: 100) { totalCount nodes { user { login } } } } } }
      comments(first: 100) { totalCount nodes {
        author { __typename login } body
        edits: userContentEdits(first: 100) { totalCount nodes { editor { login } } }
        oldest: userContentEdits(last: 1) { nodes { diff } }
      } }
    } } }`,
    { owner, repo, number: pr.number })
  // The type matters because a person's account can carry the same login as an app.
  const botComments = comments.nodes.filter(({ author }) => author?.__typename === 'Bot' && [GREPTILE, QODO].includes(author.login))
  // Their text now, and as first posted.
  const commentsBy = (login) => botComments.filter(({ author }) => author.login === login)
    .map(({ body, edits, oldest }) => ({ body, original: edits.totalCount ? oldest.nodes[0].diff ?? '' : body }))
  // Whoever opened the pull request, and the authors and co-authors of its commits. An AI tool
  // may be a co-author, but not the author.
  const credited = commits.nodes.flatMap(({ commit }) => commit.authors.nodes.map(({ user }) => user?.login).filter((login, i) => i === 0 || !AI.test(login)))
  const canWrite = async (username) => username && ['admin', 'write'].includes((await github.rest.repos.getCollaboratorPermissionLevel({ owner, repo, username })).data.permission)
  const files = await all(github.rest.pulls.listFiles)
  // GitHub caps how much it lists.
  const whole = ({ totalCount, nodes }) => nodes.length === totalCount
  return {
    pr,
    complete: [commits, comments, ...commits.nodes.map(({ commit }) => commit.authors), ...botComments.map(({ edits }) => edits)].every(whole) && files.length === pr.changed_files,
    tampered: botComments.some(({ author, edits }) => edits.nodes.some(({ editor }) => editor?.login !== author.login)),
    authorsCanWrite: (await Promise.all([...new Set([pr.user.login, ...credited])].map(canWrite))).every(Boolean),
    // Closing a pull request and opening another from the same branch would start its history over.
    abandoned: (await github.paginate(github.rest.pulls.list, { owner, repo, state: 'closed', head: `${owner}:${pr.head.ref}`, per_page: 100 })).some((earlier) => !earlier.merged_at),
    events: await all(github.rest.issues.listEvents, 'issue_number'),
    files,
    greptile: commentsBy(GREPTILE),
    qodo: commentsBy(QODO),
    // The comment that opens each review thread of a bot.
    findings: (await all(github.rest.pulls.listReviewComments)).filter((c) => !c.in_reply_to_id && [`${GREPTILE}[bot]`, `${QODO}[bot]`].includes(c.user?.login)),
  }
}

function judge({ pr, complete, tampered, authorsCanWrite, abandoned, events, reviews, files, greptile, qodo, findings }, policy) {
  // Events are the pull request's history, so these rules never clear: a human-review label
  // still counts after it is removed, and a request for changes after it is dismissed.
  const happened = (event, also = () => true) => events.some((e) => e.event === event && also(e))
  const person = (user) => user?.type === 'User'

  const lines = pr.additions + pr.deletions
  // A protected rule with a slash is the start of a path from the repository root; one without
  // is the name of a file or directory anywhere in the tree.
  const isProtected = (path) => policy.protected.some((rule) => (rule.includes('/') ? path?.startsWith(rule) : path?.split('/').includes(rule)))
  const protectedFiles = files.filter((f) => isProtected(f.filename) || isProtected(f.previous_filename))
  // No patch means GitHub shows no diff: a binary, a change too large to render, or a rename, which
  // GitHub reports the same way when it also changes a binary.
  const opaque = files.filter((f) => f.patch === undefined)

  const head = pr.head.sha
  const score = greptile.map(({ body }) => body.match(GREPTILE_VERDICT)).findLast((verdict) => verdict?.[2] === head)?.[1]
  // After a push, Qodo makes its review comment name the new commit, but usually only checks whether
  // its earlier findings are fixed. The commits it reviewed are the one the comment named when it was
  // first posted, and the one in each notice it posts after a later review. It posts that notice even
  // for a review it skipped, so the latest review comment must not say so.
  const commit = `${pr.base.repo.html_url}/commit/${head}`
  const qodoReview = qodo.findLast(({ body }) => body.trimStart().startsWith('<h3>Code Review by Qodo</h3>'))
  const qodoReviewed = qodoReview && !QODO_SKIPPED.test(qodoReview.body) && (qodoReview.original.includes(`<!-- ${commit} -->`)
    || qodo.some(({ body }) => body.startsWith('[Code review]') && body.trimEnd().endsWith(`updated up to the latest commit ${commit}`)))
  // A finding blocks if it carries a blocking badge or none that the gate knows, and keeps blocking
  // after it is fixed or its thread is resolved. Qodo's review comment lists its findings too, and is
  // there before they are. Greptile puts findings it cannot attach to the diff in a comment that it
  // empties once they are fixed, so that comment always blocks.
  const blocked = qodo.some(({ body }) => BLOCKING.test(body))
    || greptile.some(({ body }) => body.includes('<!-- greptile_outside_diff -->'))
    || findings.some(({ body }) => BLOCKING.test(body) || !HARMLESS.test(body))

  const list = (items) => items.map((f) => `\`${f.filename}\``).slice(0, 20).join(', ')
  return [
    [!authorsCanWrite, 'it was opened by, or has a commit credited to, a bot, someone without write access or an email address GitHub does not know'],
    [pr.draft, 'it is a draft'],
    [pr.base.ref !== pr.base.repo.default_branch, `it targets \`${pr.base.ref}\`, not the default branch`],
    [happened('base_ref_changed') || happened('automatic_base_change_succeeded'), 'its base branch was changed since it was opened'],
    [abandoned, 'an earlier pull request from the same branch was closed without merging'],
    [happened('labeled', (e) => e.label.name === policy.humanLabel), `someone asked for a human review with the \`${policy.humanLabel}\` label`],
    [reviews.some((r) => person(r.user) && r.state === 'CHANGES_REQUESTED') || happened('review_dismissed', (e) => person(e.actor)), 'a person requested changes or dismissed a review'],
    [tampered || happened('comment_deleted'), 'someone deleted a comment on it or edited one by the bots'],
    [!complete, 'GitHub did not list all of its commits, files and comments'],
    [protectedFiles.length, `it touches a protected path: ${list(protectedFiles)}`],
    [opaque.length, `it changes files with no visible diff: ${list(opaque)}`],
    [lines > policy.maxLines, `it changes ${lines} lines; the limit is ${policy.maxLines}`],
    [!score, 'Greptile has not scored the latest commit; comment `@greptileai` to ask'],
    [score < policy.minGreptileConfidence, `Greptile's confidence score is ${score}/5; the gate needs ${policy.minGreptileConfidence}/5`],
    [!qodoReviewed, 'Qodo has not reviewed the latest commit; comment `/agentic_review` to ask'],
    [blocked, 'the bots raised a blocking finding: Greptile P0, P1, security or outside the diff, Qodo High or Medium, or one with no badge the gate knows'],
  ].filter(([failed]) => failed).map(([, reason]) => reason)
}
