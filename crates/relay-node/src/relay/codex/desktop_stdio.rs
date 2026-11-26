//! Command attribution for ChatGPT's Linux stdio server. The opt-in launcher
//! forwards the application's original protocol and observes only its child's
//! command events. There is no RPC forwarding over the observation socket.

use super::app_server::watch::{self, Spawned, Watch};
use crate::relay::{
    peer::{current_uid, peer_credentials},
    process::{ProcessInfo, ProcessTable, SystemProcesses, CHATGPT_CODEX},
};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::{
    net::{SocketAddr, UnixListener, UnixStream},
    process::CommandExt,
};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const SHIM: &str = "codex-desktop-stdio";
const OBSERVED_LINE_LIMIT: usize = 128 * 1024;
const REQUEST_LIMIT: u64 = 512;
const SOCKET_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    thread: String,
    call: String,
    pid: i32,
    start: u64,
}

fn address(owner: ProcessInfo) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(format!(
        "agent-relay-codex-stdio-{}-{}-{}",
        owner.uid, owner.pid, owner.start
    ))
}

/// The peer must be another invocation of this exact executable. argv alone
/// is not authority. Compare the executable inodes through procfs.
fn same_role(table: &dyn ProcessTable, process: ProcessInfo, role: &str) -> bool {
    process.uid == current_uid()
        && same_file::is_same_file("/proc/self/exe", format!("/proc/{}/exe", process.pid))
            .unwrap_or(false)
        && table
            .arguments(process.pid)
            .get(1)
            .is_some_and(|arg| arg == role)
        && table.process(process.pid) == Some(process)
}

/// Used by the packaged Codex launcher. Other commands, including version
/// probes and daemon management, simply exec the original bundled CLI.
pub fn maybe_run() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.as_os_str() != SHIM {
        return None;
    }
    let args: Vec<_> = args.collect();
    let error = if observes_stdio(&args) {
        match serve_stdio(&args) {
            Ok(code) => return Some(code),
            Err(error) => error,
        }
    } else {
        Command::new(CHATGPT_CODEX).args(&args).exec()
    };
    eprintln!("Agent Relay Codex stdio bridge: {error}");
    Some(1)
}

fn observes_stdio(args: &[OsString]) -> bool {
    // Desktop clients can put repeated global config overrides before the
    // subcommand. Only consume complete pairs; forward the original argv.
    let mut args = args;
    while args.first().is_some_and(|arg| arg == "-c") {
        let Some(remaining) = args.get(2..) else {
            return false;
        };
        args = remaining;
    }
    args.first().is_some_and(|arg| arg == "app-server")
        && args
            .get(1)
            .is_none_or(|arg| arg.as_encoded_bytes().starts_with(b"-"))
        && !args.iter().any(|arg| {
            matches!(
                arg.to_str(),
                Some("--help" | "-h" | "--version" | "--print-startup-config")
            ) || arg.as_encoded_bytes().starts_with(b"--listen")
        })
}

fn serve_stdio(args: &[OsString]) -> io::Result<i32> {
    let table = SystemProcesses::default();
    if !table.is_trusted_codex(Path::new(CHATGPT_CODEX)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "untrusted bundled Codex",
        ));
    }
    let owner = table
        .process(std::process::id() as i32)
        .ok_or_else(|| io::Error::other("bridge process unavailable"))?;
    let listener = UnixListener::bind_addr(&address(owner)?)?;
    let watch = Arc::new(Mutex::new(Watch::new()));
    let observed = Arc::clone(&watch);
    let mut command = Command::new(CHATGPT_CODEX);
    command
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    // SAFETY: only async-signal-safe syscalls are used before exec. The
    // child cannot outlive a stopped or crashed bridge.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != owner.pid {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let child_pid = child.id() as i32;
    let result = (|| {
        let child_identity = table
            .process(child_pid)
            .ok_or_else(|| io::Error::other("desktop Codex process unavailable"))?;
        thread::Builder::new()
            .name("codex-stdio-proofs".into())
            .spawn(move || {
                for socket in listener.incoming() {
                    let Ok(socket) = socket else { break };
                    let _ = reply(socket, child_identity, &observed);
                }
            })?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("desktop Codex stdout unavailable"))?;
        forward(BufReader::new(output), io::stdout().lock(), &watch)
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    result?;
    Ok(status?.code().unwrap_or(1))
}

