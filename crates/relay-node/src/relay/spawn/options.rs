//! Fail-closed, shared validation for both native and engine spawn requests.
use crate::relay::harness::HarnessId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

pub const CLAUDE_MODELS: &[&str] = &[
    "sonnet",
    "opus",
    "fable",
    "haiku",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-fable-5-2",
];
pub const CODEX_MODELS: &[&str] = &["gpt-6.1-sol", "gpt-6-astra", "gpt-6.2-astra", "gpt-6.2-sol"];
const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const READ_ONLY_TOOLS: &[&str] = &[
    "Read",
    "Glob",
    "Grep",
    "WebFetch",
    "WebSearch",
    "ToolSearch",
];
pub const CODEX_READ_ONLY_REFUSAL: &str = "spawn_invalid_input: Codex read-only is unavailable: MCP isolation cannot be guaranteed across thread start and resume";
const TOOLS: &[&str] = &[
    "Read",
    "Glob",
    "Grep",
    "Write",
    "Edit",
    "Bash",
    "NotebookEdit",
    "WebFetch",
    "WebSearch",
    "Agent",
    "Task",
    "TaskOutput",
    "TaskStop",
    "TodoWrite",
    "Skill",
    "AskUserQuestion",
    "EnterPlanMode",
    "ExitPlanMode",
    "ToolSearch",
    "TaskCreate",
    "TaskGet",
    "TaskUpdate",
    "TaskList",
];
pub use crate::relay::local_config::{MCP_SERVERS, SPAWN_ENV_KEYS as ENV_KEYS};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Access {
    ReadOnly,
    #[default]
    Edit,
    Full,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub agent: Option<String>,
    #[serde(default)]
    pub access: Access,
    pub tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp: Option<Vec<String>>,
    pub env: Option<BTreeMap<String, String>>,
    pub hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sidebar: bool,
    pub idle_end_seconds: Option<u64>,
}

fn invalid(reason: &str) -> String {
    format!("spawn_invalid_input: {reason}")
}

/// Keep explicit null distinct from an absent options key in the RPC contract.
pub fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

pub fn parse(
    value: Option<&Value>,
    harness: HarnessId,
    task: &str,
) -> Result<Option<SpawnOptions>, String> {
    let Some(value) = value else { return Ok(None) };
    let object = value
        .as_object()
        .ok_or_else(|| invalid("options must be an object"))?;
    if object.values().any(Value::is_null) {
        return Err(invalid("option values must not be null"));
    }
    if task.len().saturating_add(value.to_string().len()) > super::wire::MAX_TASK_BYTES {
        return Err(invalid("task and options exceed 8192 bytes"));
    }
    let options: SpawnOptions = serde_json::from_value(value.clone())
        .map_err(|_| invalid("unknown option or invalid option type"))?;
    let models = match harness.name() {
        "claude" => CLAUDE_MODELS,
        "codex" => CODEX_MODELS,
        _ => return Err(invalid("options are supported only for claude and codex")),
    };
    if let Some(servers) = &options.mcp {
        if harness.name() != "claude" || options.access == Access::Full {
            return Err(invalid("mcp requires Claude with access read-only or edit"));
        }
        let unique: std::collections::BTreeSet<_> = servers.iter().collect();
        if servers.is_empty()
            || unique.len() != servers.len()
            || servers.iter().any(|s| !MCP_SERVERS.contains(&s.as_str()))
        {
            return Err(invalid("mcp must contain distinct allowed server names"));
        }
    }
    if options
        .model
        .as_deref()
        .is_some_and(|s| !models.contains(&s))
    {
        return Err(invalid("model is not allowed for this harness"));
    }
    if options
        .effort
        .as_deref()
        .is_some_and(|s| !EFFORTS.contains(&s))
    {
        return Err(invalid("effort is not allowed"));
    }
    if harness.name() == "codex"
        && (options.agent.is_some() || options.tools.is_some() || options.env.is_some())
    {
        return Err(invalid("agent, tools and env are Claude-only options"));
    }
    if harness.name() == "codex" && options.access == Access::ReadOnly {
        return Err(CODEX_READ_ONLY_REFUSAL.into());
    }
    if options.sidebar
        && (harness.name() != "codex"
            || options.access != Access::Edit
            || options.hidden == Some(true)
            || options.idle_end_seconds.is_some())
    {
        return Err(invalid(
            "sidebar requires a persistent Codex edit session with no idle expiry",
        ));
    }
    if let Some(agent) = &options.agent {
        if agent.is_empty()
            || agent.contains("..")
            || !agent
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(invalid("agent must be a plain agent filename without .md"));
        }
    }
    if let Some(tools) = &options.tools {
        if options.access == Access::ReadOnly
            && tools
                .iter()
                .any(|tool| !READ_ONLY_TOOLS.contains(&tool.as_str()))
        {
            return Err(invalid(
                "read-only tools must be Read, Glob, Grep, WebFetch, WebSearch or ToolSearch",
            ));
        }
        if tools
            .iter()
            .any(|tool| !TOOLS.contains(&tool.as_str()) && !mcp_tool(tool))
        {
            return Err(invalid("tool is not allowed"));
        }
    }
    if let Some(env) = &options.env {
        if env
            .iter()
            .any(|(key, value)| !ENV_KEYS.contains(&key.as_str()) || value.contains('\0'))
        {
            return Err(invalid("environment key or value is not allowed"));
        }
    }
    if options.idle_end_seconds == Some(0) {
        return Err(invalid("idle_end_seconds must be a positive integer"));
    }
    Ok(Some(options))
}

