use anyhow::Context as _;

/// Finds the Agent executable in Cargo's [“Artifact messages”], accounting for the target directory and triple.
///
/// [“Artifact messages”]: https://doc.rust-lang.org/cargo/reference/external-tools.html#artifact-messages
pub(super) fn from_cargo_messages(messages: &str) -> anyhow::Result<String> {
    use tinyjson::JsonValue;

    let mut agent = None;
    // External tools, including procedural macros, can also write to Cargo's stdout.
    for line in messages.lines().filter(|line| line.starts_with('{')) {
        let Ok(JsonValue::Object(message)) = line.parse::<JsonValue>() else {
            continue;
        };
        if !matches!(message.get("reason"), Some(JsonValue::String(reason)) if reason == "compiler-artifact") {
            continue;
        }
        let (Some(JsonValue::Object(target)), Some(JsonValue::Object(profile))) =
            (message.get("target"), message.get("profile"))
        else {
            continue;
        };
        let Some(JsonValue::Array(kinds)) = target.get("kind") else {
            continue;
        };
        if matches!(target.get("name"), Some(JsonValue::String(name)) if name == "ironrdp-agent")
            && matches!(kinds.as_slice(), [JsonValue::String(kind)] if kind == "bin")
            && matches!(profile.get("test"), Some(JsonValue::Boolean(false)))
        {
            let path = message
                .get("executable")
                .and_then(JsonValue::get::<String>)
                .context("missing ironrdp-agent executable path")?;
            anyhow::ensure!(
                agent.is_none(),
                "multiple ironrdp-agent executables in workspace test build"
            );
            agent = Some(path.clone());
        }
    }
    agent.context("workspace test build did not produce ironrdp-agent")
}

#[test]
fn finds_the_prebuilt_agent_in_the_configured_target_directory() -> anyhow::Result<()> {
    // oracle: spec The Cargo Book, External tools §Artifact messages.
    let messages = r#"a message from a procedural macro
{"unrelated":true}
{"reason":"compiler-artifact"}
{"reason":"compiler-artifact","target":{"name":"ironrdp-agent","kind":["bin"]},"profile":{"test":true},"executable":"deps/test"}
{"reason":"compiler-artifact","target":{"name":"another-tool","kind":["bin"]},"profile":{"test":false},"executable":"another-tool"}
{"reason":"build-finished","success":true}"#;
    assert!(from_cargo_messages(messages).is_err());
    let agent = r#"{"reason":"compiler-artifact","target":{"name":"ironrdp-agent","kind":["bin"]},"profile":{"test":false},"fresh":true,"executable":"custom path/ironrdp-agent"}"#;
    assert_eq!(
        from_cargo_messages(&format!("{agent}\n{messages}"))?,
        "custom path/ironrdp-agent"
    );
    Ok(())
}
