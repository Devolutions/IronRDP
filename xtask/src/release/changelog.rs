//! Per-crate changelog sections, rendered by git-cliff from `cliff.toml`.

use super::{Package, Version};
use crate::prelude::*;

/// The `cliff.toml` group that dependency updates go to.
const BUILD_GROUP: &str = "### <!-- 7 -->Build";

/// Renders the changelog section of a release of `package` from `last` to `next`, from the commits that touch the crate since `last`.
///
/// The `IRONRDP_RELEASE_LINK` environment variable gives the template the compare link, which git-cliff cannot derive:
/// release tags sit on release branches, outside the history of the default branch.
pub(super) fn render(sh: &Shell, package: &Package, last: Version, next: Version) -> anyhow::Result<String> {
    let name = &package.name;
    let include_path = format!("{}/**", package.dir().to_string_lossy().replace('\\', "/"));
    let tag_pattern = format!("^{name}-v");
    let range = format!("{}..HEAD", package.tag(last));
    let next_version = next.to_string();
    let link = format!(
        "https://github.com/Devolutions/IronRDP/compare/{}...{}",
        package.tag(last),
        package.tag(next)
    );

    let section = cmd!(
        sh,
        "git-cliff --config cliff.toml --include-path {include_path} --tag-pattern {tag_pattern} --tag {next_version} --strip all {range}"
    )
    .env("IRONRDP_RELEASE_LINK", link)
    .read()?;

    anyhow::ensure!(
        section.starts_with("## ["),
        "git-cliff rendered no release header for `{name}`"
    );

    Ok(section.trim_end().to_owned())
}

