# Pull request automation

`.github/workflows/pr-automation.yml` classifies ready, open pull requests and calls `.github/workflows/review-pipeline.yml` for at most three automated reviews.
Automatic review stops at `ai-reviewed/3` unless a maintainer uses force mode; classification keeps running.
Manual review requests, including forced reviews, require a successful GitHub Actions-owned `AI classification` check for the current head with valid machine state.
They fail visibly before any reviewer starts when that prerequisite is missing, stale, or invalid; automatic CI and classification-complete races instead skip normally.
The review gate and final writer both read every page of current exact-head `CI` runs and authorize only the latest run ID and attempt.
The triggering `workflow_run` event is authoritative for its own generation, so a run listing that still lags behind it cannot hide a green run.
Both readers briefly re-list while the listing is behind instead of treating lag as staleness; a newer run ID or attempt still wins and is never retried.
The final lifecycle reconciliation receives the same observed CI event and uses bounded listing-lag retries for every other wake-up.
Workflow and per-pull-request mutation groups use non-canceling `queue: max` concurrency, so stale queued wake-ups revalidate live state instead of canceling active publication.
Model analysis fails closed when the reviewable pull request diff exceeds the applicable evidence limit.
The trusted `evidence-diff-attributes` policy represents reproducibly verified generated artifacts with binary-change markers.
The automation posts guidance on the pull request instead of invoking a model with partial evidence.

## Recovering from an automation failure

If a PR has the `automation-failed` label, check the latest commit and the **Pull request automation** run summary.
If the failure belongs to an older commit, follow the checks on the current head.
If you lack write access, ask a maintainer for help on the PR and include the commit SHA and a link to the failed check or run.
`@github-actions review-ready` requests human review after findings and cannot retry automation.

With write access, check for an active run and let it finish before intervening.
If publication failed or its outcome is unclear, compare the run logs with the reviews, checks and count labels on the current commit.
If any part of the result was published, stop and repair the inconsistent state manually.
A retry could duplicate a review or leave the count incorrect.

- Use **Re-run failed jobs** on the original run only after confirming that the job failed before publishing any part of the result, for example while claiming ownership.
  The same workflow run can continue its lease.
- If automation recorded a failure and needs a fresh attempt, address the cause in the run summary first.
  Open **Actions → Pull request automation → Run workflow**, select `master`, enter the PR number and leave `force` off.
  - For a failed classification, leave `review` off.
  - For a failed review, confirm that `AI classification` is valid and the latest `CI` run passed on the current commit, then enable `review`.

