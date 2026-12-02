// Review gate: can this pull request merge on the AI reviews alone?
//
// Run by .github/workflows/review-gate.yaml. `evaluate` reads the pull request and
// reports its verdict as a status check. `approve` turns a clean verdict into an
// approval from the cubby-mb app; `withdrawStale`, `withdrawUnlessCleared`,
// `withdraw` and `sweep` take such approvals back, and run with the plain workflow
// token so a problem with the app can never keep an approval alive. The gate never
// merges anything: the author still presses the button. All of this only calls the
// GitHub API. No code from the pull request runs here.
'use strict'

const CHECK_NAME = 'Review gate' // the status check that carries the verdict
const GATE_APP = 'github-actions' // app slug of checks made with the workflow token
const APP_USER = 'cubby-mb[bot]' // the app that approves on the gate's behalf
const GATE_REVIEW = 'Review gate:' // how the gate's own reviews start; the same app also approves for Jev
const HUMAN_LABEL = 'needs-human-review'
const SKIP_GREPTILE_LABEL = 'no-greptile'
// The two reviewers: their app slug (also their GraphQL login), their REST login, the
// marker of their per-review summary comment, and the badges on their inline findings.
// Greptile: P0, P1 and security need a human, P2 and P3 are nits. Qodo: High and
// Medium need a human, Low is advisory. A finding with no known badge, or one a person
// ever edited, counts as serious, so tampering and markup changes fail closed.
const BOTS = {
  greptile: { app: 'greptile-apps', user: 'greptile-apps[bot]', summary: '<!-- greptile_summary -->', serious: /alt="(P0|P1|security)"/, known: /alt="P[0-3]"/ },
  qodo: { app: 'qodo-code-review', user: 'qodo-code-review[bot]', summary: 'Code Review by Qodo', serious: /badge\/(High|Medium)-/, known: /badge\/(High|Medium|Low)-/ },
}
// Greptile ends its summary with its confidence that the pull request is safe to merge, 0 to 5.
const GREPTILE_CONFIDENCE = /<!-- greptile_confidence_score:(\d) -->/g
const BY_LOGIN = Object.fromEntries(Object.values(BOTS).map((b) => [b.app, b]))

/** Decide whether the pull request is bot-cleared and report it as a status check. */
async function evaluate({ github, context, core }) {
  const { owner, repo } = context.repo
  const number = pullRequestNumber(context.payload)
  if (!number) return core.info('No pull request in this event; nothing to do.')
  const { data: pr } = await github.rest.pulls.get({ owner, repo, pull_number: number })
  if (pr.state !== 'open') return core.info('Not open; nothing to do.')
  const rules = readRules(process.env)
  core.setOutput('sha', pr.head.sha)

  let verdict
  try {
    verdict = await decide(github, { owner, repo, pr, rules })
  } catch (error) {
    // A failed decision is reported, never thrown: the withdraw step still runs, and
    // the pull request shows what happened instead of a red job.
    verdict = { reasons: [`the gate could not evaluate the pull request: ${error.message}`], findings: await recordedFindings(github, { owner, repo, pr }) }
    core.warning(verdict.reasons[0])
  }
  const cleared = verdict.reasons.length === 0
  core.info(cleared ? 'bot-cleared' : `needs a human:\n- ${verdict.reasons.join('\n- ')}`)
  await reportCheck(github, { owner, repo, pr, rules, cleared, reasons: verdict.reasons, findings: verdict.findings })
  core.setOutput('cleared', String(cleared))
  core.setOutput('reasons', verdict.reasons.join('\n'))
  core.setOutput('findings', String(verdict.findings))
}

async function decide(github, { owner, repo, pr, rules }) {
  if (!(await hasWriteAccess(github, { owner, repo, pr }))) {
    return { reasons: ['it was opened by a bot or by someone without write access'], findings: 0 }
  }
  if (!pr.head.repo || pr.head.repo.full_name !== pr.base.repo.full_name) {
    return { reasons: ['its branch lives in a fork'], findings: 0 }
  }
  return reasonsForHumanReview(github, { owner, repo, pr, rules })
}

