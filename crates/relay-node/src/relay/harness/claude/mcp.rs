//! Selected, server-filtered MCP definitions for read-only or edit Claude spawns.
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

use crate::relay::local_config::{MCP_CONFIG_SOURCE, MCP_FILTER};
const WRITE_VERBS: &[&str] = &[
    "send", "reply", "forward", "delete", "create", "update", "move", "add", "ingest", "sync",
    "empty", "apply", "save", "compose", "display", "refresh", "post", "write", "remove", "set",
];

fn has_write_verb(tool: &str) -> bool {
    // Tool names are validated as ASCII before this check. Split snake/kebab
    // names and camelCase, including acronym boundaries (getSENDMail).
    tool.split(['_', '-']).any(|part| {
        let bytes = part.as_bytes();
        let mut start = 0;
        for i in 1..bytes.len() {
            if bytes[i].is_ascii_uppercase()
                && (bytes[i - 1].is_ascii_lowercase()
                    || bytes[i - 1].is_ascii_digit()
                    || (bytes[i - 1].is_ascii_uppercase()
                        && bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase)))
            {
                if WRITE_VERBS.contains(&part[start..i].to_ascii_lowercase().as_str()) {
                    return true;
                }
                start = i;
            }
        }
        WRITE_VERBS.contains(&part[start..].to_ascii_lowercase().as_str())
    })
}

fn invalid(reason: impl std::fmt::Display) -> String {
    format!("spawn_invalid_input: {reason}")
}

#[derive(Debug)]
pub struct Selection {
    config: Value,
    allowed: Vec<String>,
}

pub fn load_evaluator(servers: &[String]) -> Result<Selection, String> {
    load(Path::new(MCP_CONFIG_SOURCE), Path::new(MCP_FILTER), servers)
}

fn load(source: &Path, filter: &Path, servers: &[String]) -> Result<Selection, String> {
    let bytes = std::fs::read(source).map_err(|_| invalid("cannot read evaluator MCP config"))?;
    let config: Value =
        serde_json::from_slice(&bytes).map_err(|_| invalid("malformed evaluator MCP config"))?;
    let definitions = config
        .get("mcpServers")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("evaluator MCP config needs an mcpServers object"))?;
    let filter = filter
        .canonicalize()
        .map_err(|_| invalid("MCP allow-list filter is missing"))?;
    let mut selected = Map::new();
    let mut allowed = Vec::new();
    for name in servers {
        if !crate::relay::spawn::options::MCP_SERVERS.contains(&name.as_str())
            || selected.contains_key(name)
        {
            return Err(invalid("invalid or duplicate MCP server name"));
        }
        let definition = definitions
            .get(name)
            .and_then(Value::as_object)
            .ok_or_else(|| invalid(format!("missing evaluator MCP server {name}")))?;
        let command = definition
            .get("command")
            .and_then(Value::as_str)
            .map(Path::new);
        if !command
            .is_some_and(|p| p.is_absolute() && p.canonicalize().ok().as_ref() == Some(&filter))
            || definition.get("type").is_some_and(|v| v != "stdio")
            || definition.contains_key("url")
            || definition.contains_key("httpUrl")
        {
            return Err(invalid(format!(
                "MCP server {name} must use the allow-list filter over stdio"
            )));
        }
        let args = definition
            .get("args")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid(format!("invalid filter arguments for {name}")))?;
        if args.len() < 4
            || args[0] != "--allow"
            || args[2] != "--"
            || args
                .iter()
                .any(|v| v.as_str().is_none_or(|s| s.contains('\0')))
            || args[3].as_str().is_none_or(str::is_empty)
        {
            return Err(invalid(format!("invalid filter arguments for {name}")));
        }
        for tool in args[1].as_str().unwrap().split(',').map(str::trim) {
            if tool.is_empty()
                || !tool
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Err(invalid(format!("invalid allowed tool name for {name}")));
            }
            if has_write_verb(tool) {
                return Err(invalid(format!(
                    "MCP server {name} allows side-effect tool {tool}"
                )));
            }
            allowed.push(format!("mcp__{name}__{tool}"));
        }
        selected.insert(name.clone(), Value::Object(definition.clone()));
    }
    if selected.is_empty() {
        return Err(invalid("mcp must not be empty"));
    }
    Ok(Selection {
        config: json!({"mcpServers": selected}),
        allowed,
    })
}