fn mcp_tool(tool: &str) -> bool {
    tool.strip_prefix("mcp__").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'*'))
    })
}

impl SpawnOptions {
    pub fn validate_runtime(&self, full_access: bool, claude_home: &Path) -> Result<(), String> {
        if let Some(servers) = &self.mcp {
            crate::relay::harness::claude::mcp::load_evaluator(servers)?;
        }
        if self.access == Access::Full && !full_access {
            return Err(invalid("access full requires the node full_access setting"));
        }
        if let Some(agent) = &self.agent {
            if !claude_home
                .join("agents")
                .join(format!("{agent}.md"))
                .is_file()
            {
                return Err(invalid("agent file does not exist in the Claude profile"));
            }
        }
        Ok(())
    }
}

pub fn full_access(options: Option<&SpawnOptions>, node_full_access: bool) -> bool {
    options.map_or(node_full_access, |o| {
        o.access == Access::Full && node_full_access
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::harness::{claude, codex, grok};
    use serde_json::json;

    #[test]
    fn mcp_accepts_only_distinct_known_servers_for_read_only_or_edit_claude() {
        for server in MCP_SERVERS {
            assert!(parse(
                Some(&json!({"access":"read-only","mcp":[server]})),
                claude::ID,
                ""
            )
            .is_ok());
        }
        for mcp in [
            json!([]),
            json!(["rag-example", "rag-example"]),
            json!(["teams"]),
            json!(["RAG-example"]),
            json!([1]),
            json!("rag-example"),
            json!(null),
        ] {
            assert!(parse(
                Some(&json!({"access":"read-only","mcp":mcp})),
                claude::ID,
                ""
            )
            .unwrap_err()
            .starts_with("spawn_invalid_input:"));
        }
        for access in [None, Some("edit"), Some("full"), Some("read-only")] {
            let mut value = json!({"mcp":["rag-example"]});
            if let Some(access) = access {
                value["access"] = json!(access);
            }
            assert!(parse(Some(&value), codex::ID, "").is_err());
            if access == Some("full") {
                assert!(parse(Some(&value), claude::ID, "").is_err());
            } else {
                assert!(parse(Some(&value), claude::ID, "").is_ok());
            }
        }
        assert!(serde_json::to_value(SpawnOptions::default())
            .unwrap()
            .get("mcp")
            .is_none());
    }

    #[test]
    fn read_only_claude_refuses_every_other_builtin_and_all_mcp_tools() {
        for tool in READ_ONLY_TOOLS {
            assert!(
                parse(
                    Some(&json!({"access":"read-only", "tools":[tool]})),
                    claude::ID,
                    ""
                )
                .is_ok(),
                "{tool}"
            );
        }
        for tool in TOOLS
            .iter()
            .copied()
            .filter(|tool| !READ_ONLY_TOOLS.contains(tool))
            .chain([
                "mcp__*",
                "mcp__mail-example__sendMail",
                "mcp__search_example__query_documents",
                "mcp__chat-example__conversations_add_message",
                "TaskAnything",
                "Unknown",
            ])
        {
            let error = parse(
                Some(&json!({"access":"read-only", "tools":["Read", tool]})),
                claude::ID,
                "",
            )
            .unwrap_err();
            assert!(
                error.starts_with("spawn_invalid_input: read-only tools must be"),
                "{tool}: {error}"
            );
        }
        assert!(parse(
            Some(
                &json!({"access":"edit", "tools":["Write", "Bash", "mcp__mail-example__sendMail"]})
            ),
            claude::ID,
            ""
        )
        .is_ok());
    }

    #[test]
    fn codex_read_only_refuses_instead_of_promising_mcp_isolation() {
        for extra in [json!({}), json!({"hidden":true, "model":"gpt-6.1-sol"})] {
            let mut value = extra;
            value["access"] = json!("read-only");
            assert_eq!(
                parse(Some(&value), codex::ID, "").unwrap_err(),
                CODEX_READ_ONLY_REFUSAL
            );
        }
    }

    #[test]
    fn codex_62_models_accept_max_effort() {
        for model in ["gpt-6.2-astra", "gpt-6.2-sol"] {
            let value = json!({"model": model, "effort": "max"});
            let options = parse(Some(&value), codex::ID, "task").unwrap().unwrap();
            assert_eq!(options.model.as_deref(), Some(model));
            assert_eq!(options.effort.as_deref(), Some("max"));
            assert!(parse(Some(&value), claude::ID, "task").is_err());
        }
        let unknown = json!({"model": "gpt-6.2-unknown", "effort": "max"});
        assert_eq!(
            parse(Some(&unknown), codex::ID, "task").unwrap_err(),
            "spawn_invalid_input: model is not allowed for this harness"
        );
    }

    #[test]
    fn visible_chats_require_persistent_codex_workspace_access() {
        let value = json!({"sidebar":true,"model":"gpt-6.2-astra","effort":"max"});
        assert!(
            parse(Some(&value), codex::ID, "task")
                .unwrap()
                .unwrap()
                .sidebar
        );
        assert!(parse(Some(&value), claude::ID, "task").is_err());
        for extra in [
            json!({"hidden":true}),
            json!({"access":"full"}),
            json!({"access":"read-only"}),
            json!({"idle_end_seconds":30}),
        ] {
            let mut options = value.clone();
            options
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert!(parse(Some(&options), codex::ID, "task").is_err());
        }
    }

    #[test]
    fn every_model_and_effort_is_exact_and_harness_specific() {
        for (harness, models) in [(claude::ID, CLAUDE_MODELS), (codex::ID, CODEX_MODELS)] {
            for model in models {
                for effort in EFFORTS {
                    let o = parse(
                        Some(&json!({"model": model, "effort": effort})),
                        harness,
                        "task",
                    )
                    .unwrap()
                    .unwrap();
                    assert_eq!(o.model.as_deref(), Some(*model));
                    assert_eq!(o.effort.as_deref(), Some(*effort));
                }
                assert!(parse(
                    Some(&json!({"model": format!("{model}-other")})),
                    harness,
                    ""
                )
                .is_err());
            }
        }
    }

    #[test]
    fn every_bad_type_unknown_key_and_disallowed_value_refuses() {
        for value in [
            json!(null),
            json!([]),
            json!(true),
            json!("sonnet"),
            json!({"unknown": true}),
            json!({"model": null}),
            json!({"model": 1}),
            json!({"model": "gpt-6.1-sol"}),
            json!({"model": "claude-made-up"}),
            json!({"effort": "ultra"}),
            json!({"effort": false}),
            json!({"agent": "../worker"}),
            json!({"agent": "/worker"}),
            json!({"agent": "a\\b"}),
            json!({"agent": "a..b"}),
            json!({"agent": ""}),
            json!({"agent": 3}),
            json!({"access": "admin"}),
            json!({"access": true}),
            json!({"tools": "Read"}),
            json!({"tools": [1]}),
            json!({"tools": ["Unknown"]}),
            json!({"tools": ["mcp__"]}),
            json!({"tools": ["mcp__x;Bash"]}),
            json!({"env": []}),
            json!({"env": {"EXAMPLE_BATCH": 1}}),
            json!({"env": {"EXAMPLE_BATCH": "a\u{0000}b"}}),
            json!({"hidden": 1}),
            json!({"idle_end_seconds": 0}),
            json!({"idle_end_seconds": -1}),
            json!({"idle_end_seconds": 1.5}),
            json!({"idle_end_seconds": "10"}),
        ] {
            assert!(
                parse(Some(&value), claude::ID, "task")
                    .unwrap_err()
                    .starts_with("spawn_invalid_input:"),
                "{value}"
            );
        }
        for key in [
            "model",
            "effort",
            "agent",
            "access",
            "tools",
            "env",
            "hidden",
            "idle_end_seconds",
        ] {
            assert!(parse(Some(&json!({key: null})), claude::ID, "").is_err());
        }
    }

    #[test]
    fn codex_refuses_claude_options_even_when_empty_and_other_harnesses_refuse_options() {
        for value in [
            json!({"agent":"worker"}),
            json!({"tools":[]}),
            json!({"env":{}}),
            json!({"model":"sonnet"}),
        ] {
            assert!(parse(Some(&value), codex::ID, "").is_err());
        }
        assert!(parse(Some(&json!({})), grok::ID, "").is_err());
        assert_eq!(parse(None, grok::ID, "").unwrap(), None);
    }

    #[test]
    fn environment_allows_only_configured_keys_and_string_values() {
        for key in [
            "PATH",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "HOME",
            "CLAUDE_CONFIG_DIR",
            "API_TOKEN",
            "API_KEY",
            "DISALLOWED_OVERRIDE",
            "example_batch",
        ] {
            assert!(
                parse(Some(&json!({"env": {key: "1"}})), claude::ID, "").is_err(),
                "{key}"
            );
        }
        let o = parse(
            Some(&json!({"env":{"EXAMPLE_WORKER":"1", "EXAMPLE_BATCH":"2"}})),
            claude::ID,
            "",
        )
        .unwrap()
        .unwrap();
        assert_eq!(o.env.unwrap().len(), 2);
    }

    #[test]
    fn agent_must_be_an_existing_file_in_the_selected_profile() {
        let home = tempfile::tempdir().unwrap();
        let o = parse(Some(&json!({"agent":"worker"})), claude::ID, "")
            .unwrap()
            .unwrap();
        assert!(o.validate_runtime(false, home.path()).is_err());
        std::fs::create_dir_all(home.path().join("agents/worker.md")).unwrap();
        assert!(o.validate_runtime(false, home.path()).is_err());
        std::fs::remove_dir(home.path().join("agents/worker.md")).unwrap();
        std::fs::write(home.path().join("agents/worker.md"), "worker").unwrap();
        assert!(o.validate_runtime(false, home.path()).is_ok());
        assert!(o
            .validate_runtime(false, &home.path().join("other-profile"))
            .is_err());
    }

    #[test]
    fn full_access_cannot_escalate_and_absent_options_keep_the_node_setting() {
        for access in ["read-only", "edit", "full"] {
            let o = parse(Some(&json!({"access":access})), claude::ID, "")
                .unwrap()
                .unwrap();
            assert_eq!(
                o.validate_runtime(false, Path::new("/")).is_ok(),
                access != "full"
            );
            assert!(o.validate_runtime(true, Path::new("/")).is_ok());
            assert!(!full_access(Some(&o), false));
            assert_eq!(full_access(Some(&o), true), access == "full");
        }
        assert!(full_access(None, true));
        assert!(!full_access(None, false));
        assert!(!full_access(
            parse(Some(&json!({})), claude::ID, "").unwrap().as_ref(),
            true
        ));
    }

    #[test]
    fn options_count_in_the_eight_kib_budget_and_absence_is_unchanged() {
        let value = json!({"hidden":true});
        let task = "x".repeat(8192 - value.to_string().len());
        assert!(parse(Some(&value), claude::ID, &task).is_ok());
        assert!(parse(Some(&value), claude::ID, &(task + "x")).is_err());
        assert_eq!(parse(None, claude::ID, &"x".repeat(8192)).unwrap(), None);
    }

    #[test]
    fn claude_accepts_hidden_bools_tools_patterns_and_positive_idle_seconds() {
        for hidden in [true, false] {
            let value = json!({"hidden":hidden,"tools":["Read","Glob","Grep","mcp__search_example__*"],"idle_end_seconds":600});
            assert!(parse(Some(&value), claude::ID, "").is_ok());
        }
    }
}