/** Approve as the app: the judged commit is still the head and nothing changed meanwhile. Runs with the app token. */
async function approve({ github, context, core }) {
  const { owner, repo } = context.repo
  const number = pullRequestNumber(context.payload)
  if (!number) return
  const { data: pr } = await github.rest.pulls.get({ owner, repo, pull_number: number })
  const judged = process.env.JUDGED_SHA || ''
  if (pr.state !== 'open' || pr.head.sha !== judged) return core.info('The pull request changed since the decision; not approving.')
  if (pr.labels.some((l) => l.name === HUMAN_LABEL)) return core.info('Not approving: someone asked for a human review meanwhile.')
  const reviews = await github.paginate(github.rest.pulls.listReviews, { owner, repo, pull_number: number, per_page: 100 })
  if (reviews.some((r) => r.user && r.user.type === 'User' && r.state === 'CHANGES_REQUESTED')) return core.info('Not approving: a person requested changes meanwhile.')
  if (reviews.some((r) => isGateApproval(r) && r.commit_id === judged)) return core.info('Already approved.')
  // A finding edited or deleted in the seconds since the decision also counts.
  const found = await botFindings(github, { owner, repo, pr })
  if (found.serious || String(found.total) !== process.env.FINDINGS) return core.info('Not approving: the bot findings changed since the decision.')
  await github.rest.pulls.createReview({ owner, repo, pull_number: number, commit_id: judged, event: 'APPROVE', body: `${GATE_REVIEW} bot-cleared. The "${CHECK_NAME}" check lists the rules this pull request met.` })
  core.info(`approved ${judged}`)
}

/** First thing after a push: no approval may outlive the commit it was given for. */
async function withdrawStale({ github, context, core }) {
  const { owner, repo } = context.repo
  const number = pullRequestNumber(context.payload)
  if (!number) return
  const { data: pr } = await github.rest.pulls.get({ owner, repo, pull_number: number })
  // A merged or closed pull request keeps its reviews as they were: they are the record of how it was approved.
  if (pr.state !== 'open') return core.info('Not open; nothing to do.')
  await withdrawApprovals(github, core, { owner, repo, pr, keepFor: pr.head.sha, message: `${GATE_REVIEW} the pull request changed since this approval.` })
}

/** After the decision, also when it failed: keep the approval only for a commit that is cleared, in enforce mode. */
async function withdrawUnlessCleared({ github, context, core }) {
  const { owner, repo } = context.repo
  const number = pullRequestNumber(context.payload)
  if (!number) return
  const { data: pr } = await github.rest.pulls.get({ owner, repo, pull_number: number })
  if (pr.state !== 'open') return core.info('Not open; nothing to do.')
  const keep = readRules(process.env).enforce && process.env.CLEARED === 'true' ? process.env.JUDGED_SHA : null
  const reasons = process.env.REASONS || 'the gate could not evaluate the pull request'
  await withdrawApprovals(github, core, { owner, repo, pr, keepFor: keep, message: `${GATE_REVIEW} ${reasons}` })
}

/** Every half hour, for every open pull request: the same as withdrawStale, in case a run failed. */
async function sweep({ github, context, core }) {
  const { owner, repo } = context.repo
  const prs = await github.paginate(github.rest.pulls.list, { owner, repo, state: 'open', per_page: 100 })
  for (const pr of prs) {
    await withdrawApprovals(github, core, { owner, repo, pr, keepFor: pr.head.sha, message: `${GATE_REVIEW} the pull request changed since this approval.` })
  }
  core.info(`swept ${prs.length} open pull requests`)
}

/**
 * A person requested changes, edited or deleted a bot finding, or retargeted the
 * pull request: say so in the check and take back the gate's approval. A deleted
 * finding leaves no trace, so it also adds the label that keeps the gate closed.
 */
async function withdraw({ github, context, core }) {
  const { owner, repo } = context.repo
  const number = pullRequestNumber(context.payload)
  if (!number) return
  const { data: pr } = await github.rest.pulls.get({ owner, repo, pull_number: number })
  if (pr.state !== 'open') return core.info('Not open; nothing to do.')
  const event = context.eventName
  const why = event === 'pull_request_target' ? 'its base branch was changed'
    : event === 'pull_request_review' ? 'a person requested changes'
    : `a ${context.payload.comment.user.login} finding was ${context.payload.action} by a person`
  try {
    await reportCheck(github, { owner, repo, pr, rules: readRules(process.env), cleared: false, reasons: [why], findings: await recordedFindings(github, { owner, repo, pr }) })
    if (event === 'pull_request_review_comment' && context.payload.action === 'deleted' && !pr.labels.some((l) => l.name === HUMAN_LABEL)) {
      await github.rest.issues.addLabels({ owner, repo, issue_number: number, labels: [HUMAN_LABEL] })
    }
  } finally {
    await withdrawApprovals(github, core, { owner, repo, pr, keepFor: null, message: `${GATE_REVIEW} ${why}` })
  }
  core.info(why)
}