pub fn runtime_directory() -> Result<PathBuf, String> {
    #[cfg(target_os = "linux")]
    {
        Ok(PathBuf::from(format!(
            "/run/user/{}/agent-relay-spawn-mcp",
            crate::relay::peer::current_uid()
        )))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(invalid(
            "filtered MCP spawns require the Linux private runtime directory",
        ))
    }
}

pub struct Prepared {
    pub path: PathBuf,
    remove_on_drop: bool,
}

impl Prepared {
    /// The detached launcher's exit watcher now owns removal, including after
    /// the core restarts. Before a successful launch the guard owns it.
    pub fn launched(&mut self) {
        self.remove_on_drop = false;
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
pub fn prepare(selection: &Selection, directory: &Path) -> Result<Prepared, String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let error = |e| invalid(format!("cannot prepare private MCP config: {e}"));
    match std::fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(error(e)),
    }
    let metadata = std::fs::symlink_metadata(directory).map_err(error)?;
    if !metadata.is_dir()
        || metadata.uid() != crate::relay::peer::current_uid()
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(invalid(
            "MCP runtime directory must be owned by this user and mode 0700, without symlinks",
        ));
    }
    let mut file = tempfile::Builder::new()
        .prefix("spawn-")
        .suffix(".json")
        .tempfile_in(directory)
        .map_err(error)?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(error)?;
    file.write_all(selection.config.to_string().as_bytes())
        .map_err(error)?;
    let (_, path) = file.keep().map_err(|e| error(e.error))?;
    Ok(Prepared {
        path,
        remove_on_drop: true,
    })
}

#[cfg(not(unix))]
pub fn prepare(_: &Selection, _: &Path) -> Result<Prepared, String> {
    Err(invalid(
        "private MCP configuration requires Unix permissions",
    ))
}

