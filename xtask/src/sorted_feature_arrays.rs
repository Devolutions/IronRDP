use crate::prelude::*;

/// Checks every array of [`ARRAYS`].
pub fn check(sh: &Shell) -> anyhow::Result<()> {
    for (path, key) in ARRAYS {
        let manifest = sh.read_file(path)?;
        check_sorted_array(&manifest, key).with_context(|| format!("{path}: `{key}`"))?;
    }

    Ok(())
}

/// Feature arrays that many pull requests extend.
///
/// Each keeps one entry per line in sorted order, so that two pull requests adding different features change
/// different lines instead of both appending after the same last entry.
const ARRAYS: &[(&str, &str)] = &[
    ("crates/ironrdp-client/Cargo.toml", "all = "),
    ("crates/ironrdp-testsuite-extra/Cargo.toml", "ironrdp-client = "),
];

/// Checks that the array opened by the first line starting with `key` has one quoted entry per line, in sorted order.
fn check_sorted_array(manifest: &str, key: &str) -> anyhow::Result<()> {
    let mut lines = manifest.lines().skip_while(|line| !line.starts_with(key));
    let opening = lines.next().context("key not found at the start of a line")?;

    if !opening.ends_with('[') {
        anyhow::bail!("expected the line to end with `[` and the entries to follow, found `{opening}`");
    }

    let mut previous: Option<&str> = None;

    for line in lines.map(str::trim) {
        if line.starts_with(']') {
            return Ok(());
        }

        let entry = line
            .strip_prefix('"')
            .and_then(|line| line.strip_suffix("\","))
            .filter(|entry| !entry.contains('"'))
            .with_context(|| format!("expected one quoted entry and a comma on the line, found `{line}`"))?;

        if let Some(previous) = previous {
            anyhow::ensure!(
                previous < entry,
                "entries must be sorted and unique, but `{entry}` follows `{previous}`"
            );
        }

        previous = Some(entry);
    }

    anyhow::bail!("array is not closed")
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: mutant a sorted array with one entry per line, closed inside an inline table, is rejected
    #[test]
    fn accepts_sorted_entries_one_per_line() {
        let manifest =
            "dep = { path = \"../dep\", features = [\n    \"__test\",\n    \"nano\",\n    \"nano-side\",\n] }\n";

        assert!(check_sorted_array(manifest, "dep = ").is_ok());
    }

    // oracle: mutant every entry on the opening line, the form two pull requests both rewrite, is accepted
    #[test]
    fn rejects_entries_on_the_opening_line() {
        let manifest = "dep = { path = \"../dep\", features = [\"nano\", \"sound\"] }\nother = \"1\"\n";

        assert!(check_sorted_array(manifest, "dep = ").is_err());
    }

    // oracle: mutant an entry appended after the last one instead of at its sorted place is accepted
    #[test]
    fn rejects_an_entry_out_of_order() {
        let manifest = "all = [\n    \"clipboard\",\n    \"sound\",\n    \"rdpdr\",\n]\n";

        assert!(check_sorted_array(manifest, "all = ").is_err());
    }

    // oracle: mutant two entries sharing a line, which two pull requests both rewrite, are accepted
    #[test]
    fn rejects_two_entries_on_one_line() {
        let manifest = "all = [\n    \"clipboard\", \"rdpdr\",\n    \"sound\",\n]\n";

        assert!(check_sorted_array(manifest, "all = ").is_err());
    }

    // oracle: mutant the same feature added twice, as two pull requests adding it would, is accepted
    #[test]
    fn rejects_a_duplicate_entry() {
        let manifest = "all = [\n    \"clipboard\",\n    \"sound\",\n    \"sound\",\n]\n";

        assert!(check_sorted_array(manifest, "all = ").is_err());
    }

    // oracle: mutant an array whose closing `]` is missing is accepted
    #[test]
    fn rejects_an_unclosed_array() {
        let manifest = "all = [\n    \"clipboard\",\n    \"sound\",\n";

        assert!(check_sorted_array(manifest, "all = ").is_err());
    }

    // oracle: mutant a renamed or removed key, which leaves nothing checked, is accepted
    #[test]
    fn rejects_a_missing_key() {
        let manifest = "everything = [\n    \"clipboard\",\n]\n";

        assert!(check_sorted_array(manifest, "all = ").is_err());
    }
}
