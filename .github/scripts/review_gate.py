"""The rules of the review gate; .github/workflows/review-gate.yaml says what the gate does.

`collect` reads the pull request through the GitHub API, `judge` turns what it read into the list of
reasons a human review is needed (empty means cleared), and `gate` posts the check, withdraws
approvals and names the commit to approve. `approve` is the workflow's last step.
"""

import http.client
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

GREPTILE = "greptile-apps"
QODO = "qodo-code-review"
# White space, and the rest of a line, as ECMAScript's `\s` and `.*` define them. Python's `\s` also
# takes some control characters and does not take `\ufeff`, its `.` also takes a carriage return,
# `\u2028` and `\u2029`, and its `$` the place before a final line break. So the patterns spell out
# what they accept, and `\Z` stands for the end of the text.
SPACE = (
    "\t\n\v\f\r \u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a"
    "\u2028\u2029\u202f\u205f\u3000\ufeff"
)
SPACES = "[" + SPACE + "]*"
REST = r"[^\n\r\u2028\u2029]*"
# Greptile's summary comment ends with its confidence that the change is safe to merge, 0 to 5, and
# the commit it reviewed.
GREPTILE_VERDICT = re.compile(
    rf"<!-- greptile_confidence_score:(?P<score>[0-9]) -->{SPACES}"
    rf"<sub>{REST}/commit/(?P<commit>[0-9a-f]{{40}})\){REST}</sub>{SPACES}\Z"
)
# How Qodo's review comment says that Qodo skipped the latest commit as trivial: in words when it
# lists no findings, otherwise only as its review mode.
QODO_SKIPPED = re.compile(
    rf"Qodo did not complete this review|(Review mode: <code>|Review updated until commit ){REST}Skipped</code>"
)
# The severity badge on a finding: Greptile uses P0 to P3 plus security, Qodo High to Low.
BLOCKING = re.compile(r'alt="(P0|P1|security)"|/badge/(?!Low-)')
HARMLESS = re.compile(r'alt="P[23]"|/badge/Low-')
# The gate approves as the cubby-mb app, which other workflows may use too, so its texts start with this.
PREFIX = "Review gate:"
WORKFLOW = ".github/workflows/review-gate.yaml"