pub fn append_arguments(arguments: &mut Vec<String>, selection: &Selection, path: &Path) {
    arguments.extend([
        "--mcp-config".into(),
        path.to_string_lossy().into_owned(),
        "--allowedTools".into(),
        selection.allowed.join(","),
    ]);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let filter = dir.path().join("filter");
        std::fs::write(&filter, "fixture").unwrap();
        let source = dir.path().join("evaluator.json");
        (dir, filter, source)
    }

    fn entry(filter: &Path, tools: &str) -> Value {
        json!({"command":filter,"args":["--allow",tools,"--","/bin/false"],"env":{"EXAMPLE":"retained"}})
    }

    fn write(source: &Path, entries: Value) {
        std::fs::write(source, json!({"mcpServers":entries}).to_string()).unwrap();
    }

    #[test]
    fn only_selected_wrapped_servers_and_exact_allow_lists_reach_the_argv() {
        let (_dir, filter, source) = fixture();
        write(
            &source,
            json!({"rag-example":entry(&filter,"query_documents,status"),"mail-example":entry(&filter,"getMessage,listEvents"),"chat-example":entry(&filter,"saved_list")}),
        );
        let selected = load(
            &source,
            &filter,
            &["rag-example".into(), "mail-example".into()],
        )
        .unwrap();
        assert_eq!(selected.config["mcpServers"].as_object().unwrap().len(), 2);
        assert!(selected.config["mcpServers"].get("chat-example").is_none());
        let options = crate::relay::spawn::options::parse(
            Some(&json!({"access":"read-only","mcp":["rag-example","mail-example"]})),
            super::super::ID,
            "",
        )
        .unwrap()
        .unwrap();
        let mut argv = super::super::arguments_with_options("session", None, true, Some(&options));
        append_arguments(&mut argv, &selected, Path::new("/run/private/mcp.json"));
        assert!(argv.contains(&"--strict-mcp-config".into()));
        assert!(argv
            .windows(2)
            .any(|v| v == ["--permission-mode", "dontAsk"]));
        assert!(argv.windows(2).any(|v| v == ["--tools", "Read,Glob,Grep"]));
        assert!(argv
            .windows(2)
            .any(|v| v == ["--mcp-config", "/run/private/mcp.json"]));
        assert!(argv.windows(2).any(|v|v==["--allowedTools","mcp__rag-example__query_documents,mcp__rag-example__status,mcp__mail-example__getMessage,mcp__mail-example__listEvents"]));
        assert!(load(&source, &filter, &["chat-example".into()]).is_ok());
    }

    #[test]
    fn missing_malformed_unwrapped_or_unsafe_definitions_refuse() {
        let (_dir, filter, source) = fixture();
        let servers = ["rag-example".into()];
        assert!(load(&source, &filter, &servers).is_err());
        std::fs::write(&source, "not json").unwrap();
        assert!(load(&source, &filter, &servers).is_err());
        write(&source, json!({}));
        assert!(load(&source, &filter, &servers).is_err());
        for invalid in [
            json!(null),
            json!({"command":"/bin/false","args":["--allow","status","--","/bin/false"]}),
            json!({"command":filter,"args":[]}),
            json!({"command":filter,"args":["--allow","","--","/bin/false"]}),
            json!({"command":filter,"args":["--allow","status"]}),
            json!({"command":filter,"args":["--allow","status","wrong","/bin/false"]}),
            json!({"command":filter,"args":["--allow","status","--",""]}),
            json!({"command":filter,"args":["--allow","status","--",1]}),
        ] {
            write(&source, json!({"rag-example":invalid}));
            assert!(load(&source, &filter, &servers)
                .unwrap_err()
                .starts_with("spawn_invalid_input:"));
        }
        for tools in [
            "status,*",
            "status,",
            "status,,list_files",
            "status, tool with spaces",
            "status,query_documents\0",
        ] {
            write(&source, json!({"rag-example":entry(&filter,tools)}));
            assert!(load(&source, &filter, &servers).is_err(), "{tools}");
        }
        for pattern in WRITE_VERBS {
            let tool = format!("get{}Data", pattern.to_uppercase());
            write(
                &source,
                json!({"rag-example":entry(&filter,&format!("status,{tool}"))}),
            );
            assert!(
                load(&source, &filter, &servers)
                    .unwrap_err()
                    .contains("side-effect"),
                "{tool}"
            );
        }
        for (key, value) in [
            ("type", json!("http")),
            ("url", json!("http://unused")),
            ("httpUrl", json!("http://unused")),
        ] {
            let mut invalid = entry(&filter, "status");
            invalid[key] = value;
            write(&source, json!({"rag-example":invalid}));
            assert!(load(&source, &filter, &servers).is_err());
        }
    }

    #[test]
    fn filter_identity_resolves_symlinks_consistently() {
        let (dir, filter, source) = fixture();
        let alias = dir.path().join("alias");
        symlink(&filter, &alias).unwrap();
        write(&source, json!({"rag-example":entry(&alias,"status")}));
        assert!(load(&source, &filter, &["rag-example".into()]).is_ok());
        std::fs::remove_file(&alias).unwrap();
        symlink("/bin/false", &alias).unwrap();
        assert!(load(&source, &filter, &["rag-example".into()]).is_err());
    }

    #[test]
    fn private_config_contains_only_selected_entries_and_failed_launch_guard_cleans_up() {
        let (dir, filter, source) = fixture();
        let chosen = entry(&filter, "status");
        write(
            &source,
            json!({"rag-example":chosen,"mail-example":entry(&filter,"getMessage")}),
        );
        let selection = load(&source, &filter, &["rag-example".into()]).unwrap();
        let runtime = dir.path().join("runtime");
        let file = prepare(&selection, &runtime).unwrap();
        let path = file.path.clone();
        assert_eq!(
            std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap(),
            json!({"mcpServers":{"rag-example":chosen}})
        );
        drop(file);
        assert!(!path.exists());
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(prepare(&selection, &runtime).is_err());
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let alias = dir.path().join("alias");
        symlink(&runtime, &alias).unwrap();
        assert!(prepare(&selection, &alias).is_err());
    }

    #[test]
    fn detached_launcher_removes_config_after_agent_exits() {
        let (dir, filter, source) = fixture();
        write(&source, json!({"rag-example":entry(&filter,"status")}));
        let selection = load(&source, &filter, &["rag-example".into()]).unwrap();
        let mut file = prepare(&selection, &dir.path().join("runtime")).unwrap();
        let path = file.path.clone();
        let env = std::collections::BTreeMap::from([
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("AGENT_RELAY_SPAWN_INPUT".into(), "fixture".into()),
        ]);
        crate::relay::spawn::launch::start_with_input_cleanup(
            None,
            Path::new("/usr/bin/head"),
            &["-n".into(), "1".into()],
            &dir.path().join("input"),
            &dir.path().join("output"),
            dir.path(),
            &env,
            Some(&path),
        )
        .unwrap();
        file.launched();
        drop(file);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while path.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "launcher left MCP config behind"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn tool_words_allow_saved_and_refuse_side_effect_verbs() {
        let (_dir, filter, source) = fixture();
        for tool in [
            "saved_list",
            "listSavedItems",
            "getMessage",
            "conversations_replies",
            "status",
            "getUpdatedItems",
            "get-forwarded-items",
            "dataset",
        ] {
            write(&source, json!({"chat-example":entry(&filter,tool)}));
            assert!(
                load(&source, &filter, &["chat-example".into()]).is_ok(),
                "{tool}"
            );
        }
        for verb in WRITE_VERBS {
            let title = format!("{}{}", verb[..1].to_ascii_uppercase(), &verb[1..]);
            for tool in [
                verb.to_string(),
                format!("conversations_{verb}_message"),
                format!("mail-{verb}-message"),
                format!("{verb}Mail"),
                format!("get{title}Mail"),
                format!("get{}Mail", verb.to_ascii_uppercase()),
            ] {
                write(&source, json!({"chat-example":entry(&filter,&tool)}));
                assert!(
                    load(&source, &filter, &["chat-example".into()])
                        .unwrap_err()
                        .contains("side-effect"),
                    "{tool}"
                );
            }
        }
    }

    #[test]
    fn edit_mcp_is_strict_and_preserves_builtin_tools() {
        let (_dir, filter, source) = fixture();
        write(
            &source,
            json!({"chat-example":entry(&filter,"saved_list,conversations_history")}),
        );
        let selection = load(&source, &filter, &["chat-example".into()]).unwrap();
        for tools in [None, Some(json!(["Read", "Write", "Edit"]))] {
            let mut value = json!({"access":"edit", "mcp":["chat-example"]});
            if let Some(tools) = &tools {
                value["tools"] = tools.clone();
            }
            let options = crate::relay::spawn::options::parse(Some(&value), super::super::ID, "")
                .unwrap()
                .unwrap();
            let mut argv =
                super::super::arguments_with_options("session", None, true, Some(&options));
            append_arguments(&mut argv, &selection, Path::new("/run/private/mcp.json"));
            assert!(argv
                .windows(2)
                .any(|v| v == ["--permission-mode", "acceptEdits"]));
            assert_eq!(
                argv.iter().filter(|v| *v == "--strict-mcp-config").count(),
                1
            );
            assert!(argv
                .windows(2)
                .any(|v| v == ["--mcp-config", "/run/private/mcp.json"]));
            assert!(argv.windows(2).any(|v| v
                == [
                    "--allowedTools",
                    "mcp__chat-example__saved_list,mcp__chat-example__conversations_history"
                ]));
            assert!(!argv.contains(&"--dangerously-skip-permissions".into()));
            if tools.is_some() {
                assert!(argv.windows(2).any(|v| v == ["--tools", "Read,Write,Edit"]));
            } else {
                assert!(!argv.contains(&"--tools".into()));
            }
        }
    }

    #[test]
    fn absent_mcp_keeps_round_one_edit_argv_exactly() {
        for tools in [None, Some(json!(["Read", "Write"]))] {
            let mut value = json!({"access":"edit"});
            if let Some(tools) = &tools {
                value["tools"] = tools.clone();
            }
            let options = crate::relay::spawn::options::parse(Some(&value), super::super::ID, "")
                .unwrap()
                .unwrap();
            let mut expected = vec![
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--replay-user-messages",
                "--session-id",
                "session",
                "--permission-prompt-tool",
                "stdio",
                "--permission-mode",
                "acceptEdits",
            ];
            if tools.is_some() {
                expected.extend(["--tools", "Read,Write"]);
            }
            assert_eq!(
                super::super::arguments_with_options("session", None, true, Some(&options)),
                expected
            );
        }
    }

    #[test]
    fn absent_mcp_keeps_round_one_read_only_argv_exactly() {
        let options = crate::relay::spawn::options::parse(
            Some(&json!({"access":"read-only"})),
            super::super::ID,
            "",
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            super::super::arguments_with_options("session", None, true, Some(&options)),
            [
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--replay-user-messages",
                "--session-id",
                "session",
                "--permission-prompt-tool",
                "stdio",
                "--permission-mode",
                "dontAsk",
                "--strict-mcp-config",
                "--tools",
                "Read,Glob,Grep"
            ]
        );
    }
}
