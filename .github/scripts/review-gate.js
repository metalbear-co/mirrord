// The rules of the review gate; .github/workflows/review-gate.yaml says what the gate does.
//
// `collect` reads the pull request through the GitHub API, `judge` turns what it read into
// the list of reasons a human review is needed (empty means cleared), and the export posts
// the check, withdraws approvals and names the commit to approve. `approve` is the
// workflow's last step.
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
const BLOCKING = /alt="(P0|P1|security)"|\/badge\/(?!Low-)/
const HARMLESS = /alt="P[23]"|\/badge\/Low-/
// The accounts of AI tools and apps, which commits may credit as co-authors.
const AI = /^(claude|cursoragent)$|\[bot\]$/
// The gate approves as this app, which other workflows may use too, so its texts start with this.
const APPROVER = 'cubby-mb[bot]'
const PREFIX = 'Review gate:'

module.exports = async ({ github, context, core }) => {
  const { owner, repo, number } = context.issue
  const { data: pr } = await github.rest.pulls.get({ owner, repo, pull_number: number })
  if (pr.state !== 'open') return core.info('Not open; nothing to do.')
  if (pr.head.repo?.full_name !== pr.base.repo.full_name) return core.info('From a fork, which always needs a human review.')

  // Outside the try: without this list the gate cannot withdraw an approval, so the run must fail.
  const { node: { reviews } } = await github.graphql(
    `query($id: ID!) { node(id: $id) { ... on PullRequest {
      reviews(last: 100, author: "${APPROVER}", states: [APPROVED, DISMISSED]) { nodes { fullDatabaseId state body lastEditedAt commit { oid } } }
    } } }`,
    { id: pr.node_id })
  let reasons
  try {
    const policy = require('../review-gate.json')
    const read = await collect(github, { owner, repo, pr, policy })
    // A commit pushed meanwhile would mix the files, tree and verdicts of two commits.
    if ((await github.rest.pulls.get({ owner, repo, pull_number: number })).data.head.sha !== pr.head.sha) throw new Error('a commit was pushed while it read the pull request')
    reasons = judge(read, policy)
  } catch (error) {
    reasons = [`the gate could not evaluate it: ${error.message}`]
  }
  const cleared = reasons.length === 0

  const enforce = process.env.REVIEW_GATE_MODE === 'enforce'
  const approve = enforce && cleared
  // Anyone with write access can edit a review's text, so an edited one counts as the gate's.
  const own = reviews.nodes.filter(({ body, lastEditedAt }) => body.startsWith(PREFIX) || lastEditedAt)
  const approvals = own.filter(({ state }) => state === 'APPROVED')
  const holds = ({ commit }) => approve && commit?.oid === pr.head.sha
  const approved = approvals.some(holds)
  const withdrawn = approvals.filter((review) => !holds(review)).map(({ fullDatabaseId }) => fullDatabaseId)
  // With the workflow token, so that withdrawing never depends on the app.
  for (const review_id of withdrawn) {
    await github.rest.pulls.dismissReview({
      owner, repo, pull_number: number, review_id,
      message: `${PREFIX} this approval no longer holds, see the Review gate check.`,
    })
  }
  // GitHub checks reviews only when a pull request enters the merge queue, so one that the gate
  // approved has to be taken out when its reviews would no longer let it in.
  if (own.length && !approved) {
    const { node: { isInMergeQueue, latestOpinionatedReviews } } = await github.graphql(
      `query($id: ID!) { node(id: $id) { ... on PullRequest {
        isInMergeQueue latestOpinionatedReviews(first: 100, writersOnly: true) { nodes { fullDatabaseId state } }
      } } }`,
      { id: pr.node_id })
    // The list may not show yet what was withdrawn just now.
    const states = latestOpinionatedReviews.nodes.filter(({ fullDatabaseId }) => !withdrawn.includes(fullDatabaseId)).map(({ state }) => state)
    if (isInMergeQueue && (!states.includes('APPROVED') || states.includes('CHANGES_REQUESTED'))) {
      await github.graphql('mutation($id: ID!) { dequeuePullRequest(input: { id: $id }) { clientMutationId } }', { id: pr.node_id })
    }
  }
  if (approve && !approved) core.setOutput('approve', pr.head.sha)

  // Neutral never blocks a merge. In shadow mode the title is the same for every verdict, so the
  // check steers no reviewer; the verdict is on the details page and in the external id.
  await github.rest.checks.create({
    owner, repo, name: 'Review gate', head_sha: pr.head.sha, conclusion: 'neutral',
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
    body: `${PREFIX} approved on the AI reviews alone. Greptile and Qodo reviewed this commit and the pull request meets every rule of the gate.`,
  })
}