def gate():
    """Judges the pull request of the workflow's event, takes a pull request that the gate had approved
    out of the merge queue if its reviews would no longer let it in, withdraws the gate's approvals that
    no longer hold, names the commit to approve, if any, and posts the verdict as a check."""
    number = pull_request_number()
    pr = get(f"/pulls/{number}")
    if pr["state"] != "open":
        # The runner takes commands from what a step prints, such as one that sets its outputs, so
        # the gate prints fixed texts only, never anything it read.
        print("Not open; nothing to do.")
        return
    if (pr["head"]["repo"] or {}).get("full_name") != pr["base"]["repo"]["full_name"]:
        print("From a fork, which always needs a human review.")
        return
    head = pr["head"]["sha"]

    # Outside the try: without this list the gate cannot withdraw an approval, so the run must fail.
    reviews = graphql(
        """query($id: ID!) { node(id: $id) { ... on PullRequest {
          reviews(last: 100, author: "cubby-mb[bot]", states: [APPROVED, DISMISSED]) {
            nodes { fullDatabaseId state body lastEditedAt commit { oid } }
          }
        } } }""",
        pr,
    )["node"]["reviews"]
    try:
        policy = json.loads((Path(__file__).parent.parent / "review-gate.json").read_bytes())
        read = collect(pr, policy)
        # A commit pushed meanwhile would mix the files, tree and verdicts of two commits.
        if get(f"/pulls/{number}")["head"]["sha"] != head:
            raise RuntimeError("a commit was pushed while it read the pull request")
        reasons = judge(policy, **read)
    except Exception as error:  # noqa: BLE001
        # Whatever went wrong, the pull request needs a person.
        reasons = [f"the gate could not evaluate it: {error}"]
    cleared = not reasons

    enforce = os.environ.get("REVIEW_GATE_MODE") == "enforce"
    should_approve = enforce and cleared
    # Anyone with write access can edit a review's text, so an edited one counts as the gate's.
    own = [review for review in reviews["nodes"] if review["body"].startswith(PREFIX) or review["lastEditedAt"]]
    approvals = [review for review in own if review["state"] == "APPROVED"]

    def holds(review):
        return should_approve and (review["commit"] or {}).get("oid") == head

    approved = any(holds(review) for review in approvals)
    withdrawn = [review["fullDatabaseId"] for review in approvals if not holds(review)]
    # GitHub checks reviews only when a pull request enters the merge queue, so one that the gate
    # approved has to be taken out when its reviews would no longer let it in. That comes first, so
    # that a run that fails while it withdraws cannot leave the pull request in the queue.
    if own and not approved:
        queue = graphql(
            """query($id: ID!) { node(id: $id) { ... on PullRequest {
              isInMergeQueue latestOpinionatedReviews(first: 100, writersOnly: true) { nodes { fullDatabaseId state } }
            } } }""",
            pr,
        )["node"]
        # The approvals that this run is about to withdraw do not count.
        states = [
            review["state"]
            for review in queue["latestOpinionatedReviews"]["nodes"]
            if review["fullDatabaseId"] not in withdrawn
        ]
        if queue["isInMergeQueue"] and ("APPROVED" not in states or "CHANGES_REQUESTED" in states):
            graphql("mutation($id: ID!) { dequeuePullRequest(input: { id: $id }) { clientMutationId } }", pr)
    # With the workflow token, so that withdrawing never depends on the app.
    for review_id in withdrawn:
        send(
            "PUT",
            repo_url(f"/pulls/{number}/reviews/{quote(review_id)}/dismissals"),
            {"message": f"{PREFIX} this approval no longer holds, see the Review gate check."},
        )
    if should_approve and not approved:
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            output.write(f"approve={head}\n")

    # Neutral never blocks a merge. In shadow mode the title is the same for every verdict, so the
    # check steers no reviewer; the verdict is on the details page and in the external id.
    if not enforce:
        title = "shadow mode, see details"
    else:
        title = "cleared on the AI reviews" if cleared else "needs a human review"
    if cleared:
        summary = "This pull request could be approved on the AI reviews alone."
    else:
        summary = "This pull request needs a human review:\n- " + "\n- ".join(reasons)
    send(
        "POST",
        repo_url("/check-runs"),
        {
            "name": "Review gate",
            "head_sha": head,
            "conclusion": "neutral",
            "external_id": f"pr={number};cleared={1 if cleared else 0}",
            "output": {"title": title, "summary": summary},
        },
    )


def approve():
    """Approves the commit that `gate` named, as the app whose token the step holds."""
    send(
        "POST",
        repo_url(f"/pulls/{pull_request_number()}/reviews"),
        {
            "commit_id": os.environ["COMMIT"],
            "event": "APPROVE",
            "body": f"{PREFIX} approved on the AI reviews alone. Greptile and Qodo reviewed this commit and the"
            " pull request meets every rule of the gate.",
        },
        # Sent once: sent again after an answer that was lost, it would add a second approval. The gate's
        # other writes are sent again, because a repeat changes nothing: a review is dismissed and a pull
        # request leaves the merge queue only once, and a second check only repeats the first.
        retries=0,
    )


