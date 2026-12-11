//! Per-crate changelog sections, in the format `cliff.toml` defines.

use super::{Package, Version};

/// The `cliff.toml` group that dependency updates go to.
const BUILD_GROUP: &str = "### <!-- 7 -->Build";

/// The header of the changelog section of a release of `package` from `last` to `next`, linking to the changes between their tags.
pub(super) fn header(package: &Package, last: Version, next: Version, date: &str) -> String {
    format!(
        "## [[{next}](https://github.com/Devolutions/IronRDP/compare/{}...{})] - {date}",
        package.tag(last),
        package.tag(next)
    )
}

/// Today's date in UTC as `YYYY-MM-DD`.
pub(super) fn today() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());

    civil_date(seconds / 86_400)
}

/// The `YYYY-MM-DD` date of a day counted from 1970-01-01, by the proleptic Gregorian calendar.
///
/// Follows `civil_from_days` from [chrono-Compatible Low-Level Date Algorithms].
///
/// [chrono-Compatible Low-Level Date Algorithms]: https://howardhinnant.github.io/date_algorithms.html#civil_from_days
fn civil_date(days: u64) -> String {
    let days = days + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}")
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
/// An empty `## [Unreleased]` section is dropped, since the new release takes its place.
pub(super) fn insert(changelog: Option<&str>, header: &str, section: &str) -> String {
    let Some(changelog) = changelog else {
        return format!("{}\n\n\n{section}\n", header.trim_end());
    };

    let mut lines: Vec<&str> = changelog.lines().collect();

    if let Some(unreleased) = lines.iter().position(|line| line.trim() == "## [Unreleased]") {
        let end = lines[unreleased + 1..]
            .iter()
            .position(|line| line.starts_with("## "))
            .map_or(lines.len(), |offset| unreleased + 1 + offset);

        if lines[unreleased + 1..end].iter().all(|line| line.trim().is_empty()) {
            lines.drain(unreleased..end);
        }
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

    // oracle: reference `date -u -d @<seconds>` for the epoch, a leap day, and the day after the end of a leap year
    #[rstest]
    #[case::epoch(0, "1970-01-01")]
    #[case::leap_day(19_782, "2024-02-29")]
    #[case::after_leap_year(20_089, "2025-01-01")]
    #[case::century_not_leap(47_541, "2100-03-01")]
    fn days_since_epoch_are_dated(#[case] days: u64, #[case] expected: &str) {
        assert_eq!(civil_date(days), expected);
    }

    // oracle: reference crates/ironrdp-svc/CHANGELOG.md, whose release headers link the compare view between release tags
    #[test]
    fn header_links_the_changes_between_the_release_tags() {
        let package = Package {
            name: "ironrdp-svc".to_owned(),
            version: v("0.10.0"),
            manifest_path: "crates/ironrdp-svc/Cargo.toml".into(),
            publish: true,
            deps: Vec::new(),
            settings: super::super::Settings::default(),
        };

        assert_eq!(
            header(&package, v("0.9.0"), v("0.10.0"), "2026-10-27"),
            "## [[0.10.0](https://github.com/Devolutions/IronRDP/compare/ironrdp-svc-v0.9.0...ironrdp-svc-v0.10.0)] - 2026-10-27"
        );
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