async function collect(github, { owner, repo, pr, policy }) {
  const all = (method, params) => github.paginate(method, { owner, repo, per_page: 100, ...params })
  const { node: { commits, comments, reviewThreads, changeRequests } } = await github.graphql(
    `query($id: ID!) { node(id: $id) { ... on PullRequest {
      commits(first: 100) { totalCount nodes { commit { message committedViaWeb committer { user { login } } authors(first: 100) { nodes { email user { login } } } } } }
      comments(first: 100) { totalCount nodes { ...text } }
      reviewThreads(first: 100) { totalCount nodes { comments(first: 1) { nodes { ...text } } } }
      changeRequests: reviews(states: CHANGES_REQUESTED) { totalCount }
    } } }
    fragment text on Comment {
      author { __typename login } body
      edits: userContentEdits(first: 100) { totalCount nodes { editor { login } } }
      oldest: userContentEdits(last: 1) { nodes { diff } }
    }`,
    { id: pr.node_id })
  // The type matters because a person's account can carry the same login as an app.
  const isByBot = ({ author }) => author?.__typename === 'Bot' && [GREPTILE, QODO].includes(author.login)
  const botComments = comments.nodes.filter(isByBot)
  const findings = reviewThreads.nodes.flatMap((thread) => thread.comments.nodes).filter(isByBot)
  const byBots = [...botComments, ...findings]
  // A bot's comments: their text now, and as first posted.
  const commentsBy = (login) => botComments.filter(({ author }) => author.login === login)
    .map(({ body, edits, oldest }) => ({ body, original: edits.totalCount ? oldest.nodes[0].diff ?? '' : body }))
  // The authors, co-authors and committers of its commits. A commit that somebody else amends keeps
  // its author and gets them as committer. One made in the web interface has GitHub as committer.
  const people = commits.nodes.flatMap(({ commit: { authors, committer, committedViaWeb } }) => [
    ...authors.nodes.filter(({ user }, i) => i === 0 || !AI.test(user?.login)),
    ...(committedViaWeb ? [] : [committer]),
  ]).map(({ user }) => user?.login)
  // Write access as well, because someone who leaves may stay on the list.
  const isTrusted = async (username) => policy.contributors.includes(username) && ['admin', 'write'].includes((await github.rest.repos.getCollaboratorPermissionLevel({ owner, repo, username })).data.permission)
  const files = await all(github.rest.pulls.listFiles, { pull_number: pr.number })
  // Every file and folder, with its mode, of the latest commit and of the base branch as it is now.
  const trees = await Promise.all([pr.head.sha, pr.base.ref].map(async (tree_sha) => (await github.rest.git.getTree({ owner, repo, tree_sha, recursive: 'true' })).data))
  // GitHub caps how much it lists, and lists a co-author only if the last paragraph of the commit's
  // message names them.
  const whole = ({ totalCount, nodes }) => nodes.length === totalCount
  const unlisted = ({ commit: { message, authors } }) => message.match(/co-authored-by:.*/gi)?.some((line) => !authors.nodes.some(({ email }) => line.includes(`<${email}>`)))
  return {
    pr,
    complete: [commits, comments, reviewThreads, ...byBots.map(({ edits }) => edits)].every(whole)
      && !commits.nodes.some(unlisted) && files.length === pr.changed_files && !trees.some(({ truncated }) => truncated),
    tampered: byBots.some(({ author, edits }) => edits.nodes.some(({ editor }) => editor?.login !== author.login)),
    trusted: (await Promise.all([...new Set([pr.user.login, ...people])].map(isTrusted))).every(Boolean),
    // Closing a pull request and opening another from the same branch would start its history over.
    abandoned: (await all(github.rest.pulls.list, { state: 'closed', head: `${owner}:${pr.head.ref}` })).some((earlier) => !earlier.merged_at),
    changesRequested: changeRequests.totalCount > 0,
    events: await all(github.rest.issues.listEvents, { issue_number: pr.number }),
    files,
    tree: trees.flatMap(({ tree }) => tree),
    greptile: commentsBy(GREPTILE),
    qodo: commentsBy(QODO),
    findings,
  }
}