async function reasonsForHumanReview(github, { owner, repo, pr, rules }) {
  const reasons = []
  if (pr.draft) reasons.push('it is a draft')
  const defaultBranch = pr.base.repo.default_branch
  if (pr.base.ref !== defaultBranch) reasons.push(`it targets \`${pr.base.ref}\`, not \`${defaultBranch}\``)
  if (pr.labels.some((l) => l.name === SKIP_GREPTILE_LABEL)) reasons.push(`Greptile was told to skip it (label \`${SKIP_GREPTILE_LABEL}\`)`)

  // Once a person asked for a human, the pull request keeps needing one: the label
  // counts even if it was removed, and a request for changes even if it was dismissed.
  const events = await github.paginate(github.rest.issues.listEvents, { owner, repo, issue_number: pr.number, per_page: 100 })
  if (events.some((e) => e.event === 'labeled' && e.label && e.label.name === HUMAN_LABEL)) {
    reasons.push(`someone asked for a human review (label \`${HUMAN_LABEL}\`)`)
  }
  const reviews = await github.paginate(github.rest.pulls.listReviews, { owner, repo, pull_number: pr.number, per_page: 100 })
  const changesRequested = reviews.some((r) => r.user && r.user.type === 'User' && r.state === 'CHANGES_REQUESTED')
    || events.some((e) => e.event === 'review_dismissed' && e.dismissed_review && e.dismissed_review.state === 'changes_requested')
  if (changesRequested) reasons.push('a person requested changes')
  // The bots reviewed a diff against the base of that moment; a different base is a different change.
  if (events.some((e) => e.event === 'base_ref_changed')) reasons.push('its base branch was changed since it was opened')

  const files = await github.paginate(github.rest.pulls.listFiles, { owner, repo, pull_number: pr.number, per_page: 100 })
  const touched = files.filter((f) => [f.filename, f.previous_filename].some((p) => p && matchesAny(p, rules.protectedPaths)))
  if (touched.length) reasons.push(`it touches a protected path: ${touched.map((f) => `\`${f.filename}\``).join(', ')}`)
  const counted = files.filter((f) => !matchesAny(f.filename, rules.uncountedPaths))
  // No patch means GitHub could not show a diff: a binary, a mode change, or a change too large to render.
  const opaque = counted.filter((f) => f.patch === undefined && !(f.status === 'renamed' && f.changes === 0))
  if (opaque.length) reasons.push(`it changes files with no reviewable diff: ${opaque.map((f) => `\`${f.filename}\``).join(', ')}`)
  const lines = counted.reduce((n, f) => n + f.additions + f.deletions, 0)
  if (lines === 0) reasons.push(counted.length < files.length ? 'every changed file is a generated or changelog file, which the AI reviewers skip' : 'it changes no lines')
  if (lines > rules.maxLines) reasons.push(`it changes ${lines} lines; the limit is ${rules.maxLines}`)

  const comments = await summaryComments(github, { owner, repo, pr })
  const greptile = headSummary(BOTS.greptile, { pr, comments })
  // A summary that carries two different scores is treated as carrying none.
  const scores = greptile ? [...new Set(Array.from(greptile.body.matchAll(GREPTILE_CONFIDENCE), (m) => Number(m[1])))] : []
  if (!greptile) {
    reasons.push('Greptile has not reviewed the latest commit. It reviews a new pull request on its own; after a push, comment `@greptileai` to ask again')
  } else if (scores.length !== 1) {
    reasons.push('Greptile gave no confidence score for the latest commit')
  } else if (scores[0] < rules.minConfidence) {
    reasons.push(`Greptile's confidence score is ${scores[0]}/5; the gate needs ${rules.minConfidence}/5`)
  }
  const qodoReviewed = reviews.some((r) => r.user && r.user.login === BOTS.qodo.user && r.commit_id === pr.head.sha) || headSummary(BOTS.qodo, { pr, comments })
  if (!qodoReviewed) {
    reasons.push('Qodo has not reviewed the latest commit. It reviews every push for people registered at app.qodo.ai; comment `/agentic_review` to ask')
  }
  const found = await botFindings(github, { owner, repo, pr })
  if (found.badged) reasons.push(`the bots raised ${found.badged} finding${found.badged === 1 ? '' : 's'} marked P0, P1, security, High or Medium`)
  if (found.unknown) reasons.push(`${found.unknown} bot finding${found.unknown === 1 ? ' has' : 's have'} a badge the gate does not recognise`)
  if (found.edited) reasons.push(`${found.edited} bot finding${found.edited === 1 ? ' was' : 's were'} edited by a person`)
  // A finding that disappeared since the gate last counted needs a human too, for good.
  const recorded = await recordedFindings(github, { owner, repo, pr })
  if (recorded !== null && recorded > found.total) reasons.push('a bot finding was deleted')
  return { reasons, findings: Math.max(found.total, recorded || 0) }
}

