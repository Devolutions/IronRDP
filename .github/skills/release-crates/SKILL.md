---
name: release-crates
description: Cut an IronRDP crate release, from version bumps and changelogs on a release branch to publishing on crates.io. Use when asked to release, publish or bump IronRDP crates, or to review or fix a crate release PR.
---

A release is prepared on its own branch from a fixed master commit, reviewed as a PR, published from that branch, and merged last.
Commits landing on master meanwhile belong to the next release, so the release never has to be redone while it is reviewed.

## Prepare

Start from a clean tree and cut the branch from the current master:

```shell
git fetch origin
git switch --create release/crates-<YYYY-MM-DD> origin/master
cargo xtask release install
cargo xtask release prepare --pr-body target/release-pr.md
```

`prepare` releases every crate changed since its last `<name>-v<version>` tag, or whose inherited workspace values changed, with a patch release.
A `chore(release): prepare for publishing` commit does not count as a change: tags point at the release branch, which lands on `master` as that squashed commit.
Nor does a commit that leaves the crate's code and manifest values as they were: one counts only if it changes a file in the crate's directory other than `Cargo.toml` and `CHANGELOG.md`, or a value in `Cargo.toml`, so a comment such as a `# public` marker, a formatting change or a changelog written after a hand publish does not.
Since every file in the crate's directory counts as packaged, `prepare` refuses a crate that sets `include` or `exclude`.
To release a crate that has no such change, set its new version in its `Cargo.toml` before running `prepare`, which then releases it as a version prepared earlier.
cargo-semver-checks raises a release that breaks the API, dependants whose requirement no longer accepts a new version follow, and a crate whose `# public` dependency takes a breaking release takes one too.
It writes the versions, requirements and lockfiles, and each changelog's new section, which git-cliff drafts from the crate's commits by `cliff.toml`, followed by its dependency updates; `target/release-pr.md` explains every release.
In a released crate's manifest, every requirement on a workspace crate names a full version, such as `"0.10"` becoming `"0.10.1"`, since the crate may use what only that version has: the new version of a crate released with it, or the latest release of a crate left out, which is the code it was built against.
In a crate left out of the release, a short requirement that still accepts the new version stays as it is.
`cargo xtask release prepare --no-semver-checks` previews the plan in a fraction of the time, but only the full run raises versions for API breaks.

Read the PR description before going on:

- In the drafted changelogs, look for a breaking change cargo-semver-checks cannot see, such as an entry git-cliff marks `[**breaking**]` from a `!` commit or a `BREAKING CHANGE` footer, or a behavior change; discard the changes with `git checkout -- .` and run `prepare` again with `--breaking <crate>` for each crate it breaks.
- Confirm by hand each version under "Not semver-checked", since nothing ruled out a breaking change there.
- A crate under "Held back" is not released: one missing from crates.io needs its first publish, as the publish-new-crate skill describes, and its dependants wait for it.

## Review the changelogs

git-cliff drafts each entry from a commit subject, so edit the drafted sections into what the crate's users need to know.
Move each entry left under `<!-- 99 -->Please Sort` into its group, or drop it when it has no effect on the crate's users.
Entries a changelog held under `Unreleased` now close its new section: sort them into its groups too.

For each entry, inspect the originating commit's diff for that crate.
Describe that crate's user-visible change; use a short dependency-update note when it only adapts to another crate.
Do not copy an upstream feature or breaking-change description into a mechanically updated consumer.
Apply `[**breaking**]` according to the consumer's public API and the public-dependency rule.
Collapse changes that cancel or refine one unreleased behavior: remove full revert pairs, describe a feature as it ships, and fold its unreleased bug fixes and mechanical follow-ups into that entry.
Preserve relevant PR and commit links when combining entries.

Preserve `cliff.toml`'s generated format: section order and `<!-- N -->` prefixes, version headings, blank lines, two-space body indentation, `[**breaking**]`, and link destinations.
Move a rewritten entry to its correct existing category when necessary.

Use `public-dependency` to identify `# public` edges when checking a bump.
A breaking change in a public dependency requires a breaking release of its consumer: minor before 1.0, major after 1.0.
A patch dependency release needs no consumer bump when the existing requirement already accepts it.
An internal dependency's breaking release needs only a patch consumer release when the consumer's public API is unchanged.
After changing a version by hand, correct the consumer requirements, to the full new version in released consumers, and the changelog header's version and compare link with it, run `cargo check --workspace` without `--locked` to update the lockfile, and `cargo xtask release check-public-deps` to confirm the public-dependency rule.

## Open the PR

Commit everything as `chore(release): prepare for publishing`, push the branch, and open the PR with the prepared description:

```shell
gh pr create --base master --title "chore(release): prepare for publishing" --body-file target/release-pr.md
```

Review fixes to versions, requirements, lockfiles and changelogs go on the branch as commits.
Never merge master into the branch and never push code changes to it: publishing refuses a branch that does, since that code was neither semver-checked nor described.
A fix to the code lands on master first, and the release is prepared again on a new branch.

## Publish

Once the PR is approved, publish from the branch and approve the `cratesio-publish` deployment when GitHub asks:

```shell
gh workflow run release-crates.yml --ref release/crates-<YYYY-MM-DD>
```

The workflow publishes the crates in dependency order, tags each version as `<name>-v<version>` at the branch head, and creates the GitHub Releases of the crates whose `[package.metadata.release]` sets `github-release = true`, which build their binaries.
Each step is done only when missing, so a failed run can be re-run.
`cargo xtask release publish --dry-run` packages the crates locally to catch a packaging error first.

Merge the PR after publishing.
The published crates no longer depend on the branch, so resolving a conflict with master at this point, even by merging master in, changes nothing that was released.