function judge({ pr, complete, tampered, trusted, abandoned, changesRequested, events, files, tree, greptile, qodo, findings }, policy) {
  // Events are the pull request's history, so these rules never clear: a human-review label
  // still counts after it is removed, and a request for changes after it is dismissed.
  const happened = (event, also = () => true) => events.some((e) => e.event === event && also(e))

  const pathsOf = (f) => [f.filename, f.previous_filename].filter(Boolean)
  const paths = files.flatMap(pathsOf)
  // Tools write the generated files, such as lock files, and nobody reviews those line by line. A file
  // is generated if the policy lists each of its paths, whole and in its exact case. A file of the same
  // name in another folder is not, because code can compile or run a file of any name. A generated
  // file counts no lines, and needs no eligible kind, no diff and no person for a protected path.
  const reviewed = files.filter((f) => !pathsOf(f).every((path) => policy.generatedFiles.includes(path)))
  const reviewedPaths = reviewed.flatMap(pathsOf)
  const lines = reviewed.reduce((sum, f) => sum + f.changes, 0)
  // A file that is not generated can be cleared only if the policy lists its kind, which is the end
  // of its path, or its whole path, both in their exact case, so that a kind of file nobody thought
  // of needs a person.
  const eligible = reviewedPaths.every((path) => policy.eligibleKinds.some((end) => path.endsWith(end)) || policy.eligibleFiles.includes(path))
  // A protected path needs a person whatever else holds, unless the file is generated. An entry with a
  // slash is the start of a path from the repository root, and one without is the name of a file or
  // folder anywhere in the tree. Case does not count, as on the file systems of macOS and Windows,
  // where some of the builds run.
  const within = (entry, path) => (entry.includes('/') ? path.startsWith(entry) : path.split('/').includes(entry))
  const touched = policy.protected.filter((entry) => reviewedPaths.some((path) => within(entry.toLowerCase(), path.toLowerCase())))
  // Those file systems also take other spellings for the same name, such as a letter outside ASCII,
  // a short name with a `~` or a folder name that ends in a dot. So a path needs a person unless its
  // names hold only ASCII letters, digits and `._-+` and no folder name ends in a dot.
  const odd = paths.some((path) => /[^\w./+-]|\.\//.test(path))
  // On those file systems two paths that differ only in case are one file, so Git writes one over the
  // other. Each path of a merge is in the tree of the latest commit or in that of the base branch, so
  // the gate looks for such a pair among the paths of both. A symbolic link or a submodule shows in the
  // diff as a line of text, but is a link or another repository on disk, on either side of the change.
  const names = [...new Set(tree.map(({ path }) => path))]
  const twins = new Set(names.map((path) => path.toLowerCase())).size < names.length
  const links = tree.some(({ path, mode }) => paths.includes(path) && ['120000', '160000'].includes(mode))

  const head = pr.head.sha
  // Greptile keeps a single summary, so a second verdict is one that somebody had it write in a reply.
  const [verdict, second] = greptile.map(({ body }) => body.match(GREPTILE_VERDICT)).filter(Boolean)
  const score = !second && verdict?.[2] === head ? verdict[1] : undefined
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

  return [
    [!trusted, 'it was opened by, or has a commit by, someone who is not on the list of contributors or has no write access, a bot, or an email address GitHub does not know'],
    [pr.draft, 'it is a draft'],
    [pr.base.ref !== pr.base.repo.default_branch, 'it does not target the default branch'],
    [happened('base_ref_changed') || happened('automatic_base_change_succeeded'), 'its base branch was changed since it was opened'],
    [abandoned, 'an earlier pull request from the same branch was closed without merging'],
    [happened('labeled', (e) => e.label.name === policy.humanLabel), `someone asked for a human review with the \`${policy.humanLabel}\` label`],
    // The gate's own dismissals do not count.
    [changesRequested || happened('review_dismissed', (e) => e.actor?.type !== 'Bot' || !e.dismissed_review.dismissal_message?.startsWith(PREFIX)), 'someone requested changes or dismissed a review'],
    [tampered || happened('comment_deleted'), 'someone deleted a comment on it or edited one by the bots'],
    [!complete, 'GitHub did not list all of its commits, their authors, files and comments, or the trees of its latest commit and its base branch'],
    [!eligible, 'it changes a file that the policy lists as eligible neither by kind nor by path'],
    [touched.length, `it touches protected paths: ${touched.join(', ')}`],
    [odd, 'one of its paths has a file or folder name with a character other than an ASCII letter, a digit or one of `._-+`, or a folder name that ends in a dot'],
    [twins, 'two paths in its latest commit or on its base branch differ only in case'],
    [links, 'one of its files is a symbolic link or a submodule, in its latest commit or on its base branch'],
    // A renamed binary looks the same to the API whether or not its content changed.
    [reviewed.some((f) => !f.patch), 'GitHub shows no diff for one of its files, such as a binary, a rename without other changes, an empty file or a very large change'],
    [lines > policy.maxLines, `it changes ${lines} lines outside generated files; the limit is ${policy.maxLines}`],
    [!score, 'Greptile has not scored the latest commit; comment `@greptileai` to ask'],
    [score < policy.minGreptileConfidence, `Greptile's confidence score is ${score}/5; the gate needs ${policy.minGreptileConfidence}/5`],
    [!qodoReviewed, 'Qodo has not reviewed the latest commit, or skipped it as trivial; comment `/agentic_review` to ask, though Qodo may skip a trivial change again'],
    [blocked, 'the bots raised a blocking finding: Greptile P0, P1, security or outside the diff, Qodo High or Medium, or one with no badge the gate knows'],
  ].filter(([failed]) => failed).map(([, reason]) => reason)
}