def collect(pr, policy):
    """Reads what `judge` needs to know about the pull request and returns it as keyword arguments for it."""
    read = graphql(
        """query($id: ID!) { node(id: $id) { ... on PullRequest {
          commits(first: 100) { totalCount nodes { commit {
            message committedViaWeb committer { user { login } } authors(first: 100) { nodes { email user { login } } }
          } } }
          comments(first: 100) { totalCount nodes { ...text } }
          reviewThreads(first: 100) { totalCount nodes { comments(first: 1) { nodes { ...text } } } }
          changeRequests: reviews(states: CHANGES_REQUESTED) { totalCount }
        } } }
        fragment text on Comment {
          author { __typename login } body
          edits: userContentEdits(first: 100) { totalCount nodes { editor { login } } }
          oldest: userContentEdits(last: 1) { nodes { diff } }
        }""",
        pr,
    )["node"]
    commits, comments, threads = read["commits"], read["comments"], read["reviewThreads"]

    # The type matters because a person's account can carry the same login as an app.
    def is_by_bot(comment):
        author = comment["author"]
        return author is not None and author["__typename"] == "Bot" and author["login"] in (GREPTILE, QODO)

    bot_comments = [comment for comment in comments["nodes"] if is_by_bot(comment)]
    findings = [comment for thread in threads["nodes"] for comment in thread["comments"]["nodes"] if is_by_bot(comment)]
    by_bots = bot_comments + findings

    # The text of a comment as first posted, which an edited comment has in the oldest of its edits.
    def original(comment):
        if comment["edits"]["totalCount"]:
            return comment["oldest"]["nodes"][0]["diff"] or ""
        return comment["body"]

    # A bot's comments, oldest first: their text now, and as first posted.
    def comments_by(login):
        return [
            {"body": comment["body"], "original": original(comment)}
            for comment in bot_comments
            if comment["author"]["login"] == login
        ]

    # The accounts of AI tools and apps, which commits may credit as co-authors.
    def is_ai(author):
        login = (author["user"] or {}).get("login")
        return login is not None and (login in ("claude", "cursoragent") or login.endswith("[bot]"))

    # The authors, co-authors and committers of its commits. GitHub lists a commit's author first. A
    # commit that somebody else amends keeps its author and gets them as committer. One made in the web
    # interface has GitHub as committer.
    people = []
    for node in commits["nodes"]:
        commit = node["commit"]
        people += [author for i, author in enumerate(commit["authors"]["nodes"]) if i == 0 or not is_ai(author)]
        if not commit["committedViaWeb"]:
            people.append(commit["committer"])
    logins = [(person["user"] or {}).get("login") for person in people]

    files = pages(f"/pulls/{pr['number']}/files")
    # Every file and folder, with its mode, of the latest commit and of the base branch as it is now.
    trees = [get(f"/git/trees/{quote(ref)}?recursive=true") for ref in (pr["head"]["sha"], pr["base"]["ref"])]

    # GitHub caps how much it lists.
    def whole(listed):
        return len(listed["nodes"]) == listed["totalCount"]

    # An author whose email GitHub gives as null counts as `null`, so only a line with `<null>` names them.
    def address(author):
        return "<null>" if author["email"] is None else f"<{author['email']}>"

    # GitHub lists a co-author only if the last paragraph of the commit's message names them. So it listed
    # them all only if each `co-authored-by:` line of the message holds the email of a listed author.
    def co_authors_listed(node):
        authors = node["commit"]["authors"]["nodes"]
        credits = re.findall("co-authored-by:" + REST, node["commit"]["message"], re.ASCII | re.IGNORECASE)
        return all(any(address(author) in line for author in authors) for line in credits)

    complete = (
        all(whole(listed) for listed in [commits, comments, threads, *(comment["edits"] for comment in by_bots)])
        and all(co_authors_listed(node) for node in commits["nodes"])
        and len(files) == pr["changed_files"]
        and not any(tree["truncated"] for tree in trees)
    )
    tampered = any(
        (edit["editor"] or {}).get("login") != comment["author"]["login"]
        for comment in by_bots
        for edit in comment["edits"]["nodes"]
    )

    # Write access as well, because someone who leaves may stay on the list.
    def is_trusted(login):
        if login not in policy["contributors"]:
            return False
        return get(f"/collaborators/{quote(login)}/permission")["permission"] in ("admin", "write")

    # A list, so that the gate asks about every one of them, also after one who is not trusted.
    trusted = [is_trusted(login) for login in dict.fromkeys([pr["user"]["login"], *logins])]
    # Closing a pull request and opening another from the same branch would start its history over.
    owner = os.environ["GITHUB_REPOSITORY"].split("/")[0]
    closed = pages("/pulls", state="closed", head=f"{owner}:{pr['head']['ref']}")
    abandoned = any(not earlier["merged_at"] for earlier in closed)
    changes_requested = read["changeRequests"]["totalCount"] > 0

    # A comment runs the default branch's workflow file, but a review, a label or a push runs the one in
    # the pull request's test merge commit. GitHub does not always make that commit again when the default
    # branch moves, and makes none while there is a merge conflict. So the gate approves only if the two
    # files are the same: otherwise it might not run on an event that should end the approval.
    def workflow(tree):
        return {entry["sha"] for entry in tree if entry["path"] == WORKFLOW}

    merge = pr["merge_commit_sha"]
    merged = get(f"/git/trees/{merge}?recursive=true")["tree"] if merge else []
    events = pages(f"/issues/{pr['number']}/events")
    return {
        "pr": pr,
        "complete": complete,
        "tampered": tampered,
        "trusted": all(trusted),
        "abandoned": abandoned,
        "changes_requested": changes_requested,
        "current": bool(workflow(merged) & workflow(trees[1]["tree"])),
        "events": events,
        "files": files,
        "tree": [entry for tree in trees for entry in tree["tree"]],
        "greptile": comments_by(GREPTILE),
        "qodo": comments_by(QODO),
        "findings": findings,
    }


