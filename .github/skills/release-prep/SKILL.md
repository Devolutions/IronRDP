---
name: release-prep
description: Review and correct an IronRDP crate release PR before publishing. Use when auditing version bumps, public-dependency propagation, or generated per-crate changelogs in a prepare-for-publishing PR on the `release/crates` branch.
---

`cargo xtask release prepare` writes the release PR on `release/crates`, and the `Release crates` workflow regenerates it daily.
Apply fixes as commits on top of the generated one; the daily regeneration leaves the branch alone while it carries them, and only a dispatch with `force` discards them.
Source, README, MSRV, toolchain, and CI changes belong on the repository's default branch first; dispatch the workflow with `force` to regenerate the release PR with them.
Resolve the PR's actual base branch rather than assuming `main` or `master`.
To preview a release locally, run `cargo xtask release prepare --no-semver-checks`, which plans the same crates in a fraction of the time but cannot raise a version for an API break; the workflow always runs the checks.

A crate is released when, since its last `<name>-v<version>` tag, a commit touching its directory has type `feat`, `docs`, `fix`, `build` or `perf` or is marked breaking, or a workspace value it inherits outside dev-dependencies changed.
Other commit types, such as `chore`, `style`, `refactor`, `test` and `ci`, do not release a crate on their own, since they do not change what its users get.
The PR description lists each release with its reasons, the cargo-semver-checks results, and the crates held back from publishing.
Confirm by hand each version under "Not semver-checked", since cargo-semver-checks could not rule out a breaking change there.
A crate missing from crates.io is held with its dependants, because trusted publishing cannot create a crate; publish it manually once, then push its `<name>-v<version>` tag at the published commit so later releases start from it.
A version prepared earlier but never published, such as one bumped while the crate was held, is released again from its last tag, and its changelog section is regenerated with every change since that tag.
Use `public-dependency` to identify `# public` edges, then compare each proposed bump with the crate's own changes and the PR's release table.
A breaking change in a public dependency requires a breaking release of its consumer: minor before 1.0, major after 1.0.
A patch dependency release needs no consumer bump when the existing requirement already accepts it.
An internal dependency's breaking release needs only a patch consumer release when the consumer's public API is unchanged.
Correct crate versions, consumer requirements, changelog version headings, and compare URLs together.

For each new changelog entry, inspect the originating commit's diff for that crate.
Describe that crate's user-visible change; use a short dependency-update note when it only adapts to another crate.
Do not copy an upstream feature or breaking-change description into a mechanically updated consumer.
Apply `[**breaking**]` according to the consumer's public API and public-dependency rule.

Collapse changes that cancel or refine one unreleased behavior: remove full revert pairs, describe a feature as it ships, and fold its unreleased bug fixes and mechanical follow-ups into that entry.
Preserve relevant PR and commit links when combining entries.

Preserve `cliff.toml`'s generated format: section order and `<!-- N -->` prefixes, version headings, blank lines, two-space body indentation, `[**breaking**]`, and link destinations.
Move a rewritten entry to its correct existing category when necessary.
The `[#1234](...)` and `[abcdef0123](...)` forms are inline links; preserve them as generated.

Limit release-branch edits to `crates/*/CHANGELOG.md`, crate versions and dependent requirements in `Cargo.toml`, and the generated `Cargo.lock`.
After manifest changes, run `cargo check --workspace` without `--locked` to regenerate the lockfile, and `cargo xtask release check-public-deps` to confirm the public-dependency rule still holds.
Commit the resulting release changes before running `cargo xtask check locks -v`, which checks for uncommitted lockfiles.
Use `commit-and-pr-conventions` for authorized commits and pushes, and report dropped entries and changed bump decisions for review.