Check the resulting classification or review on the current commit.
A fresh run still respects the [review policy](#classification-and-review-policy) and [fork limits](#size-and-fork-limits).

## Comparing review models locally

[Benchmark profiles](pr-automation/benchmarks/profiles/README.md) describe the five complete configurations and the limits of their public evidence.
R0 uses the ten model assignments from [#2818](https://github.com/Devolutions/IronRDP/pull/2818) at high effort.
The [December 2026 comparison](pr-automation/benchmarks/results/2026-12-17/README.md) retains R0 because the lower observed costs came with additional high-severity misses.
The comparison holds prompts, tools, routing, stage budgets and validation constant.
The local runner reads the [versioned corpus](pr-automation/benchmarks/corpus-v1/README.md) and never publishes results on GitHub.

Use a full checkout, Git, Bash, Node 24 and npm 11.17 or newer.
Keep experiment files in a private directory outside the checkout on the same volume as the staged protocol files.
They include source snapshots, model findings, generation identifiers and accounting records.
Use a trusted checkout of `awakecoding/openspecs` at the exact commit supplied to `sources`.
Run the following from the repository root with `trial`, `openspecs` and `sha` set in the shell.

```sh
npm ci --prefix .github/actions/openai-agent
runner=.github/pr-automation/benchmark-review.js
node "$runner" sources "$trial" "$openspecs" "$sha"
node "$runner" freeze "$trial" "$trial/review-sources/windows-protocols"
node "$runner" verify "$trial"
```

The frozen manifest binds the historical revisions, evidence, model settings, trusted runtime files, reference corpus and randomized schedule.
Historical analysis uses recorded compatibility assessments for the public facade.
It omits lifecycle and publication gates, historical comments and overlap candidates.
Overlap accuracy is unscored.
Each profile receives the same original diff and sanitized head.
A PR's configurations run serially in seeded order, with up to eight PRs in flight and production specialist selection within each.

Only `preflight`, `run` and `resume` need `OPENROUTER_API_KEY` from a private secret source.
Each can incur charges.
Keep the same account policy throughout the comparison.
The classifier, reviewers and local benchmark share the [GLM 5.4 price reference][price-reference] and [recorded ceilings][price-ceilings].
An ordinary endpoint price above $1.20 per million input tokens, $4 per million output tokens or $0 in flat request fees disqualifies the route.
The action sends the ceilings and eligible route tags only to `https://openrouter.ai/api/v1` and rejects other connections for capped requests.
Tests verify the outgoing requests.
The client relies on OpenRouter to enforce the limits on fallback routes and cannot independently verify each billed rate.
These limits do not cap total spending.
A successful account preflight exercises tools, continuation, JSON and repair for each distinct model and effort.
It cannot establish the provider's internal reasoning budget.

[price-reference]: pr-automation/benchmarks/profiles/z-ai--glm-5.4.json
[price-ceilings]: pr-automation/benchmarks/profiles/rosters-v2.json

```sh
node "$runner" preflight "$trial"
node "$runner" run "$trial"
node "$runner" report "$trial"
```

Use `node "$runner" resume "$trial"` after interruption.
If a lock remains, verify that the recorded process stopped before removing the `running` file.
The runner records a start before each invocation and preserves incomplete attempts as potentially billed.
Only explicit retryable failures allow a fresh invocation, up to three total per stage.
Completed outputs stay bound to their original case, profile and upstream inputs.
A shared terminal route failure blocks further calls to that model.
Keep previous attempt ledgers when revising an experiment.
Use a separate directory for changed inputs and record earlier preflight spending in `prior-preflight.json` as an array of invocation records.

Give independent evaluators `blind.json` and the frozen source evidence.
Record judgments in `adjudication.json` using the [judgment format](pr-automation/benchmarks/profiles/README.md#adjudication-and-accounting).
Validate new defects against the original change, version the issue inventory as `inventory.json` and rerun `report` to score all five configurations together.
Review `report.md` alongside the local accounting details in `report.json`.
The bug-enriched sample supports paired comparisons on these cases.
It cannot establish typical defect prevalence, false alarms on clean PRs or effectiveness for reviewers that never ran.

## Review pipeline

Classification and review use [OpenRouter's OpenAI-compatible endpoint](https://openrouter.ai/api/v1).
OpenRouter enforces the provider allowlist assigned to the workflow key.
The classifier, Rust style reviewer, and code compressor use `z-ai/glm-5.3-flash`.
The skeptical reviewer uses `deepseek/deepseek-v4.1-flash` to examine the diff independently of the GLM reviewers.
The general reviewer and remaining specialists use `z-ai/glm-5.3`.

The pipeline performs these stages:

1. Prepare a SHA-bound changed-file manifest, diff, pull request context, and read-only head tree.
2. Classify risk, scope, legitimacy, overlap with another pull request, and protocol relevance.
3. Apply workflow-controlled routing rules and persist the canonical review plan in the `AI classification` check.
4. Run selected specialists as parallel matrix jobs.
5. Validate each specialist result, then aggregate the results in the canonical order `protocol`, `skeptical`, `intent-drift`, `intent-review`, `test`, `dependency`, `code-compressor`, `rust-style`.
6. Run the general reviewer as an independent reviewer and verifier.
7. Validate its candidate dispositions, findings, locations, and provenance.
8. Report every stage outcome, failure reason, and metric back to the caller.
9. Resolve validated state and publish through the serialized writer.

`.github/workflows/review-pipeline.yml` is reusable and `workflow_call` is its only trigger.
The caller owns reviewer selection and publication.
The pipeline owns evidence, specialists, aggregation, the general review, and validation.

`required-reviewers` names the specialists that must succeed, and the caller is authoritative.
The pipeline only falls back to the classification gate when that input is absent.
The evidence job settles that question once per invocation, and every later stage reads the resolved list rather than interpreting the policy again.
A stage that cannot read the resolved list treats every selected reviewer as mandatory.

Workflow routing selects the code-compressor for every eligible review.
Protocol-related changes always require the protocol specialist.
Medium- and high-risk changes always require the skeptical specialist.
Deterministic analysis also selects these optional specialists from the pull request's file list and patches, mirroring the `code-review` skill:

- `intent-drift` runs when a changed path is governed by an intent file on `master` or added by the pull request, following the `intent-files` placement rule.
- `intent-review` runs when the pull request adds or modifies an `INTENT*.md` or `*.intent*.md` file.
- `test` runs when a changed, non-removed Rust or C# file holds tests, as described below.
- `dependency` runs when a `Cargo.toml`, `Cargo.lock`, `package.json`, `package-lock.json`, or `.csproj` file gains lines.
- `rust-style` runs when a `.rs` file gains lines.

A changed Rust or C# file that is not removed selects `test` when it is on a test path, or when its content at the pull request's merge base, which the patches are relative to, or at the pull request's head contains a test marker.
A marker in the added lines decides without reading either revision; otherwise the merge base is read first, then the head, each fetched once into the trusted checkout and only scanned as text.
Markers are matched over the whole text, so attributes may span lines: in Rust, `#[test]`, `#[<path>::test]`, `#[rstest]`, `#[case(`, `proptest!`, `expect![`, and `#[cfg(...)]` whose predicate names `test` other than as `not(test)`; in C#, `[Fact]`, `[Theory]`, `[Test]`, `[TestMethod]`, `[TestCase]`, and `[InlineData`.
A `#[cfg(` predicate is scanned for at most 4 KiB, and one still open at that bound or at the end of the text counts as a marker, which keeps the scan linear.
The rule is deliberately coarse: a production-only edit in a file that also holds tests selects `test`, because locating edits inside tests kept missing lexical forms.
An unresolvable merge base, a head that cannot be fetched, or an unreadable file also selects `test`.
A renamed file matches the governed-path, intent-file, test-path, and manifest rules under both its old and new paths.

`contract-review` joins with the first `CONTRACT*.md`, as one agent configuration, one prompt, and one path rule.
Each specialist loads its skill and the skills it invokes as methodology from the trusted workflow checkout, so a test fails when a configured file is missing.
Model output cannot select parallelism.

Specialists use one bounded candidate schema.
Each candidate binds to the expected head SHA, a configured reviewer ID, a changed path, an optional added-line range, a severity, a question flag, and a unique finding ID.
Protocol candidates also carry structured protocol references.
The `protocol`, `skeptical`, and `code-compressor` specialists report at most 20 findings and the conditional specialists at most 10, so the maximum-shaped general review stays within the runtime's 1 MiB model message limit.
Schema line and pull-request numbers stop at the signed 32-bit GitHub API integer maximum, while validators retain safe-integer checks.
One specialist never receives another specialist's output.
The validated aggregate of all selected specialists is bounded to 1 MiB, which accommodates every maximum schema-valid specialist result.
Review payloads move between action, validation, reusable workflow, caller, and writer as workspace files and one-day artifacts rather than environment variables or job outputs.
The classifier alone uses a direct output because a conservatively escaped maximum schema payload stays below 32 KiB, well below Linux's 128 KiB per-entry limit.

The general reviewer independently inspects the pull request, attempts to falsify every candidate, and records exactly one `accepted`, `refined`, or `rejected` disposition per candidate.
A candidate is one entry in the findings of a reviewer the aggregate reports as valid, so a reviewer that failed or reported nothing contributes none.
It can merge overlapping candidates and add findings that no specialist reported.
Only the validated general-review result can be published.
Final review validation renders the escaped GitHub review payload and rejects output above GitHub's 65,536-character review-body limit before publication.

## Reviewer output validation

Every logical model call can make up to four retry HTTP attempts after its initial HTTP attempt.

`.github/pr-automation/output-normalizer.js` is the trusted stage-specific canonicalizer.
It projects unknown properties only at strict schema-object boundaries and normalizes only product-declared non-authoritative summary tails before local schema validation.
The classifier uses its normalizer without a semantic validator, and repairs schema-invalid output inside the same conversation at most twice.
Every stage prompt states the character limit of each free-text field its schema bounds, because a model writes prose against the prompt and an over-long strict field fails the stage once repairs run out.
Specialist and general stages normalize first, validate the local JSON Schema, then call `.github/pr-automation/agent-validator.js` with bounded metadata naming the stage, reviewer, expected SHA, and trusted context files.
The validator reads the changed-file manifest, the protocol corpus, and the specialist aggregate itself, from paths only the trusted workflow can write.

The validator distinguishes two outcomes.
A wrong head SHA, an unchanged path, a malformed line range, an unverifiable protocol citation, or a missing candidate disposition is correctable, so the runtime repairs the output inside the same conversation, at most twice.
Final-review rejections describe validation failures without quoting model text.
Disposition-map errors are reported together, so repairs do not have to discover missing candidates one at a time.
A stale or unavailable trusted input is not correctable, so the stage fails immediately instead of burning repair attempts.
Repair may correct a finding but may never drop one, and a stage fails when it cannot produce valid output.

Repair happens inside one invocation, so the pipeline never restarts a reviewer to fix its output and keeps no checkpoints of its own.

## Stage execution

Transient failures retry only within the logical model call that experienced them.
Reviewer stages never restart, so each pipeline stage has one outcome and one set of diagnostics.
Evidence is prepared once and every stage reads the same bytes.
Artifacts stay inside the pipeline execution, and a later caller run starts fresh rather than inheriting results across runs.

The pipeline returns every failed stage with its reason and failure category, not just the first failure.
It also returns per-stage token usage, elapsed time, request-retry count, and output-repair count.
Unmeasured metrics are reported as missing rather than as zero.
The aggregate marks itself incomplete whenever a stage that called a provider could not account for its usage.
Each stage records whether it called a provider, so the caller's totals are the pipeline's own.

`.github/pr-automation/review-report.js` defines the one report schema the pipeline writes and the caller reads, so the two sides cannot drift.
The caller parses it with `parseReport`, which never throws and never reads a malformed or unsupported report as success.

## Visible finding format and sources

Published findings use severity as the only ranking signal:

| Severity | Indicator |
| --- | --- |
| `critical` | `:purple_circle:` |
| `high` | `:red_circle:` |
| `medium` | `:orange_circle:` |
| `low` | `:yellow_circle:` |

Questions append `:question:` after the severity indicator.
A successful review with no findings shows `:green_circle:` in its main comment.

Workflow code derives a visible prefix from validated source references.
The model cannot provide or override the prefix.

Examples include:

```text
[protocol]
[skeptical]
[code-compressor]
[rust-style]
[protocol + skeptical]
[general]
```

Specialist-derived findings list every distinct source category in deterministic order.
Findings discovered only by the general reviewer use `[general]`.
The prefix appears in both inline comments and review-body findings.
Model-generated titles and rationales remain untrusted and are escaped independently.

## Model runtime

`.github/actions/openai-agent` is a bundled JavaScript action built on the official OpenAI SDK.
It loads a workflow-controlled agent configuration, prompt, output schema, methodology, and filesystem capability list.
It exposes only `read_file`, `list_files`, and `search_text`.
Its workflow-controlled configuration enforces turn, tool-call, path, byte, line, recursion, result, stream-idle, stage, request-retry, and output-repair limits.
The runtime bounds raw streamed bodies and accepted serialization independently of schema value bounds.
For large review schemas, accepted output is written once to a workflow-controlled target in the action's dedicated workspace directory; the action rejects symlinks, existing targets, and paths outside that directory.
The target is action input rather than an echoed success output, and workflow consumers select their known path from the action step outcome.
The caller can opt into a trusted synchronous normalizer and a trusted validator from the workflow checkout and pass bounded validator metadata.
The action normalizes after parsed-value Unicode sanitization, then validates a genuine JSON value, serialization bound, and schema before the validator.
For validator checks, `previousCandidate` is the earliest canonical JSON-parsed candidate in the repair sequence, including a value that did not pass local schema and may be any JSON type.
Validator-directed corrections may use only necessary bounded read-only evidence lookup, while invalid output remains terminal after its configured repair budget.
One model turn is one logical model call.
The action owns retry HTTP attempts for that logical call through the SDK's public completion API and honors valid `Retry-After` delays.
Pre-header failures, status failures, interrupted streams, and structurally malformed streams share one retry budget and discard partial response state before resending the unchanged history.
Known transient statuses retry, while known terminal statuses stop despite provider retry hints.
Every request streams under a per-attempt raw-body and idle-progress budget plus one monotonic stage deadline that also covers backoff, tools, validation, and repair.
Production configurations explicitly request high reasoning effort and leave the provider token cap unset.
All ten use strict parameter routing with the [benchmark price ceilings](#comparing-review-models-locally).
Capped requests omit the optional parallel tool call preference because strict routing can exclude otherwise eligible endpoints.
The runtime validates the entire batch against its remaining tool budget and executes each call sequentially.
The runtime assembles reasoning, content, usage, finish reason, and indexed tool-call fragments, and no tool executes until the complete batch passes preflight.
Strict provider JSON Schema mode is opt-in only for a configured supported endpoint; local validation always remains enforced.
It reports safe activity, deterministic logical-call and HTTP-attempt indices, request and tool-result byte counts, retry and repair counts, finish reason, available token usage with completeness state, bounded provider error codes, and machine-readable terminal or transient failure categories through one diagnostics output.
The workflow job timeout covers one reviewer stage plus cleanup so a bounded failure can still be persisted.

The action exposes no command execution, writes, Git operations, GitHub APIs, environment access, arbitrary network access, or generic URL fetching.
It logs bounded metadata only and never logs prompts, pull request content, tool arguments, tool results, model responses, provider response bodies, or credentials.

The action directory contains no IronRDP prompts, reviewer identities, routing, OpenSpecs handling, state resolution, or publication policy.
It can move to the public Devolutions Actions repository without deleting repository-specific code.
Extraction should preserve the bundled artifact, lockfile, tests, input contract, and consumer-controlled configuration.

## Evidence and filesystem boundaries

`.github/pr-automation/fetch-pr-evidence.sh` runs from the base checkout without repository credentials.
It binds evidence to the resolved base and head SHAs and computes the merge-base diff.
The untrusted head tree is available only for surrounding context.

Before model access, the script removes all symlinks and recursively removes denylisted contributor-controlled agent instructions and provider metadata.
Those files remain visible in the authoritative diff as reviewable changes.
The runtime rejects absolute paths, traversal, `.git`, symlinks, junctions, realpath escapes, binary files, oversized files, and paths outside explicit capabilities.

The evidence job fetches bounded pull request discussion and line-location data with read-only GitHub permissions.
It verifies the head before and after collection.
Final publication rechecks the current head before mutation.

## Protocol corpus

The protocol specialist reads the Microsoft Open Specifications as inert data under `review-sources/windows-protocols`.
The test specialist reads the same corpus to verify expected behavior tied to a specification, including when the test specialist is selected independently.
If the corpus is unavailable, the test specialist can still review the tests and flag expectations it could not verify.
The test specialist's workflow summary records the downloaded corpus commit or reports reduced coverage when the corpus is unavailable.
The workflow fetches the latest `awakecoding/openspecs` master without credentials and copies only allowlisted regular Markdown files.
It excludes skills, instruction files, symlinks, submodules, executables, and workflow metadata.

Citation validation uses the same corpus commit that the specialist read, and the evidence job records its SHA in the job summary.
Every protocol ID, section number, and heading must exist in that fetched commit.
An unavailable corpus, protocol specialist, or protocol validation blocks publication for a mandatory protocol review.

## Classification and review policy

Risk labels express required maintainer scrutiny:

| Label | Meaning |
| --- | --- |
| `risk/high` | Substantial core public API impact. |
| `risk/medium` | Behavioral change without substantial core public API impact. |
| `risk/low` | Self-contained change without cross-crate behavioral impact. |
| `risk/unknown` | No valid classification was available. |

`cargo-semver-checks` incompatibility forces `risk/high`.
The API check builds baseline and head rustdoc JSON with `cargo rustdoc --locked`,
so both builds use their committed dependency versions before comparison.
A model-suspected breaking change promotes `risk/low` to `risk/medium`.
Path rules can add `scope/core`, `scope/web`, `scope/ffi`, and `scope/tooling`.
The classifier controls `scope/cross-cutting`, `kind/technical-debt`, and documentation-only classification.

Automatic review runs for every open, non-draft pull request that passes the remaining gates.
Every non-bot author is eligible immediately, including first-time contributors; there is no prior-merge requirement.
Automatic review requires successful CI for the exact classified head.
Each distinct eligible green head advances one canonical count label from `ai-reviewed/1` through `ai-reviewed/3`.
Mixed count labels block automatic review until repaired; legitimacy triage and `ai-reviewed/3` also block it.
A suspected overlap with another pull request is advisory: at confidence 0.85 or greater it adds `triage/overlap` and a non-blocking comment, and review proceeds under the usual gates.
The classifier reports possible shared scope in `overlap`, using candidate titles and truncated bodies.
An unavailable or invalid exact-head classification or an attempted eligible review adds only `automation-failed`.
`needs-review` means a human reviewer can act now and is the current next actor.
`needs-author-action` means the pull request author is the current next actor.
Lifecycle reconciliation is the only writer of these mutually exclusive actor labels.
`automation-failed` is orthogonal and may coexist with `needs-author-action` only when independent exact-head CI failure requires author action.
After a successful review-count transition, its app-owned exact-head check stores a bounded, versioned `findings` or `no-findings` receipt bound to the count and published review marker.
Reconciliation validates the check app, SHA, external ID, conclusion, receipt schema, and exact receipt keys before using that outcome.
The newest trusted successful exact-head check is canonical, including explicit forced reviews.
An existing successful check without a receipt fails closed and preserves actor labels until a compatible outcome is available.
With green exact-head CI, findings select `needs-author-action` even at `ai-reviewed/3`, while no findings select `needs-review`.
When no code change is needed after a findings-bearing review, the PR author or a collaborator with live `write`, `maintain`, or `admin` permission may comment `@github-actions review-ready` to request human review.
The comment must stand alone apart from surrounding whitespace and cannot contain line breaks; resolving inline threads is optional guidance, not a gate.
This handoff works after `/1`, `/2`, or `/3` without a model call or review-count increment, and never bypasses CI, draft, closure, lease, or automation-failure gates.
The command can be accepted while CI is pending or failing, but only green current exact-head CI and clear lifecycle gates select `needs-review`; failed CI still selects `needs-author-action`.
Editing or deleting the source comment after acknowledgement does not revoke it; a new head or newer same-head authoritative review supersedes it.
The separate app-owned exact-head `AI review-ready` check stores a bounded, versioned receipt binding head SHA, source comment ID, latest published bot review ID, and authoritative review check ID.
Reconciliation validates the check's server-assigned completion timestamp, app, exact SHA, name, external ID, success, and receipt before prioritizing acknowledgement over findings.
Duplicate deliveries and further comments for the same review do not create competing checks; a newer findings review can replace the existing head-bound acknowledgement.
After a third review, a newly classified head with green exact-head CI hands off to `needs-review` without a fourth review only when the latest published bot review matches a trusted `/3` receipt; legacy receipts never authorize this handoff.
Contributor changes acknowledge findings; automation does not verify their resolution.
Missing, pending, or nonstandard terminal CI conclusions select neither actor.
Draft pull requests and active automation leases select neither actor.
Closed pull requests select neither actor, and reopening derives the actor again from current exact-head state.

Bot-authored pull requests do not run automatic routes, but lifecycle reconciliation still clears invalid actor labels.
Force mode can override policy gates for an open pull request at its current head after a trusted, valid classification for that exact head selects its reviewers.
Force mode never bypasses classification validity, evidence retrieval, output validation, filesystem restrictions, protocol citation validation, or stale-head checks.
Forced reviews consume the next count when one is available and retain `ai-reviewed/3` after the terminal count.

## Supersession lease

Automatic classification and review claim their existing canonical check run before provider work.
The in-progress check contains only a versioned ownership marker with the kind, exact head SHA, workflow run ID, and run attempt.
Admission reads all matching check history, accepts only the GitHub Actions app, and blocks while the marked owner is active.
The workflow run owns the lease across attempts, so a rerun can continue the same lease while other runs stay blocked.
Canonical success is absorbing for an exact head, so later automatic or forced neutral and failure states do not change its check, labels, comments, or review count.
Classification admission, review admission, result publication, and lifecycle reconciliation serialize through one per-pull-request mutation boundary.
Automatic review validates the live PR, exact head, CI generation, policy, authoritative classification, and review count before claiming, then validates those facts with active lease ownership after the claim and before provider work or publication.

This is deliberately at-least-once execution.
If a run crashes after provider work, a later run may repeat the model call after the owner is terminal, canceled, or missing.
A duplicate automatic review marker without a trusted successful receipt, or a failure after partial publication, stops fail-closed for manual repair.
The automation does not recover artifacts or store a transaction ledger.

## Size and fork limits

Size uses the larger bucket from counted changed lines or touched files:

| Label | Counted changed lines | Touched files |
| --- | ---: | ---: |
| `size/XS` | 0-49 | 1-2 |
| `size/S` | 50-199 | 3-5 |
| `size/M` | 200-449 | 6-10 |
| `size/L` | 450-899 | 11-20 |
| `size/XL` | 900-1299 | 21-49 |
| `size/XXL` | 1300 or more | 50 or more |

`size/XXL` is informational and does not block classification or review.
The evidence diff limit is 4 MiB.
Evidence above that limit fails closed without sending a partial diff to a model.

Fork-origin pull requests share a repository-wide quota of 50 pull requests per UTC day.
`OWNER` and `MEMBER` pull requests are exempt and do not count toward the quota.
Same-repository pull requests are also exempt.

## State, publication, and failure behavior

SHA-bound GitHub checks carry classification and review state between permission-isolated jobs.
Workflow artifacts carry evidence and validated results between review-pipeline jobs.
The final writer serializes its mutations per pull request and then reconciles actor labels from a fresh live snapshot.
It retries GitHub 5xx responses up to three times with 1, 2, and 4 second delays for reads, updates, deletions, and label additions.
It never retries creating a comment, review, check run, or dispatch, because GitHub may have applied the first request.
Workflow-level cancellation retains the established event and label grouping.
The final writer rechecks the current head, current review policy, authoritative classification, lease, review count, and, for successful non-forced review or handoff, the latest exact-head CI generation.
Model-execution jobs have read-only or empty permissions.
The run summary links the pull request the run resolved.

The general reviewer starts only after all specialists finish.

Inline comments target only validated added lines.
Other findings appear in the review body.
All model prose is escaped to neutralize Markdown, HTML, mentions, issue references, and links.

Specialist failures are recorded explicitly.
An optional specialist failure completes the review with reduced coverage and names the unavailable reviewer in the review and check.
Detailed failure reasons appear only in the workflow summary.
Every failed stage is reported, not only the first one.
A mandatory specialist failure, invalid aggregate, invalid final review, exhausted limit, provider failure, or unavailable evidence applies only `automation-failed`.
Stale heads stop publication without mutation.
Failed reviews do not increment the automated review count, and successful reviews transition removal-first to exactly one count label so an interrupted transition undercounts rather than overcounts and may require manual repair.
Cancelled runs do not publish fallback state.
Events are wake-up and identity hints rather than actor-label transitions.
Classification and review result resolvers provide facts but do not write actor-label deltas.
An admitted automatic classifier that becomes draft publishes nothing, and a later ready event may retry it.
An admitted automatic review may publish its validated review, successful check, and review count while draft when its exact-head guards still pass, but it publishes no actor label.
An admitted automatic review may publish the same validated result on a closed unmerged pull request when its exact-head guards still pass, so reopening can reconcile from the receipt.
Merged pull requests and changed heads suppress publication.
If GitHub rejects review creation on a closed unmerged pull request, the lease completes neutral without publishing partial review state.

## Configuration and upgrades

Every OpenRouter job declares:

```yaml
environment: llm-providers
```

Every model invocation receives its credential through:

```yaml
api-key: ${{ secrets.OPENROUTER_API_KEY }}
```

The environment must contain the secret named exactly `OPENROUTER_API_KEY`.
Do not add a second provider secret or expose this key through prompts, files, outputs, logs, summaries, fixtures, diagnostics, or unrelated child processes.

Agent configuration lives in `.github/pr-automation/agents` on the base branch.
Configuration fixes model selection, prompts, schemas, methodologies, filesystem capabilities, and execution limits.
Models cannot alter these values or the OpenRouter endpoint.

## Label setup

Run **Bootstrap pull request automation labels** once before enabling the workflow.
The bootstrap workflow creates missing labels and synchronizes descriptions and colors from `.github/pr-automation/labels.json`.
It never deletes repository labels.
