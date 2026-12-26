#[path = "../build/title.rs"]
pub mod title;

use serde_json::{Value, json};
use std::process::Command;

fn template() -> Value {
    serde_json::from_str(include_str!("../workflows/title.json")).unwrap()
}

fn manifest() -> Value {
    let dependencies: Vec<_> = [
        ("mfn-core", "^1.2", false, vec!["core-feature"]),
        ("mfn-code", "~2.3", true, vec![]),
        ("mfn-llm", "=3.4.5", true, vec!["llm-feature"]),
    ]
    .into_iter()
    .map(|(name, req, defaults, features)| {
        json!({
            "name":name, "req":req, "kind":null, "target":null, "optional":false,
            "source":null, "path":"/checkout/provider",
            "features":features, "uses_default_features":defaults
        })
    })
    .collect();
    json!({"name":"mf-chat", "version":"9.8.7", "dependencies":dependencies})
}

#[test]
fn title_dependencies_follow_provider_requirements_and_exclude_development_features() {
    let mut package = manifest();
    let mut development = package["dependencies"][2].clone();
    development["kind"] = json!("dev");
    development["features"] = json!(["test-support"]);
    package["dependencies"]
        .as_array_mut()
        .unwrap()
        .insert(0, development);
    let mut definition = template();
    title::bind_dependencies(&mut definition, &package).unwrap();
    let definition = mf_runtime::WorkflowDefinition::from_json(&definition.to_string()).unwrap();
    for (alias, version, defaults, features) in [
        ("core", "^1.2", false, vec!["core-feature"]),
        ("code", "~2.3", true, vec![]),
        ("llm", "=3.4.5", true, vec!["llm-feature"]),
    ] {
        let dependency = &definition.dependencies[alias];
        assert_eq!(dependency.version.as_deref(), Some(version));
        assert_eq!(dependency.default_features, defaults);
        assert_eq!(dependency.features, features);
        assert!(dependency.path.is_none());
    }
    package["dependencies"].as_array_mut().unwrap().remove(0);
    for provider in package["dependencies"].as_array_mut().unwrap() {
        provider["source"] = json!("registry+https://github.com/rust-lang/crates.io-index");
        provider.as_object_mut().unwrap().remove("path");
    }
    let mut published = template();
    title::bind_dependencies(&mut published, &package).unwrap();
    assert_eq!(
        mf_runtime::WorkflowDefinition::from_json(&published.to_string()).unwrap(),
        definition
    );
}

#[test]
fn title_dependencies_reject_missing_or_nonportable_providers() {
    for (field, value, message) in [
        ("kind", json!("dev"), "normal, unconditional"),
        ("target", json!("cfg(unix)"), "normal, unconditional"),
        ("optional", json!(true), "normal, unconditional"),
        ("req", json!("*"), "portable registry version"),
        (
            "source",
            json!("git+https://example.invalid/provider"),
            "portable registry version",
        ),
    ] {
        let mut package = manifest();
        package["dependencies"][0][field] = value;
        let error = title::bind_dependencies(&mut template(), &package).unwrap_err();
        assert!(error.to_string().contains("mfn-core"));
        assert!(error.to_string().contains(message));
    }
}

#[test]
fn unpacked_crate_metadata_ignores_an_enclosing_workspace_but_keeps_dependencies() {
    let directory = tempfile::tempdir().unwrap();
    let manifest = directory.path().join("Cargo.toml");
    let out = directory.path().join("out");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(
        &manifest,
        "[package]\nname = \"mf-chat\"\nversion = \"9.8.7\"\n[dependencies]\nmfn-core = \"^1.2\"\n",
    )
    .unwrap();
    assert_eq!(title::metadata_manifest(&manifest, &out).unwrap(), manifest);
    std::fs::write(directory.path().join("Cargo.toml.orig"), "[package]\n").unwrap();
    let isolated = title::metadata_manifest(&manifest, &out).unwrap();
    assert_ne!(isolated, manifest);
    let parsed: toml::Value = toml::from_str(&std::fs::read_to_string(&isolated).unwrap()).unwrap();
    assert_eq!(parsed["package"]["version"].as_str(), Some("9.8.7"));
    assert_eq!(parsed["dependencies"]["mfn-core"].as_str(), Some("^1.2"));
    assert!(parsed["workspace"].as_table().unwrap().is_empty());
}