fn forward(mut source: impl BufRead, mut sink: impl Write, watch: &Mutex<Watch>) -> io::Result<()> {
    let mut line = Vec::new();
    let mut too_long = false;
    loop {
        let bytes = source.fill_buf()?;
        if bytes.is_empty() {
            return Ok(());
        }
        let newline = bytes.iter().position(|byte| *byte == b'\n');
        let count = newline.map_or(bytes.len(), |index| index + 1);
        let chunk = &bytes[..count];
        too_long |= line.len() + count > OBSERVED_LINE_LIMIT;
        if !too_long {
            line.extend_from_slice(chunk);
        }
        if newline.is_some() {
            if !too_long {
                observe(&line, watch);
            }
            line.clear();
            too_long = false;
        }
        sink.write_all(chunk)?;
        sink.flush()?;
        source.consume(count);
    }
}

fn observe(line: &[u8], watch: &Mutex<Watch>) {
    let Ok(message) = serde_json::from_slice::<serde_json::Value>(line) else {
        return;
    };
    if matches!(
        message["method"].as_str(),
        Some("item/started" | "item/completed" | "thread/closed")
    ) {
        let _ = watch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_message(&message, Instant::now());
    }
}

fn reply(mut socket: UnixStream, server: ProcessInfo, watch: &Mutex<Watch>) -> io::Result<()> {
    let table = SystemProcesses::default();
    let peer = peer_credentials(&socket)?;
    let Some(process) = peer.pid.and_then(|pid| table.process(pid)) else {
        return Ok(());
    };
    if peer.uid != process.uid || !same_role(&table, process, "serve") {
        return Ok(());
    }
    socket.set_read_timeout(Some(SOCKET_TIMEOUT))?;
    socket.set_write_timeout(Some(SOCKET_TIMEOUT))?;
    let mut line = Vec::new();
    BufReader::new((&socket).take(REQUEST_LIMIT)).read_until(b'\n', &mut line)?;
    let allowed = line.last() == Some(&b'\n')
        && serde_json::from_slice::<Request>(&line)
            .is_ok_and(|request| command_proof(&table, server, &request, watch));
    socket.write_all(if allowed { b"1" } else { b"0" })
}

fn command_proof(
    table: &dyn ProcessTable,
    server: ProcessInfo,
    request: &Request,
    watch: &Mutex<Watch>,
) -> bool {
    let Some(process) = table.process(request.pid).filter(|process| {
        process.parent == server.pid && process.uid == server.uid && process.start == request.start
    }) else {
        return false;
    };
    let Some(start_ms) = crate::relay::claude::clear::start_epoch_ms(table.start_clock(), &process)
    else {
        return false;
    };
    if table
        .environment_var(process.pid, "CODEX_THREAD_ID")
        .as_deref()
        != Some(request.thread.as_str())
        || table
            .environment_var(process.pid, "CODEX_TOOL_CALL_ID")
            .as_deref()
            != Some(request.call.as_str())
    {
        return false;
    }
    let spawned = Spawned {
        pid: process.pid,
        start: process.start,
        start_ms,
        argv: table.arguments(process.pid),
    };
    table.process(server.pid) == Some(server)
        && table.process(process.pid) == Some(process)
        && watch.lock().unwrap_or_else(|e| e.into_inner()).vouch(
            &request.thread,
            &request.call,
            &spawned,
        )
}

/// A proof from a bridge that actually parents this exact app-server.
/// Once selected, a failed proof cannot fall through to another server.
pub(crate) fn vouch(
    table: &dyn ProcessTable,
    server: &ProcessInfo,
    executable: &Path,
    thread: &str,
    call: &str,
    spawned: &Spawned,
) -> Option<bool> {
    if executable != Path::new(CHATGPT_CODEX) {
        return None;
    }
    let owner = table
        .process(server.parent)
        .filter(|p| same_role(table, *p, SHIM))?;
    let request = Request {
        thread: thread.to_string(),
        call: call.to_string(),
        pid: spawned.pid,
        start: spawned.start,
    };
    let mut bytes = serde_json::to_vec(&request).ok()?;
    bytes.push(b'\n');
    let deadline = Instant::now() + watch::ANNOUNCE_WAIT;
    loop {
        match ask(owner, &bytes) {
            Ok(true) => return Some(true),
            Ok(false) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => return Some(false),
        }
    }
}