/**
 * The bot's newest summary comment that names the head commit, or undefined. Only a
 * comment the bot wrote and nobody else ever edited counts. Both bots post a summary
 * for every review, also when they have no findings, and name the commit they reviewed.
 */
function headSummary(bot, { pr, comments }) {
  return comments.filter((c) => c.author === bot.app && c.editors.every((e) => e === bot.app) && c.body.includes(bot.summary) && c.body.includes(pr.head.sha)).pop()
}

/** The pull request's conversation comments: author, body, and everyone who ever edited them. */
async function summaryComments(github, { owner, repo, pr }) {
  const query = `query($owner: String!, $repo: String!, $number: Int!, $cursor: String) {
    repository(owner: $owner, name: $repo) { pullRequest(number: $number) {
      comments(first: 100, after: $cursor) {
        pageInfo { hasNextPage endCursor }
        nodes { author { login } body userContentEdits(first: 20) { nodes { editor { login } } } }
      } } } }`
  const all = []
  let cursor = null
  do {
    const data = await github.graphql(query, { owner, repo, number: pr.number, cursor })
    const page = data.repository.pullRequest.comments
    for (const c of page.nodes) all.push({ author: c.author ? c.author.login : null, body: c.body || '', editors: c.userContentEdits.nodes.map((e) => (e.editor ? e.editor.login : null)) })
    cursor = page.pageInfo.hasNextPage ? page.pageInfo.endCursor : null
  } while (cursor)
  return all
}

/** The bots' inline findings on the pull request, resolved or not: total, and how many need a human and why. */
async function botFindings(github, { owner, repo, pr }) {
  const query = `query($owner: String!, $repo: String!, $number: Int!, $cursor: String) {
    repository(owner: $owner, name: $repo) { pullRequest(number: $number) {
      reviewThreads(first: 100, after: $cursor) {
        pageInfo { hasNextPage endCursor }
        nodes { comments(first: 1) { nodes { author { login } body userContentEdits(first: 20) { nodes { editor { login } } } } } }
      } } } }`
  const found = { total: 0, badged: 0, unknown: 0, edited: 0, serious: 0 }
  let cursor = null
  do {
    const data = await github.graphql(query, { owner, repo, number: pr.number, cursor })
    const threads = data.repository.pullRequest.reviewThreads
    for (const thread of threads.nodes) {
      const first = thread.comments.nodes[0]
      const bot = first && first.author && BY_LOGIN[first.author.login]
      if (!bot) continue
      found.total++
      const badged = bot.serious.test(first.body)
      const unknown = !badged && !bot.known.test(first.body)
      const edited = first.userContentEdits.nodes.some((e) => !e.editor || e.editor.login !== bot.app)
      if (badged) found.badged++
      if (unknown) found.unknown++
      if (edited) found.edited++
      if (badged || unknown || edited) found.serious++
    }
    cursor = threads.pageInfo.hasNextPage ? threads.pageInfo.endCursor : null
  } while (cursor)
  return found
}

/** The highest findings count the gate ever recorded for this pull request, on its 30 newest commits, or null. */
async function recordedFindings(github, { owner, repo, pr }) {
  const { data: commits } = await github.rest.repos.listCommits({ owner, repo, sha: pr.head.sha, per_page: 30 })
  for (const commit of commits) {
    const runs = await github.paginate(github.rest.checks.listForRef, { owner, repo, ref: commit.sha, check_name: CHECK_NAME, filter: 'all', per_page: 100 })
    const counts = runs.filter((r) => r.app && r.app.slug === GATE_APP).map((r) => parseRecord(r.external_id)).filter((x) => x && x.pr === pr.number).map((x) => x.findings)
    if (counts.length) return Math.max(...counts)
  }
  return null
}

