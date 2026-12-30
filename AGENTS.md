# proxy-scraper-checker

A Rust program that collects HTTP, SOCKS4 and SOCKS5 proxies from public lists and keeps the ones that work. Every push to `main` that passes CI is released as `build-N`.

## Commands

```sh
cargo +nightly fmt --check
cargo +beta clippy --all-targets --features tui
cargo +beta clippy --all-targets
cargo +beta test --features tui --locked
cargo +beta test --locked
uvx prek run --all-files
```

A real run (`cargo run --release`) connects to thousands of public hosts. Try changes with the tests, or with a `config.toml` that has a couple of sources and a low `max_concurrent_checks`.

## Conventions

- CI fails on any warning from the Rust compiler or Clippy.
- The terminal interface is optional: the code has to build, lint and pass the tests with and without `--features tui`.
- An option is in `src/raw_config.rs`, `config.toml`, `config-schema.json` and `README.md`. No test compares them, so check all four.
- Proxy lists are long and come from strangers. Expect broken lines, huge responses and slow servers, and don't hold more in memory than needed.
- To add a source, show in the pull request how many working proxies it brings that the current sources don't have.
- A dependency goes in `Cargo.toml` as `=x.y.z`. When the dependencies change, regenerate `LICENSE-THIRD-PARTY` as the `licenses` job in `.github/workflows/ci.yml` does.

## Code

- Match the code around it. Names of variables, functions, files, branches and tests are in English.
- Write the least code that solves the problem. First look for what you need in this repository, the standard library and the installed dependencies. Add no options, layers or dependencies nobody asked for.
- Fix the cause in the code that all callers share, not the one case from the report.
- Comments and docstrings describe the code as it is. What it used to do and why you changed it go in the pull request.
- Where the repository has tests, a fix comes with one that fails without it.
- Never get a check green by weakening it: no skipped tests, loosened assertions, suppression comments or lowered limits.
- Leave out reformatting, renames and version bumps that the change doesn't need. Renovate updates the dependencies.

## Pull requests

- Before you start, look for an open issue or pull request about the same thing. Reproduce the problem on the latest default branch, and check the docs, the tests and the changelog to see that it isn't intended.
- One problem per pull request.
- The title follows Conventional Commits, as in `fix: keep the last line`, and becomes the commit message.
- Fill in `.github/pull_request_template.md`. Say how you tested the change and what came out, and claim only what you ran. If a tool for one of the commands above is missing, say which checks you skipped: CI runs the linters and tests too.
- Your work ends when the pull request is merged, not when it's opened. If you have to stop earlier, tell the person you work for what is still unanswered. Deal with the reviews of your open pull requests before you open another one.
- The maintainer may push to your branch. Fetch before you push, and never force-push over someone else's commits.
- If CI fails, read the log. When your change isn't the cause, say so in a comment with the line that shows it, and don't touch unrelated code to get it green.

## CodeRabbit review

CodeRabbit reviews the pull requests here. Every finding needs a fix or an answer from you, small ones included. If the maintainer has already answered one, that settles it.

1. **Wait for the review.** The `CodeRabbit` check on your last commit usually takes 2 to 15 minutes. Only the title `Finished` means it reviewed that commit. A skipped, paused or rate-limited review doesn't fail the check, so read the title. To ask for the missing review, post a comment with nothing in it but `@coderabbitai review`. After a rate limit, wait until it's over first. Drafts get no review until they're marked ready.
2. **Read every finding.** Most are inline threads, which `gh pr view --comments` leaves out. Others are only in the text of the review: architecture, security and lines outside the diff. Those have no thread and are easy to miss.
3. **Check each one against the code.** CodeRabbit is often right and sometimes wrong, so reproduce the problem before you change anything. If it's right, fix the cause, add a test and look for the same mistake in the rest of your change. If it's wrong or not worth it, leave the code alone and have a reason ready.
4. **Push the fixes of one round together.** Every push starts a new review, and after about five of them CodeRabbit pauses.
5. **Reply in every thread, in English.** Say what you changed and in which commit, or why you leave it as it is. Answer the findings without a thread in one pull request comment that starts with `@coderabbitai`. CodeRabbit resolves the thread or argues back, and a new argument needs a new answer. Leave the resolving to CodeRabbit, and never post `@coderabbitai resolve`: it closes every thread, answered or not.
6. **Start again from step 1.** The pull request is ready to merge when the review of your last commit is `Finished` with nothing new, every finding is fixed or answered, and CI is green.

The commands below need Bash and the [GitHub CLI](https://cli.github.com), signed in. If you don't have them, use the GitHub tools you do have, or read `commits/SHA/check-runs?check_name=CodeRabbit`, `pulls/NUMBER/reviews` and `pulls/NUMBER/comments` under `https://api.github.com/repos/monosans/proxy-scraper-checker/`. That works without signing in, up to 60 requests an hour, but doesn't show which threads are resolved. Reviews and comments come 30 to a page: add `?per_page=100` and follow the `Link` header. If you can't post replies, give them to the person you work for to post.

````sh
PR=123
# Step 1: the state and title of the check on the last commit
SHA=$(gh pr view $PR -R monosans/proxy-scraper-checker --json headRefOid --jq .headRefOid)
gh api "repos/monosans/proxy-scraper-checker/commits/$SHA/check-runs?check_name=CodeRabbit" --jq '.check_runs[] | .status + ": " + .output.title'
# Step 2: the text of each review, with the commit it's about. CLEAN drops CodeRabbit's HTML outside code
CLEAN='gsub("(?s)(?<code>```.*?```|~~~.*?~~~|`[^`\\n]+`)|<!--.*?-->|</?(?:a|br|dd|details|dl|img|li|ol|picture|source|strong|sub|summary)\\b[^>]*>"; .code // "") | gsub("\\n\\s*\\n+"; "\n")'
gh api --paginate repos/monosans/proxy-scraper-checker/pulls/$PR/reviews \
  --jq '.[] | select(.user.login == "coderabbitai[bot]" and .body != "") | "=== " + .commit_id[:8] + (.body | split("Review info")[0] | '"$CLEAN"')'
# Step 2: the open threads
gh api graphql --paginate -f url=https://github.com/monosans/proxy-scraper-checker/pull/$PR -f query='query($url: URI!, $endCursor: String) { resource(url: $url) { ... on PullRequest {
  reviewThreads(first: 100, after: $endCursor) { pageInfo { hasNextPage endCursor }
    nodes { isResolved path line comments(first: 100) { nodes { databaseId author { login } body } } } } } } }' \
  --jq '.data.resource.reviewThreads.nodes[] | select(.isResolved | not) | "=== \(.path):\(.line)", (.comments.nodes[] | "[\(.databaseId)] \(.author.login): " + (.body | '"$CLEAN"'))'
# Step 5: reply in a thread, with the number of its first comment
gh api repos/monosans/proxy-scraper-checker/pulls/$PR/comments/NUMBER/replies -f body='Fixed in 1a2b3c4: ...'
````

If a command prints an error, run it again. Its empty output doesn't mean there are no findings.