#[test]
fn conversation_dependencies_bind_self_package_version() {
    let package = manifest();
    let mut definition: Value =
        serde_json::from_str(include_str!("../workflows/conversation.json")).unwrap();
    title::bind_dependencies(&mut definition, &package).unwrap();
    let definition = mf_runtime::WorkflowDefinition::from_json(&definition.to_string()).unwrap();
    let chat = &definition.dependencies["chat"];
    assert_eq!(chat.package, "mf-chat");
    assert_eq!(chat.version.as_deref(), Some("=9.8.7"));
    assert!(chat.default_features);
    assert!(chat.features.is_empty());
    assert!(chat.path.is_none());

    let mut missing_version = manifest();
    missing_version["version"] = json!("");
    let mut invalid: Value =
        serde_json::from_str(include_str!("../workflows/conversation.json")).unwrap();
    let error = title::bind_dependencies(&mut invalid, &missing_version).unwrap_err();
    assert!(error.to_string().contains("mf-chat"));
    assert!(error.to_string().contains("portable registry version"));
}

#[test]
fn registered_flow_dependencies_match_the_chat_cargo_manifest() {
    let output = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["read-manifest", "--manifest-path"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .output()
        .unwrap();
    assert!(output.status.success());
    let package = serde_json::from_slice(&output.stdout).unwrap();
    let mut expected = template();
    title::bind_dependencies(&mut expected, &package).unwrap();
    assert_eq!(
        mf_chat::flows::title_definition().unwrap(),
        mf_runtime::WorkflowDefinition::from_json(&expected.to_string()).unwrap()
    );
    let mut expected_conversation: Value =
        serde_json::from_str(include_str!("../workflows/conversation.json")).unwrap();
    title::bind_dependencies(&mut expected_conversation, &package).unwrap();
    assert_eq!(
        mf_chat::flows::conversation_definition().unwrap(),
        mf_runtime::WorkflowDefinition::from_json(&expected_conversation.to_string()).unwrap()
    );
    let mut expected_compact: Value =
        serde_json::from_str(include_str!("../workflows/compact.json")).unwrap();
    title::bind_dependencies(&mut expected_compact, &package).unwrap();
    assert_eq!(
        mf_chat::flows::compact_definition().unwrap(),
        mf_runtime::WorkflowDefinition::from_json(&expected_compact.to_string()).unwrap()
    );
    let registry = mf_runtime::BuiltinFlowRegistry::from_inventory().unwrap();
    for (flow_name, source) in [
        ("mf-chat.agent", include_str!("../workflows/agent.json")),
        (
            "mf-chat.agent-request",
            include_str!("../workflows/agent-request.json"),
        ),
        (
            "mf-chat.agent-review-config",
            include_str!("../workflows/agent-review-config.json"),
        ),
        (
            "mf-chat.agent-review",
            include_str!("../workflows/agent-review.json"),
        ),
        (
            "mf-chat.agent-turn",
            include_str!("../workflows/agent-turn.json"),
        ),
        (
            "mf-chat.terminal-agent",
            include_str!("../workflows/terminal-agent.json"),
        ),
        (
            "mf-chat.terminal-tool-catalog",
            include_str!("../workflows/terminal-tool-catalog.json"),
        ),
        (
            "mf-chat.terminal-tool-dispatch",
            include_str!("../workflows/terminal-tool-dispatch.json"),
        ),
        (
            "mf-chat.tool-catalog",
            include_str!("../workflows/tool-catalog.json"),
        ),
        (
            "mf-chat.tool-uses",
            include_str!("../workflows/tool-uses.json"),
        ),
        (
            "mf-chat.chat-compact-budget",
            include_str!("../workflows/compact-budget.json"),
        ),
        (
            "mf-chat.chat-compact-run",
            include_str!("../workflows/compact-run.json"),
        ),
        (
            "mf-chat.chat-compact-plan",
            include_str!("../workflows/compact-plan.json"),
        ),
        (
            "mf-chat.chat-compact-summarize",
            include_str!("../workflows/compact-summarize.json"),
        ),
    ] {
        let mut expected_helper: Value = serde_json::from_str(source).unwrap();
        title::bind_dependencies(&mut expected_helper, &package).unwrap();
        let registered = (registry
            .get(flow_name)
            .unwrap_or_else(|| panic!("missing builtin flow {flow_name}"))
            .definition)()
        .unwrap();
        assert_eq!(
            registered,
            mf_runtime::WorkflowDefinition::from_json(&expected_helper.to_string()).unwrap(),
            "{flow_name}"
        );
    }
    // `mf-chat.tool-auto-review` derives its non-steering loop body from `terminal-agent.json`
    // and inherits bound dependencies from `tool-auto-review.json`.
    let registered_review = (registry
        .get("mf-chat.tool-auto-review")
        .expect("missing builtin flow mf-chat.tool-auto-review")
        .definition)()
    .unwrap();
    let mut expected_review_source: Value =
        serde_json::from_str(include_str!("../workflows/tool-auto-review.json")).unwrap();
    title::bind_dependencies(&mut expected_review_source, &package).unwrap();
    let expected_review =
        mf_runtime::WorkflowDefinition::from_json(&expected_review_source.to_string()).unwrap();
    assert_eq!(registered_review.dependencies, expected_review.dependencies);
    assert_eq!(registered_review.outputs, expected_review.outputs);
}
