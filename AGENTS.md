Start a work session with `/contribute`, which picks the delivery flow by scale and the skills each step needs.

## Intent files

`INTENT*.md` and `*.intent*.md` files contain human-owned intent for the software.
Read all applicable intent files before modifying code.
Write to an intent file only text the human approved verbatim, including where it goes; when asked to apply approved text, apply it exactly, since the approval is the authorization.
Any other change, including rewording, tidying, adding, removing or moving a sentence or anchor, needs the human's explicit approval of the exact result first.
If a requested change conflicts with intent, stop and surface the conflict for human resolution; never edit intent to fit the code.

## Writing for the repository

Committed text (code, comments, docs, commit messages) and PR titles and descriptions never refer to work stages, decision identifiers, agent roles, sessions or planning documents.
State rationale, not history.

## Generated changelogs

Crate changelogs (`crates/*/CHANGELOG.md`) are written only in release PRs, following the release-crates skill; do not edit them during feature or fix work.

## Rust

`cargo xtask ci -v` runs the CI checks locally.
Think before silencing a lint, then use `#[expect(clippy::<lint>, reason = "...")]` so the suppression explains itself and expires when it stops being needed.
Write Rust with the `rust-style` skill and tests with the `test-writer` skill.
Put portable Sans-I/O tests in [Core](crates/ironrdp-testsuite-core/AGENTS.md) and tests that need I/O, native backends or other Extra dependencies in [Extra](crates/ironrdp-testsuite-extra/AGENTS.md).
Any separate harness, including inline unit tests, needs a [justified exception](ARCHITECTURE.md#when-a-separate-harness-is-justified).
Preserve the core-tier invariants listed in `ARCHITECTURE.md`; no tool checks them.

## Untested-property comments

When code must keep a property that no test checks, mark it with an `UNTESTED:` comment at that code, because passing tests prove nothing about it.
The comment states the property, why it matters, and what to check when changing the code.
List `UNTESTED:` properties in a PR comment as well, not in the PR description, because the description becomes the squash commit body.

## Protocol specifications

Use the `windows-protocols` skill for Microsoft Open Specifications (`MS-RDP*` and related documents).