fn ask(owner: ProcessInfo, request: &[u8]) -> io::Result<bool> {
    let mut socket = UnixStream::connect_addr(&address(owner)?)?;
    let peer = peer_credentials(&socket)?;
    if peer.pid != Some(owner.pid)
        || peer.uid != owner.uid
        || !same_role(&SystemProcesses::default(), owner, SHIM)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "wrong stdio bridge",
        ));
    }
    socket.set_write_timeout(Some(SOCKET_TIMEOUT))?;
    socket.set_read_timeout(Some(SOCKET_TIMEOUT))?;
    socket.write_all(request)?;
    let mut answer = [0];
    socket.read_exact(&mut answer)?;
    Ok(answer == *b"1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses, StartClock};
    use serde_json::json;
    use std::io::Cursor;

    const FIRST: &str = "01234567-89ab-4def-8123-456789abcdef";
    const SECOND: &str = "01234567-89ab-4def-8123-456789abcdee";

    #[test]
    fn chatgpt_global_config_overrides_still_observe_stdio() {
        for args in [
            vec!["app-server"],
            vec!["-c", "features.code_mode_host=true", "app-server"],
            vec![
                "-c",
                "features.code_mode_host=true",
                "-c",
                "model=example",
                "app-server",
                "--analytics-default-enabled",
            ],
        ] {
            assert!(observes_stdio(
                &args.into_iter().map(OsString::from).collect::<Vec<_>>()
            ));
        }
    }

    #[test]
    fn global_overrides_preserve_non_stdio_exclusions() {
        for command in [
            vec![],
            vec!["-c"],
            vec!["-c", "model=example"],
            vec!["--help"],
            vec!["--version"],
            vec!["exec"],
            vec!["app-server", "generate-ts"],
            vec!["app-server", "--help"],
            vec!["app-server", "-h"],
            vec!["app-server", "--version"],
            vec!["app-server", "--print-startup-config"],
            vec!["app-server", "--listen", "stdio://"],
            vec!["app-server", "--listen=unix:///example.sock"],
        ] {
            for prefix in [vec![], vec!["-c", "features.code_mode_host=true"]] {
                let args: Vec<_> = prefix
                    .into_iter()
                    .chain(command.iter().copied())
                    .map(OsString::from)
                    .collect();
                assert!(!observes_stdio(&args), "{args:?}");
            }
        }
    }

    fn item(method: &str, thread: &str, call: &str, command: &str) -> Vec<u8> {
        let mut line = json!({
            "method": method,
            "params": {
                "threadId": thread,
                "item": {
                    "type": "commandExecution", "id": call, "status": "inProgress",
                    "command": command, "startedAtMs": 10_000
                }
            }
        })
        .to_string()
        .into_bytes();
        line.push(b'\n');
        line
    }

    #[test]
    fn forwarding_preserves_large_messages_and_partial_lines() {
        let watch = Mutex::new(Watch::new());
        let mut input = vec![b'x'; OBSERVED_LINE_LIMIT + 1];
        input.push(b'\n');
        input.extend(item("item/started", FIRST, "call-a", "echo hello"));
        input.extend(b"trailing");
        let mut output = Vec::new();
        forward(
            BufReader::with_capacity(37, Cursor::new(&input)),
            &mut output,
            &watch,
        )
        .unwrap();
        assert_eq!(output, input);
        assert!(watch.into_inner().unwrap().knows("call-a"));
    }

    #[test]
    fn proofs_only_follow_the_live_command_of_each_chat() {
        let table = FakeProcesses {
            clock: Some(StartClock::Micros),
            ..Default::default()
        };
        table.insert(
            20,
            FakeProcess {
                uid: 1000,
                start: 1,
                ..Default::default()
            },
        );
        table.insert(
            30,
            FakeProcess {
                parent: 20,
                uid: 1000,
                start: 10_000_000,
                arguments: vec!["true".into()],
                environment: [
                    ("CODEX_THREAD_ID".into(), FIRST.into()),
                    ("CODEX_TOOL_CALL_ID".into(), "call-a".into()),
                ]
                .into(),
                ..Default::default()
            },
        );
        table.insert(
            31,
            FakeProcess {
                parent: 20,
                uid: 1000,
                start: 10_000_001,
                arguments: vec!["true".into()],
                environment: [
                    ("CODEX_THREAD_ID".into(), SECOND.into()),
                    ("CODEX_TOOL_CALL_ID".into(), "call-b".into()),
                ]
                .into(),
                ..Default::default()
            },
        );
        let server = table.process(20).unwrap();
        let watch = Mutex::new(Watch::new());
        observe(&item("item/started", FIRST, "call-a", "true"), &watch);
        observe(&item("item/started", SECOND, "call-b", "true"), &watch);
        let proof = |thread: &str, call: &str, pid, start| {
            command_proof(
                &table,
                server,
                &Request {
                    thread: thread.into(),
                    call: call.into(),
                    pid,
                    start,
                },
                &watch,
            )
        };
        assert!(proof(FIRST, "call-a", 30, 10_000_000));
        assert!(proof(SECOND, "call-b", 31, 10_000_001));
        assert!(!proof(FIRST, "call-a", 31, 10_000_001));
        assert!(!proof(FIRST, "call-a", 30, 10_000_001));
        observe(&item("item/completed", FIRST, "call-a", "true"), &watch);
        assert!(!proof(FIRST, "call-a", 30, 10_000_000));
        assert!(proof(SECOND, "call-b", 31, 10_000_001));
    }
}