def judge(
    policy,
    pr,
    complete,
    tampered,
    trusted,
    abandoned,
    changes_requested,
    current,
    events,
    files,
    tree,
    greptile,
    qodo,
    findings,
):
    """Returns the reasons that the pull request needs a human review; none means that it is cleared."""

    def paths_of(file):
        return [path for path in (file["filename"], file.get("previous_filename")) if path]

    paths = [path for file in files for path in paths_of(file)]
    # Tools write the generated files, such as lock files, and nobody reviews those line by line. A file
    # is generated if the policy lists each of its paths, whole and in its exact case. A file of the same
    # name in another folder is not, because code can compile or run a file of any name. A generated
    # file counts no lines, and needs no eligible kind, no diff and no person for a protected path.
    reviewed = [file for file in files if not all(path in policy["generatedFiles"] for path in paths_of(file))]
    reviewed_paths = [path for file in reviewed for path in paths_of(file)]
    lines = sum(file["changes"] for file in reviewed)
    # A file that is not generated can be cleared only if the policy lists its kind, which is the end
    # of its path, or its whole path, both in their exact case, so that a kind of file nobody thought
    # of needs a person.
    eligible = all(
        path.endswith(tuple(policy["eligibleKinds"])) or path in policy["eligibleFiles"] for path in reviewed_paths
    )

    # A protected path needs a person whatever else holds, unless the file is generated. An entry with a
    # slash is the start of a path from the repository root, and one without is the name of a file or
    # folder anywhere in the tree. Case does not count, as on the file systems of macOS and Windows,
    # where some of the builds run.
    def within(entry, path):
        return path.startswith(entry) if "/" in entry else entry in path.split("/")

    touched = [
        entry for entry in policy["protected"] if any(within(entry.lower(), path.lower()) for path in reviewed_paths)
    ]
    # Those file systems also take other spellings for the same name, such as a letter outside ASCII,
    # a short name with a `~` or a folder name that ends in a dot. So a path needs a person unless its
    # names hold only ASCII letters, digits and `._-+` and no folder name ends in a dot.
    odd = any(re.search(r"[^A-Za-z0-9_./+-]|\./", path) for path in paths)
    # On those file systems two paths that differ only in case are one file, so Git writes one over the
    # other. Each path of a merge is in the tree of the latest commit or in that of the base branch, so
    # the gate looks for such a pair among the paths of both. A symbolic link or a submodule shows in the
    # diff as a line of text, but is a link or another repository on disk, on either side of the change.
    tree_paths = {entry["path"] for entry in tree}
    twins = len({path.lower() for path in tree_paths}) < len(tree_paths)
    links = any(entry["path"] in paths and entry.get("mode") in ("120000", "160000") for entry in tree)

    head = pr["head"]["sha"]
    # Greptile keeps a single summary, so a second verdict is one that somebody had it write in a reply.
    verdicts = [verdict for comment in greptile if (verdict := GREPTILE_VERDICT.search(comment["body"]))]
    score = int(verdicts[0]["score"]) if len(verdicts) == 1 and verdicts[0]["commit"] == head else None
    # After a push, Qodo makes its review comment name the new commit, but usually only checks whether
    # its earlier findings are fixed. The commits it reviewed are the one the comment named when it was
    # first posted, and the one in each notice it posts after a later review. It posts that notice even
    # for a review it skipped, so the latest review comment must not say so.
    commit_url = f"{pr['base']['repo']['html_url']}/commit/{head}"
    notice = f"updated up to the latest commit {commit_url}"
    review = next(
        (c for c in reversed(qodo) if c["body"].lstrip(SPACE).startswith("<h3>Code Review by Qodo</h3>")), None
    )
    qodo_reviewed = (
        review is not None
        and not QODO_SKIPPED.search(review["body"])
        and (
            f"<!-- {commit_url} -->" in review["original"]
            or any(c["body"].startswith("[Code review]") and c["body"].rstrip(SPACE).endswith(notice) for c in qodo)
        )
    )
    # A finding blocks if it carries a blocking badge or none that the gate knows, and keeps blocking
    # after it is fixed or its thread is resolved. Qodo's review comment lists its findings too, and is
    # there before they are. Greptile puts findings it cannot attach to the diff in a comment that it
    # empties once they are fixed, so that comment always blocks.
    blocked = (
        any(BLOCKING.search(c["body"]) for c in qodo)
        or any("<!-- greptile_outside_diff -->" in c["body"] for c in greptile)
        or any(BLOCKING.search(f["body"]) or not HARMLESS.search(f["body"]) for f in findings)
    )

    # Events are the pull request's history, so these rules never clear: a human-review label
    # still counts after it is removed, and a request for changes after it is dismissed.
    def happened(event, also=lambda e: True):
        return any(e["event"] == event and also(e) for e in events)

    # The gate's own dismissals do not count: a bot made them, with a message that starts with `PREFIX`.
    def by_a_person(e):
        if (e["actor"] or {}).get("type") != "Bot":
            return True
        return not (e["dismissed_review"]["dismissal_message"] or "").startswith(PREFIX)

    reasons = []

    def rule(broken, reason):
        if broken:
            reasons.append(reason)

    rule(
        not trusted,
        "it was opened by, or has a commit by, someone who is not on the list of contributors or has no write"
        " access, a bot, or an email address GitHub does not know",
    )
    rule(pr.get("draft"), "it is a draft")
    rule(pr["base"]["ref"] != pr["base"]["repo"]["default_branch"], "it does not target the default branch")
    rule(
        happened("base_ref_changed") or happened("automatic_base_change_succeeded"),
        "its base branch was changed since it was opened",
    )
    rule(abandoned, "an earlier pull request from the same branch was closed without merging")
    rule(
        not current,
        "it has a merge conflict, or its test merge commit holds another version of the gate's workflow, so the"
        " gate would miss some of its events; rebase it",
    )
    rule(
        happened("labeled", lambda e: e["label"]["name"] == policy["humanLabel"]),
        f"someone asked for a human review with the `{policy['humanLabel']}` label",
    )
    rule(
        changes_requested or happened("review_dismissed", by_a_person),
        "someone requested changes or dismissed a review",
    )
    rule(tampered or happened("comment_deleted"), "someone deleted a comment on it or edited one by the bots")
    rule(
        not complete,
        "GitHub did not list all of its commits, their authors, files and comments, or the trees of its latest"
        " commit and its base branch",
    )
    rule(not eligible, "it changes a file that the policy lists as eligible neither by kind nor by path")
    rule(touched, f"it touches protected paths: {', '.join(touched)}")
    rule(
        odd,
        "one of its paths has a file or folder name with a character other than an ASCII letter, a digit or one"
        " of `._-+`, or a folder name that ends in a dot",
    )
    rule(twins, "two paths in its latest commit or on its base branch differ only in case")
    rule(links, "one of its files is a symbolic link or a submodule, in its latest commit or on its base branch")
    # A renamed binary looks the same to the API whether or not its content changed.
    rule(
        any(not file.get("patch") for file in reviewed),
        "GitHub shows no diff for one of its files, such as a binary, a rename without other changes, an empty"
        " file or a very large change",
    )
    rule(
        lines > policy["maxLines"],
        f"it changes {lines} lines outside generated files; the limit is {policy['maxLines']}",
    )
    rule(score is None, "Greptile has not scored the latest commit; comment `@greptileai` to ask")
    rule(
        score is not None and score < policy["minGreptileConfidence"],
        f"Greptile's confidence score is {score}/5; the gate needs {policy['minGreptileConfidence']}/5",
    )
    rule(
        not qodo_reviewed,
        "Qodo has not reviewed the latest commit, or skipped it as trivial; comment `/agentic_review` to ask,"
        " though Qodo may skip a trivial change again",
    )
    rule(
        blocked,
        "the bots raised a blocking finding: Greptile P0, P1, security or outside the diff, Qodo High or"
        " Medium, or one with no badge the gate knows",
    )
    return reasons