const parseRecord = (text) => {
  const m = /^pr=(\d+);findings=(\d+);cleared=([01])$/.exec(text || '')
  return m ? { pr: Number(m[1]), findings: Number(m[2]), cleared: m[3] === '1' } : null
}

/**
 * The verdict, as a status check on the head commit. Neutral never blocks a merge.
 * In shadow mode the title says nothing, so the verdict steers no reviewer; it is
 * on the Details page and in the check's external id, which the measurement reads.
 */
async function reportCheck(github, { owner, repo, pr, rules, cleared, reasons, findings }) {
  const verdict = cleared ? 'this pull request could merge on the AI reviews alone' : `this pull request needs a human review:\n${reasons.map((r) => `- ${r}`).join('\n')}`
  const met = `Opened by a member, at most ${rules.maxLines} changed lines (generated and changelog files excluded), no protected path, reviewed by Greptile and Qodo on its latest commit, a Greptile confidence score of at least ${rules.minConfidence}/5, no Greptile P0, P1 or security finding, no Qodo High or Medium finding, and nobody asked for a human.`
  await github.rest.checks.create({
    owner, repo, name: CHECK_NAME, head_sha: pr.head.sha, status: 'completed',
    conclusion: cleared && rules.enforce ? 'success' : 'neutral',
    external_id: `pr=${pr.number};findings=${findings || 0};cleared=${cleared ? 1 : 0}`,
    output: {
      title: rules.enforce ? (cleared ? 'approved on the AI reviews alone' : 'needs a human review') : 'shadow mode, see details',
      summary: `${rules.enforce ? 'Enforce' : 'Shadow'} mode: ${verdict}${cleared ? `\n\n${met}` : ''}\n\nAdd the \`${HUMAN_LABEL}\` label to ask for a human anyway.`,
    },
  })
}

/** Dismiss the gate's approvals, except the one for `keepFor` when given. A refused dismissal fails the step loudly. */
async function withdrawApprovals(github, core, { owner, repo, pr, keepFor, message }) {
  const reviews = await github.paginate(github.rest.pulls.listReviews, { owner, repo, pull_number: pr.number, per_page: 100 })
  for (const review of reviews.filter(isGateApproval)) {
    if (keepFor && review.commit_id === keepFor) continue
    try {
      await github.rest.pulls.dismissReview({ owner, repo, pull_number: pr.number, review_id: review.id, message })
      core.info(`withdrew the approval for ${review.commit_id} on #${pr.number}`)
    } catch (error) {
      core.setFailed(`could not withdraw the approval for ${review.commit_id} on #${pr.number}: ${error.message}`)
    }
  }
}

/** The gate's own approvals. Jev approves through the same app; its reviews start differently and are left alone. */
const isGateApproval = (review) => review.user && review.user.login === APP_USER && review.state === 'APPROVED' && (review.body || '').startsWith(GATE_REVIEW)

/** Write or admin access to the repository, whatever the visibility of the organization membership. Bots never count. */
async function hasWriteAccess(github, { owner, repo, pr }) {
  if (!pr.user || pr.user.type !== 'User') return false
  const { data } = await github.rest.repos.getCollaboratorPermissionLevel({ owner, repo, username: pr.user.login })
  return data.permission === 'admin' || data.permission === 'write'
}

function readRules(env) {
  const list = (text) => (text || '').split('\n').map((l) => l.trim()).filter(Boolean)
  return {
    enforce: env.REVIEW_GATE_MODE === 'enforce',
    maxLines: Number(env.MAX_LINES) || 100,
    minConfidence: Number(env.MIN_GREPTILE_CONFIDENCE) || 5,
    protectedPaths: list(env.PROTECTED_PATHS),
    uncountedPaths: list(env.UNCOUNTED_PATHS),
  }
}

// Path rules: "dir/" covers that directory from the repository root, "/one/file"
// is an exact path, and a bare name matches a file or directory of that name
// anywhere in the tree.
function matches(path, rule) {
  if (rule.endsWith('/')) return path.startsWith(rule)
  if (rule.startsWith('/')) return path === rule.slice(1)
  return path.split('/').includes(rule)
}
const matchesAny = (path, rules) => rules.some((rule) => matches(path, rule))

function pullRequestNumber(payload) {
  if (payload.pull_request) return payload.pull_request.number
  return payload.issue && payload.issue.pull_request ? payload.issue.number : null
}

module.exports = { evaluate, approve, withdrawStale, withdrawUnlessCleared, withdraw, sweep }
