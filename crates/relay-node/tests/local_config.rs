#[allow(dead_code)]
#[path = "../build_local_config.rs"]
mod build_local_config;

use serde_json::json;

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../relay-local.example.json")).unwrap()
}

#[test]
fn config_generates_literal_constants_and_preserves_order() {
    let mut config = fixture();
    config["mcp_config_source"] = json!("/example/quoted\"path\\with\nnewline.json");
    let compiled = build_local_config::compile(&config.to_string()).unwrap();
    assert!(compiled.contains(&format!(
        "{:?}",
        config["mcp_config_source"].as_str().unwrap()
    )));
    assert!(compiled.contains("&[\"rag-example\", \"mail-example\", \"chat-example\"]"));
    config["mcp_servers"] = json!([]);
    config["spawn_env_keys"] = json!([]);
    assert!(build_local_config::compile(&config.to_string()).is_ok());
}

#[test]
fn malformed_or_unsafe_config_is_rejected() {
    for (key, value) in [
        ("unknown", json!(true)),
        ("mcp_filter", json!("relative/path")),
        ("mcp_filter", json!("/path\u{0000}")),
        ("mcp_servers", json!(["duplicate", "duplicate"])),
        ("mcp_servers", json!(["wild*card"])),
        ("mcp_servers", json!([""])),
        ("spawn_env_keys", json!(["BAD-NAME"])),
        ("spawn_env_keys", json!(["1BAD"])),
    ] {
        let mut config = fixture();
        config[key] = value;
        assert!(
            build_local_config::compile(&config.to_string()).is_err(),
            "{key}"
        );
    }
    assert!(build_local_config::compile("{}").is_err());
    assert!(build_local_config::compile("not json").is_err());
}
