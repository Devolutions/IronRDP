---
name: publish-new-crate
description: Publish an IronRDP crate to crates.io for the first time and set it up for the automated releases. Use when a release holds a crate back as not on crates.io, or when asked to publish a new crate.
---

crates.io trusted publishing cannot create a crate, so a new crate's first version is published by hand from a maintainer's machine.
The automated releases take it over once it is on crates.io, tagged, and trusts the release workflow.

## Before publishing

Publish its workspace dependencies first, in dependency order: crates.io refuses a crate whose dependencies it does not hold.
Land the crate's publishing changes on master through a normal PR:

- Set its first version, such as `version = "0.1.0"`, and remove `publish = false` from its manifest.
- Keep the `description`, `readme` and workspace-inherited `license` and `repository` that crates.io shows.
- Add the `[package.metadata.release]` settings it needs: `publish-features` for the features to publish with, `no-verify = true` when its build needs system libraries the release runner lacks, `github-release = true` for a crate whose binaries release-binaries.yml builds.
- Add a `CHANGELOG.md` with the header of `cliff.toml` and a section for the first version, such as `## [[0.1.0](https://github.com/Devolutions/IronRDP/releases/tag/<crate>-v0.1.0)] - <YYYY-MM-DD>` with an `Initial release` entry.

## Publish

Publish from that commit on master, in a clean checkout, so that the package records the exact commit it comes from:

```shell
git fetch origin
git switch --detach origin/master
git status --porcelain
```

Stop if `git status --porcelain` prints anything.
Never pass `--allow-dirty`: the package would then carry no record of its commit, or carry changes that are not in the repository.

Log in to crates.io with `cargo login`, using a token of your own that may publish new crates; the token never goes to an assistant or into a file of the repository.
Pass `--features` with the crate's `publish-features`, if any, to both commands:

```shell
cargo publish --dry-run --package <crate>
cargo publish --package <crate>
```

Tag the published commit, which the next release starts from:

```shell
git tag <crate>-v<version>
git push origin refs/tags/<crate>-v<version>
```

## Hand it to the release workflow

Add the owners every IronRDP crate has:

```shell
cargo owner --add devolutionsinfra <crate>
cargo owner --add github:devolutions:crates-io <crate>
```

On the crate's crates.io settings page, add a trusted publisher for GitHub with the owner `Devolutions`, the repository `IronRDP`, the workflow `release-crates.yml` and the environment `cratesio-publish`.
The next `cargo xtask release prepare` no longer holds the crate, nor its dependants waiting for it.
