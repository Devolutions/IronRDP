# Optional checks

[The catalog](optional-checks.json) lists checks a model may recommend for a pull request.
Use the catalog from a trusted revision.
In shadow mode, record the catalog version and recommended check IDs for each eligible PR head SHA, including an empty list when no checks are recommended.
Record service errors and invalid responses separately from valid empty selections.
To measure missed failures, compare independent results across all eligible heads, including checks the model did not recommend.
Treat failed attempts as unknown selections.
Never execute recommendations, acquire captures, change guaranteed runs or gate a merge on the selection.
Keep IDs stable across test moves, assign a new ID for a different scenario and increment the catalog version when entries change.

## Validate locally

Run the offline tests from the repository root with Node.js.

```sh
node --test .github/pr-automation/optional-checks.test.js .github/pr-automation/shadow.test.js
```

They check catalog entries against Rust sources and exercise the collector and report with mock responses.
To verify that Cargo actually exposes a selector on its platform, substitute its fields below and check that exactly one test is listed.

```text
cargo test --locked -p <package> --test <target> -- --ignored --exact <case> --list
```

Only remove `--list` for a manual run after meeting the entry's prerequisites.
Some tests return early and appear to pass without their opt-in flags.
Use disposable credentials on an isolated client because the Agent tests pass passwords on the command line.
Run clipboard tests one at a time because they overwrite the session clipboard.

## External corpus

The null selector marks an unprovisioned correctness check.
Fetching or listing the [pinned captures](../../crates/ironrdp-bench/corpus.toml) alone cannot establish correctness.
Match independent results by check ID, tested revision and corpus version.
Treat missing results as unknown and report acquisition failures, including checksum mismatches, separately.
Count a correctness failure only when validation finds a discrepancy after successful acquisition.
Follow the [regression guidance](../../ARCHITECTURE.md#testing) to retain a small, offline reproducer where feasible.

## Shadow evaluation

[Optional check recommendations](../workflows/optional-checks.yml) observes public, same-repository human PRs to `master` on open, reopen, head update and ready for review.
It skips drafts, bots and forks, so results describe only this cohort.
Keep the workflow out of required checks.
It checks out only the trusted default branch and has read-only contents access.

One request to OpenRouter uses the [classifier model](agents/classifier.json) and `OPENROUTER_API_KEY` from `llm-providers`.
The untrusted input contains up to 200 characters of the public title and the first 60 files from the event's exact base-to-head comparison.
It includes paths, status, line counts and up to three Rust function names per file from available hunk headers.
Paths and names are limited to 180 and 80 characters respectively.
`truncated` flags local cuts, but GitHub can omit patches and function names can be absent.
The workflow sends no PR body or patch text.
It retains no raw evidence, prompt, provider error or free-form model text.

Each `shadow.json` records the attempt, eligible checks, manifest digest, model and prompt identity, timing, usage and OpenRouter cost in credits when reported.
A valid decision contains unique catalog IDs, a reason (`direct`, `dependency` or `coverage`) and a model estimate of additional runner minutes on a prepared runner.
These estimates exclude shared builds and have no measured baseline yet.
`empty` is a valid decision.
`input-unavailable` means no inference request, while `service-error` and `invalid-output` may incur cost.

## Export history

Export before the 90-day retention window expires.
From a checkout with Bash, GitHub CLI and jq, choose a UTC creation range with fewer than 1,000 runs and a fresh output directory.
Repeat for adjacent windows and keep the original exports.

```bash
from=2026-12-01
to=2026-12-07
mkdir history
gh api --paginate "repos/{owner}/{repo}/actions/workflows/optional-checks.yml/runs?event=pull_request_target&per_page=100&created=$from..$to" \
  --jq '.workflow_runs[] | [.id,.run_attempt,.conclusion] | @tsv' > runs.tsv
while read -r run attempts conclusion; do
  for ((i=1; i<=attempts; i++)); do
    name="optional-checks-$run-$i"
    gh run download "$run" -n "$name" -D "history/$name" || echo "$name $conclusion" >> gaps.txt
  done
done < runs.tsv
find history -name shadow.json -exec jq -r .pr {} + | sort -nu |
  while read -r pr; do
    gh api "repos/{owner}/{repo}/pulls/$pr" \
      --jq 'select(.merged) | {pr:.number,head:.head.sha,revision:.merge_commit_sha,mergedAt:.merged_at}'
  done | jq -s . > merges.json
```

Reconcile `runs.tsv` and `gaps.txt` against Actions job history, including skipped cohorts, cancellations, reruns, failed uploads and expired artifacts.
Retry failed downloads and merge lookups before analysis.
Report missing eligible attempts as unknowns outside the downloaded denominator and flag gaps in cost accounting.

## Compare independent results

Supply `results.json` as an array of independent observations, or `[]` until results exist.
Keep each rerun and supply all checks, including those never recommended.
For example, replace these illustrative values with the actual tested SHA, exact platform, build and fixture configuration, and catalog version.

```json
[{"revision":"<sha>","platform":"Linux","configuration":"default","catalogVersion":1,
  "id":"clipboard-x11","outcome":"failure","run":"401","attempt":1,"completedAt":"2026-12-08T09:05:00Z"}]
```

Use `pass` or `failure` only for verified product outcomes.
Otherwise use `infrastructure`, `flaky`, `skipped`, `acquisition-failure` or `unknown`.
For corpus results supply `corpusVersion` (SHA-256 of `crates/ironrdp-bench/corpus.toml` with LF line endings) and set `acquired` to true only after successful verification.
Keep acquisition failures even when a retry finds a discrepancy.

```sh
node .github/pr-automation/shadow-report.js history merges.json results.json Linux default > report.json
```

Run separately for each platform (`Linux`, `Windows` or `macOS`) and configuration.
The report counts inference credits across unique attempts, including reruns, so avoid summing credits across reports.
It scores the first captured attempt per PR head, excluding decisions completed at or after the known merge.
`selectionRate` is the fraction of valid decisions recommending at least one applicable check.
`estimatedMinutes` sums those recommendations.
The Agent checks apply across platforms and corpus validation remains unprovisioned.

Only results with a completion timestamp after prediction qualify.
The report prefers results for the exact head, falling back to results for its exact merge revision only when they also completed after the merge.
Inspect `source` to separate direct evidence from merge proxies.
Later scheduled revisions cannot establish attribution.
`matched` and `missed` estimate how often the selector would have included or omitted a failing check.
Missing evidence, conflicting passes and failures, and unknown decisions count toward `unknown`.
Stratify the per-check rows by model, prompt and catalog version before drawing conclusions about early detection.
