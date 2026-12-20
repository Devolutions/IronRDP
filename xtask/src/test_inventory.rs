use core::fmt::Write as _;
use std::collections::HashMap;

use anyhow::Context as _;
use tinyjson::{InnerAsRef, JsonValue};
use xshell::Shell;

pub fn report(sh: &Shell) -> anyhow::Result<()> {
    let report = inventory(&crate::cargo_metadata(sh)?)?;

    println!("Workspace test candidates from Cargo metadata (kind package/target)");
    println!("Explicit selection can override test=false. Execution depends on features and platform.");
    for (label, rows) in [
        ("Test targets (test=true)", report.tests),
        ("Doctest targets (doctest=true)", report.doctests),
        ("Targets with default tests disabled (test=false)", report.explicit),
    ] {
        println!("\n{label}: {}", rows.len());
        for row in rows {
            println!("  {row}");
        }
    }
    Ok(())
}

#[derive(Default)]
struct Inventory {
    tests: Vec<String>,
    doctests: Vec<String>,
    explicit: Vec<String>,
}

fn inventory(metadata: &JsonValue) -> anyhow::Result<Inventory> {
    let mut report = Inventory::default();
    for package in field::<Vec<JsonValue>>(metadata, "packages")? {
        let package_name = field::<String>(package, "name")?;
        for target in field::<Vec<JsonValue>>(package, "targets")? {
            let kind = join_strings(field::<Vec<JsonValue>>(target, "kind")?)?;
            if kind == "custom-build" {
                continue;
            }

            let name = field::<String>(target, "name")?;
            let mut row = format!("{kind} {package_name}/{name}");
            if let Some(features) = member(target, "required-features") {
                let features = features
                    .get::<Vec<JsonValue>>()
                    .context("invalid required-features array")?;
                write!(row, " required-features={}", join_strings(features)?)?;
            }

            if *field::<bool>(target, "doctest")? {
                report.doctests.push(row.clone());
            }
            if *field::<bool>(target, "test")? {
                report.tests.push(row);
            } else {
                report.explicit.push(row);
            }
        }
    }

    report.tests.sort_unstable();
    report.doctests.sort_unstable();
    report.explicit.sort_unstable();
    Ok(report)
}

fn member<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.get::<HashMap<String, JsonValue>>()?.get(key)
}

fn field<'a, T: InnerAsRef>(value: &'a JsonValue, key: &str) -> anyhow::Result<&'a T> {
    member(value, key)
        .and_then(JsonValue::get)
        .with_context(|| format!("missing or invalid Cargo metadata field `{key}`"))
}

fn join_strings(values: &[JsonValue]) -> anyhow::Result<String> {
    let strings = values
        .iter()
        .map(|value| value.get::<String>().map(String::as_str))
        .collect::<Option<Vec<_>>>()
        .context("expected strings in Cargo metadata array")?;
    Ok(strings.join(","))
}

#[cfg(test)]
mod tests {
    use super::inventory;

    #[test]
    fn reports_doctests_independently_of_the_test_flag() -> anyhow::Result<()> {
        // oracle: spec The Cargo Book, cargo-metadata(1) §JSON format and cargo-test(1) §Target Selection.
        let metadata = r#"{"packages":[
            {"name":"tool","targets":[
                {"name":"tool","kind":["bin"],"test":false,"doctest":false},
                {"name":"build","kind":["custom-build"],"test":false,"doctest":false},
                {"name":"io","kind":["test"],"test":true,"doctest":false,"required-features":["tls","mock"]}
            ]},
            {"name":"api","targets":[
                {"name":"api","kind":["lib"],"test":false,"doctest":true},
                {"name":"client","kind":["bin"],"test":true,"doctest":false}
            ]},
            {"name":"both","targets":[
                {"name":"both","kind":["lib"],"test":true,"doctest":true}
            ]},
            {"name":"native","targets":[
                {"name":"ffi","kind":["staticlib","cdylib"],"test":false,"doctest":false}
            ]}
        ]}"#
        .parse()?;

        let report = inventory(&metadata)?;

        assert_eq!(
            report.tests,
            [
                "bin api/client",
                "lib both/both",
                "test tool/io required-features=tls,mock"
            ]
        );
        assert_eq!(report.doctests, ["lib api/api", "lib both/both"]);
        assert_eq!(
            report.explicit,
            ["bin tool/tool", "lib api/api", "staticlib,cdylib native/ffi"]
        );
        Ok(())
    }
}