def pull_request_number():
    """The number of the pull request that the workflow's event is about."""
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
    return (event.get("issue") or event["pull_request"])["number"]


def repo_url(path):
    """The address of a path of the repository in GitHub's REST API."""
    return f"{os.environ['GITHUB_API_URL']}/repos/{os.environ['GITHUB_REPOSITORY']}{path}"


def quote(text):
    """The text as one part of a path in an address."""
    return urllib.parse.quote(text, safe="")


def get(path):
    """What GitHub's REST API answers for a path of the repository."""
    return send("GET", repo_url(path))[0]


def pages(path, **query):
    """Every item of a list of the repository, which GitHub's REST API answers a hundred at a time."""
    items = []
    url = repo_url(path) + "?" + urllib.parse.urlencode({"per_page": 100, **query})
    while url:
        page, headers = send("GET", url)
        items += page
        following = re.search("<([^>]+)>;" + SPACES + 'rel="next"', headers.get("Link") or "")
        url = following[1] if following else None
    return items


def graphql(query, pr):
    """The data that GitHub's GraphQL API answers a query or mutation about the pull request with."""
    answer = send("POST", os.environ["GITHUB_GRAPHQL_URL"], {"query": query, "variables": {"id": pr["node_id"]}})[0]
    if "errors" in answer:
        raise RuntimeError("GitHub's GraphQL API answered with errors")
    return answer["data"]


