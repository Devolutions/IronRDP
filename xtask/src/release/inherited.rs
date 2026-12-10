//! Finds the workspace values a crate inherits that changed since its last release.
//!
//! `cargo publish` writes inherited values into the packaged manifest, as described in [Inheriting a dependency from a workspace]
//! and [The `workspace` field], so changing them in the root manifest changes the crate without a commit touching its directory.
//!
//! [Inheriting a dependency from a workspace]: https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#inheriting-a-dependency-from-a-workspace
//! [The `workspace` field]: https://doc.rust-lang.org/cargo/reference/workspaces.html#the-package-table

use toml::{Table, Value};

/// Returns a changelog entry for each inherited value that differs between two versions of the root manifest.
pub(super) fn changes(root_then: &Table, root_now: &Table, manifest: &Table) -> Vec<String> {
    let mut entries = Vec::new();

    if let Some(package) = manifest.get("package").and_then(Value::as_table) {
        for key in package.keys().filter(|key| inherits(package, key)) {
            if workspace_value(root_then, "package", key) != workspace_value(root_now, "package", key) {
                entries.push(format!("Update the `{key}` inherited from the workspace"));
            }
        }
    }

    for table in dependency_tables(manifest) {
        for name in table.keys().filter(|name| inherits(table, name)) {
            if workspace_value(root_then, "dependencies", name) != workspace_value(root_now, "dependencies", name) {
                entries.push(format!("Update the `{name}` dependency inherited from the workspace"));
            }
        }
    }

    entries.sort();
    entries.dedup();
    entries
}

/// Whether `key` of `table` is `{ workspace = true, .. }` or written as `key.workspace = true`.
fn inherits(table: &Table, key: &str) -> bool {
    table
        .get(key)
        .and_then(Value::as_table)
        .and_then(|value| value.get("workspace"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn workspace_value<'a>(root: &'a Table, section: &str, key: &str) -> Option<&'a Value> {
    root.get("workspace")?.get(section)?.get(key)
}

/// The non-dev dependency tables of a manifest, including platform-specific ones, which `cargo publish` keeps.
fn dependency_tables(manifest: &Table) -> impl Iterator<Item = &Table> {
    let targets = manifest
        .get("target")
        .and_then(Value::as_table)
        .into_iter()
        .flat_map(|targets| targets.values().filter_map(Value::as_table));

    core::iter::once(manifest)
        .chain(targets)
        .flat_map(|table| ["dependencies", "build-dependencies"].map(|name| table.get(name)))
        .filter_map(|table| table.and_then(Value::as_table))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> Table {
        text.parse().expect("valid TOML")
    }

    const MANIFEST: &str = r#"
[package]
name = "ironrdp-ainput"
edition.workspace = true
license.workspace = true

[dependencies]
num-derive.workspace = true

[target.'cfg(windows)'.build-dependencies]
cc = { workspace = true }

[dev-dependencies]
expect-test.workspace = true
"#;

    // oracle: spec Cargo Book, Workspaces §The package table, whose inherited keys `cargo publish` writes into the package
    #[test]
    fn changed_package_key_is_reported() {
        let then = table("[workspace.package]\nedition = \"2021\"\nlicense = \"MIT\"\n");
        let now = table("[workspace.package]\nedition = \"2024\"\nlicense = \"MIT\"\n");

        assert_eq!(
            changes(&then, &now, &table(MANIFEST)),
            ["Update the `edition` inherited from the workspace"]
        );
    }

    // oracle: spec Cargo Book, Specifying Dependencies §Inheriting a dependency from a workspace, for normal and target build dependencies
    #[test]
    fn changed_inherited_dependencies_are_reported() {
        let then = table("[workspace.dependencies]\nnum-derive = \"0.4\"\ncc = \"1.0\"\n");
        let now = table("[workspace.dependencies]\nnum-derive = \"0.5\"\ncc = \"1.1\"\n");

        assert_eq!(
            changes(&then, &now, &table(MANIFEST)),
            [
                "Update the `cc` dependency inherited from the workspace",
                "Update the `num-derive` dependency inherited from the workspace",
            ]
        );
    }

    // oracle: spec Cargo Book, Specifying Dependencies §Development dependencies, which are not propagated to dependants; mutant reporting values the crate does not inherit
    #[test]
    fn dev_dependencies_and_values_not_inherited_are_ignored() {
        let then = table("[workspace.package]\nhomepage = \"a\"\n[workspace.dependencies]\nexpect-test = \"1.4\"\n");
        let now = table("[workspace.package]\nhomepage = \"b\"\n[workspace.dependencies]\nexpect-test = \"1.5\"\n");

        assert!(changes(&then, &now, &table(MANIFEST)).is_empty());
    }
}
