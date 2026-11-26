//! `agent-relay-node`: the core's command line (`cli::main`).

fn main() {
    #[cfg(target_os = "linux")]
    if let Some(result) = agent_relay_node::relay::codex::desktop_stdio::maybe_run() {
        std::process::exit(result);
    }
    agent_relay_node::cli::main();
}