def send(method, url, body=None, retries=3):
    """Sends one request to GitHub's API and returns the JSON and the headers of the answer.

    A request that fails on the network, whose answer is cut short or is not JSON, or that fails with
    a status other than those that blame the request itself, is sent again up to `retries` times,
    after 1, 4 and 9 seconds.
    """
    request = urllib.request.Request(
        url,
        data=None if body is None else json.dumps(body).encode(),
        headers={
            "Accept": "application/vnd.github+json",
            "Content-Type": "application/json",
            "X-GitHub-Api-Version": "2022-11-28",
        },
        method=method,
    )
    # The token is set apart from the headers above, which urllib repeats to wherever an answer redirects.
    request.add_unredirected_header("Authorization", f"Bearer {os.environ['GITHUB_TOKEN']}")
    attempt = 0
    while True:
        try:
            # The time limit keeps a request that stalls on every attempt well inside the job's own limit.
            with urllib.request.urlopen(request, timeout=60) as response:
                answer = json.load(response)
                # GraphQL answers with status 200 when GitHub fails to run a query, which counts as a 500.
                errors = answer.get("errors") if isinstance(answer, dict) else None
                if errors and "Something went wrong while executing your query" in errors[0]["message"]:
                    raise urllib.error.HTTPError(url, 500, "GitHub failed to run the query", response.headers, None)
                return answer, response.headers
        except urllib.error.HTTPError as error:
            if attempt == retries or error.code in (400, 401, 403, 404, 422):
                raise
        except (OSError, http.client.HTTPException, ValueError):
            if attempt == retries:
                raise
        attempt += 1
        time.sleep(attempt**2)


if __name__ == "__main__":
    {"gate": gate, "approve": approve}[sys.argv[1]]()
