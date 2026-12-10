//! Reads [Conventional Commits] to decide whether a crate needs a release and how far its version moves.
//!
//! [Conventional Commits]: https://www.conventionalcommits.org/en/v1.0.0/

use std::path::Path;

use crate::prelude::*;

/// The version change a commit calls for, ordered from the smallest to the largest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Change {
    Patch,
    Feature,
    Breaking,
}

/// Commit types whose changes reach a crate's users, so that each calls for a release of the crates it touches.
const RELEASE_TYPES: &[&str] = &["feat", "docs", "fix", "build", "perf"];

#[derive(Debug)]
pub(super) struct Commit {
    pub(super) subject: String,
    pub(super) body: String,
}

impl Commit {
    /// The type of a conventional subject, such as `feat` in `feat(pdu)!: add X`, lowercased.
    fn kind(&self) -> Option<String> {
        let header = self.header()?;
        let kind = header.split('(').next()?.trim_end_matches('!');

        (!kind.is_empty() && kind.chars().all(|ch| ch.is_ascii_alphabetic())).then(|| kind.to_ascii_lowercase())
    }

    /// The part of the subject before the description, such as `feat(pdu)!` in `feat(pdu)!: add X`.
    fn header(&self) -> Option<&str> {
        self.subject.split_once(':').map(|(header, _)| header.trim())
    }

    /// Whether the commit is marked breaking, by `!` before the colon or a `BREAKING CHANGE` footer.
    pub(super) fn is_breaking(&self) -> bool {
        let marked = self.kind().is_some() && self.header().is_some_and(|header| header.ends_with('!'));
        let footer = self
            .body
            .lines()
            .any(|line| line.starts_with("BREAKING CHANGE:") || line.starts_with("BREAKING-CHANGE:"));

        marked || footer
    }

    /// Whether the commit calls for a release of the crates it touches.
    pub(super) fn triggers_release(&self) -> bool {
        self.is_breaking() || self.kind().is_some_and(|kind| RELEASE_TYPES.contains(&kind.as_str()))
    }

    pub(super) fn change(&self) -> Change {
        if self.is_breaking() {
            Change::Breaking
        } else if self.kind().as_deref() == Some("feat") {
            Change::Feature
        } else {
            Change::Patch
        }
    }
}

/// Returns the commits in `range` that touch `dir`, newest first.
pub(super) fn log(sh: &Shell, range: &str, dir: &Path) -> anyhow::Result<Vec<Commit>> {
    let dir = dir.to_string_lossy().replace('\\', "/");
    let output = cmd!(sh, "git log --format=%s%x1f%b%x1e {range} -- {dir}").read()?;

    Ok(parse_log(&output))
}

/// Parses `git log --format=%s%x1f%b%x1e` output.
fn parse_log(output: &str) -> Vec<Commit> {
    output
        .split('\x1e')
        .filter_map(|record| {
            let (subject, body) = record.trim_start_matches(['\n', '\r']).split_once('\x1f')?;

            Some(Commit {
                subject: subject.to_owned(),
                body: body.trim().to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn commit(subject: &str, body: &str) -> Commit {
        Commit {
            subject: subject.to_owned(),
            body: body.to_owned(),
        }
    }

    // oracle: reference `release_commits = "^(feat|docs|fix|build|perf)"` in release-plz.toml at 40bc310e1, the release rule this tool keeps
    #[rstest]
    #[case::feature("feat(pdu): add X", true)]
    #[case::fix("fix: reject Y", true)]
    #[case::docs("docs(svc): explain Z", true)]
    #[case::build("build(deps): bump W", true)]
    #[case::performance("perf: avoid a copy", true)]
    #[case::chore("chore(release): prepare for publishing", false)]
    #[case::refactor("refactor: split module", false)]
    #[case::test("test: cover V", false)]
    #[case::ci("ci: cache tools", false)]
    #[case::not_conventional("Merge branch 'master'", false)]
    fn release_types(#[case] subject: &str, #[case] triggers: bool) {
        assert_eq!(commit(subject, "").triggers_release(), triggers);
    }

    // oracle: spec Conventional Commits 1.0.0 §Specification items 13 and 16, where `!` before the colon marks a breaking change of any type
    #[test]
    fn breaking_marker_releases_a_type_that_would_not() {
        let commit = commit("refactor(pdu)!: rename X", "");

        assert!(commit.triggers_release());
        assert_eq!(commit.change(), Change::Breaking);
    }

    // oracle: spec Conventional Commits 1.0.0 §Specification items 12 and 16, the `BREAKING CHANGE` and `BREAKING-CHANGE` footers
    #[rstest]
    #[case::space("BREAKING CHANGE: X is gone")]
    #[case::hyphen("BREAKING-CHANGE: X is gone")]
    fn breaking_footer(#[case] footer: &str) {
        let commit = commit("fix: reject Y", &format!("Explain.\n\n{footer}"));

        assert_eq!(commit.change(), Change::Breaking);
    }

    // oracle: mutant treating any `!` in the subject, such as one in the description, as a breaking marker
    #[test]
    fn exclamation_mark_in_the_description_is_not_breaking() {
        assert_eq!(commit("fix: stop panicking!", "").change(), Change::Patch);
    }

    // oracle: spec Conventional Commits 1.0.0 §Specification item 2, where `feat` is a feature
    #[test]
    fn feature_change() {
        assert_eq!(commit("feat(svc): add X", "").change(), Change::Feature);
    }

    // oracle: spec git-log(1) PRETTY FORMATS, `%x1f` and `%x1e` emitted after the subject and the body
    #[test]
    fn log_records_split_into_subject_and_body() {
        let output = "feat: a\x1fbody line\n\x1e\nfix: b\x1f\x1e\n";

        let commits = parse_log(output);

        assert_eq!(commits.len(), 2);
        assert_eq!(
            (commits[0].subject.as_str(), commits[0].body.as_str()),
            ("feat: a", "body line")
        );
        assert_eq!((commits[1].subject.as_str(), commits[1].body.as_str()), ("fix: b", ""));
    }
}