/// Appends entries to the Build group of a rendered section, adding the group in `cliff.toml` order when the section has none.
pub(super) fn add_build_entries(section: &str, entries: &[String]) -> String {
    if entries.is_empty() {
        return section.to_owned();
    }

    let items = entries
        .iter()
        .map(|entry| format!("- {entry}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut groups: Vec<String> = Vec::new();
    let mut header = String::new();

    for line in section.lines() {
        if line.starts_with("### ") {
            groups.push(String::new());
        }

        let target = groups.last_mut().unwrap_or(&mut header);
        target.push_str(line);
        target.push('\n');
    }

    if let Some(build) = groups.iter_mut().find(|group| group.starts_with(BUILD_GROUP)) {
        *build = format!("{}\n\n{items}\n", build.trim_end());
    } else {
        let position = groups
            .iter()
            .position(|group| group_order(BUILD_GROUP) < group_order(group))
            .unwrap_or(groups.len());
        groups.insert(position, format!("{BUILD_GROUP}\n\n{items}\n"));
    }

    let mut out = format!("{}\n\n", header.trim_end());

    for group in &groups {
        out.push_str(group.trim_end());
        out.push_str("\n\n");
    }

    out.trim_end().to_owned()
}

/// The `N` of a `### <!-- N -->Title` group header, which `cliff.toml` uses to order groups.
fn group_order(group: &str) -> u32 {
    group
        .strip_prefix("### <!-- ")
        .and_then(|rest| rest.split_once(' '))
        .and_then(|(order, _)| order.parse().ok())
        .unwrap_or(u32::MAX)
}

/// Inserts a release section above the previous releases of a changelog, or starts the changelog with `header`.
///
/// The new release takes the place of an `Unreleased` section: entries written there belong to it,
/// so they follow the drafted entries for the person preparing the release to sort into its groups.
pub(super) fn insert(changelog: Option<&str>, header: &str, section: &str) -> String {
    let Some(changelog) = changelog else {
        return format!("{}\n\n\n{section}\n", header.trim_end());
    };

    let mut lines: Vec<&str> = changelog.lines().collect();
    let mut section = section.trim_end().to_owned();

    if let Some(unreleased) = lines
        .iter()
        .position(|line| matches!(line.trim(), "## [Unreleased]" | "## Unreleased"))
    {
        let end = lines[unreleased + 1..]
            .iter()
            .position(|line| line.starts_with("## "))
            .map_or(lines.len(), |offset| unreleased + 1 + offset);
        let entries = lines[unreleased + 1..end].join("\n");

        if !entries.trim().is_empty() {
            section = format!("{section}\n\n{}", entries.trim());
        }
        lines.drain(unreleased..end);
    }

    let release_position = lines.iter().position(|line| line.starts_with("## ["));

    let (before, after) = lines.split_at(release_position.unwrap_or(lines.len()));
    let before = before.join("\n");
    let mut out = format!("{}\n\n\n{section}\n", before.trim_end());

    if !after.is_empty() {
        out.push_str("\n\n\n");
        out.push_str(&after.join("\n"));
        out.push('\n');
    }

    out
}

/// Removes the release section of `version` and everything up to the next release header.
pub(super) fn remove_section(changelog: &str, version: Version) -> String {
    let header = format!("## [[{version}]");
    let lines: Vec<&str> = changelog.lines().collect();

    let Some(start) = lines.iter().position(|line| line.starts_with(&header)) else {
        return changelog.to_owned();
    };

    let end = release_end(&lines, start);
    let mut out = [&lines[..start], &lines[end..]].concat().join("\n");
    out.push('\n');

    out
}

/// Returns the body of the release section of `version`, without its header line.
pub(super) fn section(changelog: &str, version: Version) -> Option<String> {
    let header = format!("## [[{version}]");
    let lines: Vec<&str> = changelog.lines().collect();
    let start = lines.iter().position(|line| line.starts_with(&header))?;
    let body = &lines[start + 1..release_end(&lines, start)];

    Some(body.join("\n").trim().to_owned())
}

/// The index of the line ending the release section whose header is at `start`: the next release header, or the end.
fn release_end(lines: &[&str], start: usize) -> usize {
    lines[start + 1..]
        .iter()
        .position(|line| line.starts_with("## ["))
        .map_or(lines.len(), |offset| start + 1 + offset)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn v(value: &str) -> Version {
        Version::parse(value).expect("valid version")
    }

    // oracle: reference crates/ironrdp-svc/CHANGELOG.md 0.9.0, where dependency updates follow the commit entries of the Build group
    #[test]
    fn dependency_update_joins_the_existing_build_group() {
        let section = "## [[0.9.0](link)] - 2026-10-23\n\n### <!-- 7 -->Build\n\n- Bump the MSRV ([#1](link))";

        assert_eq!(
            add_build_entries(
                section,
                &["[**breaking**] Update `ironrdp-pdu` public dependency to 0.10".to_owned()]
            ),
            "## [[0.9.0](link)] - 2026-10-23\n\n### <!-- 7 -->Build\n\n- Bump the MSRV ([#1](link))\n\n- [**breaking**] Update `ironrdp-pdu` public dependency to 0.10"
        );
    }

    // oracle: spec cliff.toml, whose `<!-- N -->` prefixes order the groups
    #[test]
    fn build_group_is_added_in_group_order() {
        let section = "## [[0.9.0](link)] - 2026-10-23\n\n### <!-- 4 -->Bug Fixes\n\n- Fix A\n\n### <!-- 99 -->Please Sort\n\n- B";

        assert_eq!(
            add_build_entries(section, &["Update `ironrdp-core` dependency to 0.3".to_owned()]),
            "## [[0.9.0](link)] - 2026-10-23\n\n### <!-- 4 -->Bug Fixes\n\n- Fix A\n\n### <!-- 7 -->Build\n\n- Update `ironrdp-core` dependency to 0.3\n\n### <!-- 99 -->Please Sort\n\n- B"
        );
    }

    // oracle: reference crates/ironrdp-svc/CHANGELOG.md 0.10.0, a release whose only entry is a dependency update
    #[test]
    fn release_without_commits_gets_a_build_group() {
        assert_eq!(
            add_build_entries(
                "## [[0.10.0](link)] - 2026-10-27",
                &["Update `x` dependency to 0.2".to_owned()]
            ),
            "## [[0.10.0](link)] - 2026-10-27\n\n### <!-- 7 -->Build\n\n- Update `x` dependency to 0.2"
        );
    }

    // oracle: reference crates/ironrdp-svc/CHANGELOG.md, with two blank lines after the header and three between releases
    #[test]
    fn release_goes_above_the_previous_one() {
        let changelog = "# Changelog\n\nIntro.\n\n\n## [[0.9.0](a)] - 2026-10-23\n\n- Old\n";

        assert_eq!(
            insert(Some(changelog), "", "## [[0.10.0](b)] - 2026-10-27\n\n- New"),
            "# Changelog\n\nIntro.\n\n\n## [[0.10.0](b)] - 2026-10-27\n\n- New\n\n\n\n## [[0.9.0](a)] - 2026-10-23\n\n- Old\n"
        );
    }

    // oracle: reference crates/ironrdp-mstsgu/CHANGELOG.md, whose empty `## Unreleased` heading has no brackets
    #[test]
    fn unbracketed_unreleased_section_is_replaced() {
        let changelog = "# Changelog\n\n## Unreleased\n\n## [[0.1.0](a)] - 2026-10-27\n\n- Old\n";

        assert_eq!(
            insert(Some(changelog), "", "## [[0.2.0](b)] - 2026-12-10\n\n- New"),
            "# Changelog\n\n\n## [[0.2.0](b)] - 2026-12-10\n\n- New\n\n\n\n## [[0.1.0](a)] - 2026-10-27\n\n- Old\n"
        );
    }

    // oracle: reference crates/ironrdp-rdpewa-native/CHANGELOG.md, whose `## [Unreleased]` section holds hand-written
    // entries; the release they describe is the one being prepared, so they must not stay under a heading below it
    #[test]
    fn unreleased_entries_move_into_the_new_release() {
        let changelog = "# Changelog\n\n## [Unreleased]\n\n### Added\n\n- Initial backend.\n\n## [[0.2.0](a)] - 2026-10-27\n\n- Old\n";

        let updated = insert(Some(changelog), "", "## [[0.3.0](b)] - 2026-12-10\n\n- New");

        assert_eq!(
            updated,
            "# Changelog\n\n\n## [[0.3.0](b)] - 2026-12-10\n\n- New\n\n### Added\n\n- Initial backend.\n\n\n\n## [[0.2.0](a)] - 2026-10-27\n\n- Old\n"
        );
        assert_eq!(
            section(&updated, v("0.3.0")).as_deref(),
            Some("- New\n\n### Added\n\n- Initial backend.")
        );
    }

    // oracle: reference crates/ironrdp-rail/CHANGELOG.md, whose empty Unreleased section sits above its releases
    #[test]
    fn empty_unreleased_section_is_replaced() {
        let changelog = "# Changelog\n\n\n## [Unreleased]\n\n## [[0.3.0](a)] - 2026-10-27\n\n- Old\n";

        assert_eq!(
            insert(Some(changelog), "", "## [[0.4.0](b)] - 2026-12-10\n\n- New"),
            "# Changelog\n\n\n## [[0.4.0](b)] - 2026-12-10\n\n- New\n\n\n\n## [[0.3.0](a)] - 2026-10-27\n\n- Old\n"
        );
    }

    // oracle: mutant leaving a crate without a changelog file without its first release
    #[test]
    fn missing_changelog_starts_with_the_header() {
        assert_eq!(
            insert(None, "# Changelog\n\nIntro.\n", "## [[0.3.0](a)] - 2026-12-10\n\n- New"),
            "# Changelog\n\nIntro.\n\n\n## [[0.3.0](a)] - 2026-12-10\n\n- New\n"
        );
    }

    // oracle: property round-trip of `insert` and `section`, including next to a version whose header prefixes the other
    #[rstest]
    #[case::new_changelog(None, "0.1.1")]
    #[case::above_a_release_it_prefixes(Some("# Changelog\n\n\n## [[0.1.10](a)] - 2026-10-23\n\n- Old\n"), "0.1.1")]
    #[case::above_a_release_prefixing_it(Some("# Changelog\n\n\n## [[0.1.1](a)] - 2026-10-23\n\n- Old\n"), "0.1.10")]
    #[case::replacing_unreleased(
        Some("# Changelog\n\n\n## [Unreleased]\n\n## [[0.3.0](a)] - 2026-10-27\n\n- Old\n"),
        "0.4.0"
    )]
    fn inserted_section_reads_back(#[case] changelog: Option<&str>, #[case] version: &str) {
        let body = "### <!-- 7 -->Build\n\n- Update `x` dependency to 0.2";
        let release = format!("## [[{version}](b)] - 2026-12-10\n\n{body}");

        let changelog = insert(changelog, "# Changelog\n", &release);

        assert_eq!(section(&changelog, v(version)).as_deref(), Some(body));
    }

    // oracle: reference crates/ironrdp-server/CHANGELOG.md, whose 0.14.0 section was prepared while the crate was held and never published
    #[test]
    fn unpublished_section_is_replaced_by_the_new_release() {
        let changelog = "# Changelog\n\n\n## [[0.14.0](b)] - 2026-10-27\n\n- Prepared\n\n\n\n## [[0.13.0](a)] - 2026-07-10\n\n- Old\n";

        let changelog = insert(
            Some(&remove_section(changelog, v("0.14.0"))),
            "",
            "## [[0.15.0](c)] - 2026-12-10\n\n- Prepared\n- New",
        );

        assert_eq!(
            changelog,
            "# Changelog\n\n\n## [[0.15.0](c)] - 2026-12-10\n\n- Prepared\n- New\n\n\n\n## [[0.13.0](a)] - 2026-07-10\n\n- Old\n"
        );
    }

    // oracle: reference crates/ironrdp-svc/CHANGELOG.md, whose sections end where the next release header starts
    #[test]
    fn section_body_ends_at_the_next_release() {
        let changelog = "# Changelog\n\n## [[0.10.0](b)] - 2026-10-27\n\n### Build\n\n- New\n\n\n\n## [[0.9.0](a)] - 2026-10-23\n\n- Old\n";

        assert_eq!(section(changelog, v("0.10.0")).as_deref(), Some("### Build\n\n- New"));
        assert_eq!(section(changelog, v("0.11.0")), None);
    }
}
