# IronRDP review benchmark corpus v1

The default scoring inventory applies [version 2 corrections and additions](../results/2026-12-17/inventory-v2.json) to the original evaluator cards.
The 16 cases retain original IronRDP pull request comparisons with a documented defect before its correction.
The production size quotas exercise different diff sizes while giving the evaluation more observations on smaller changes.

| Production size | Cases |
| --- | ---: |
| XS | 5 |
| S | 4 |
| M | 3 |
| L | 2 |
| XL | 1 |
| XXL | 1 |

The search covers the 180 days before 2026-12-17 00:00 UTC.
It collected 1,071 merged PR records using both directions of GitHub Search pagination.
The sources are in-PR corrections, original PRs referenced in first-parent corrections, and corroborated public regression reports.
The in-PR correction query excludes PRs whose commit history exceeded the 30-commit query limit.
The resulting 437 candidate snapshots and the cutoff-safe base rule are recorded with each candidate.
[Selection record](selection.json), [Candidate pool](pool.json)

Within each production size, sort the SHA-256 digests of UTF-8 compact JSON arrays of the algorithm name, seed, repository, numeric PR number and full buggy head SHA.
Sort ascending and break ties by ascending PR number.
Screen in this order until the quota is filled.
The selection record gives all 22 screened dispositions and the six exclusion reasons.
Other pool entries remain unverified leads.

Original file statistics come from the complete Git name-status and numstat of each comparison.
The two lists reconcile one-to-one and preserve both sides of each rename before the production size calculator sees them.
Candidate base provenance records the cutoff-safe first-parent fallback and the exception for PR #1198.

Fresh discovery compares timestamps as instants and yields [444 leads with the same 16 accepted cases](CHANGELOG.md#discovery-timestamps).
The discovery command accepts the saved GitHub GraphQL response pages and the corresponding first-parent log.
For the log, use git log --first-parent with the recorded date window and source commit and the format %x1e%H%x1f%cI%x1f%s%x1f%b.
Supply corroborated outside-window leads as a JSON array.
The Git source must already contain the original heads and recorded PR bases.

    node .github/pr-automation/benchmark-corpus-discover.js <git-source> <first-parent-log> <corroborated.json> <search-page.json>...

## Replay and verification

The manifest's prerequisite commit supplies the historical object base, and the checked Git bundle preserves every selected original head that it does not already contain.
Restoration works without the original PR refs.
From the repository root, verify the bundle, frozen source trees, exact merge bases, evidence hashes, screening order and size quotas.

    node .github/pr-automation/benchmark-corpus-prepare.js verify .

JSON hashes use the UTF-8 compact serialization from JSON.stringify, with object fields in file order.
Evidence hashes cover the exact bytes generated using the trusted diff-attributes policy and full object IDs in patch headers.
The runtime and pinned protocol source corpus are versioned separately from these cases.

Each PR title and description is a neutral reconstruction.
Replay lacks historical open-PR overlap candidates and semver checks.
The manifest records a source-inspection compatibility assessment for each case.
The local runner grants models access to the sanitized head tree and frozen evidence.
Keep Git objects, historical answers, evaluator cards, and screening records outside the model roots.
Source-inspection verification compares the original behavioral path with an independent expectation and the corrective change.
Historical tests referenced in the evaluator cards were inspected without execution.

This bug-enriched cohort measures known-defect recall and the precision of reported findings on the sampled cases.
Natural defect prevalence and clean-PR false alarm rates require other samples.
Revising a case or its known-defect inventory requires an explicit corpus version so earlier runs remain attributable to their original inputs.
