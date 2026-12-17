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

Run the offline test from the repository root with Node.js.

```sh
node --test .github/pr-automation/optional-checks.test.js
```

It checks the catalog shape, IDs and ignored function names in the Rust sources.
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
