//! A visible chat is owned by the Codex desktop app from its first turn.
//! The managed daemon only creates and files the empty thread, then lets it go.
use super::{thread_start_params, Access, Client, ProxyStream, StartedThread, TurnError};
use crate::relay::codex::ipc;
use crate::relay::spawn::launch::{Launch, Started};
use crate::relay::store::{is_uuid, SessionKind, Target};
use serde_json::{json, Value};
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn call(
    client: &mut Client<'_>,
    id: i64,
    method: &str,
    params: Value,
    deadline: Instant,
) -> io::Result<Value> {
    client.send(&json!({"id":id,"method":method,"params":params}), deadline)?;
    let reply = client.response(id, deadline)?;
    if let Some(error) = reply.get("error").filter(|v| !v.is_null()) {
        return Err(io::Error::other(super::refusal(error, method)));
    }
    reply
        .get("result")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(|| io::Error::other(format!("Codex returned no result for {method}")))
}

fn section(client: &mut Client<'_>, deadline: Instant) -> io::Result<String> {
    let mut cursor = Value::Null;
    loop {
        let page = call(
            client,
            21,
            "threadSection/list",
            json!({"cursor":cursor}),
            deadline,
        )?;
        for section in page["data"]
            .as_array()
            .ok_or_else(|| io::Error::other("Invalid Codex section list"))?
        {
            if section["name"] == "Relay" {
                return section["id"]
                    .as_str()
                    .filter(|id| is_uuid(id))
                    .map(str::to_owned)
                    .ok_or_else(|| io::Error::other("Invalid Relay section ID"));
            }
        }
        cursor = page["nextCursor"].clone();
        if cursor.is_null() {
            return Err(io::Error::other(
                "Create the Relay sidebar section in Codex Desktop first",
            ));
        }
    }
}

fn prepare(
    client: &mut Client<'_>,
    launch: &Launch,
    created: Started,
    deadline: Instant,
) -> io::Result<String> {
    let section = section(client, deadline)?;
    let options = launch
        .options
        .as_ref()
        .ok_or_else(|| io::Error::other("Missing sidebar options"))?;
    let mut params = thread_start_params(
        &launch.directory.to_string_lossy(),
        Access::Workspace,
        Some(options),
    )?;
    params["threadSource"] = json!("user");
    params["config"]["thread_unload_delay_secs"] = json!(1);
    let method = if let Some(source) = &launch.fork {
        params.as_object_mut().unwrap().remove("serviceName");
        params["threadId"] = json!(source);
        params["excludeTurns"] = json!(true);
        "thread/fork"
    } else {
        "thread/start"
    };
    let result = call(client, 22, method, params, deadline)?;
    let thread = result["thread"]["id"]
        .as_str()
        .filter(|id| is_uuid(id))
        .ok_or_else(|| io::Error::other("Invalid Codex thread ID"))?
        .to_owned();
    created(&Target::new(SessionKind::Codex, thread.clone()), None);
    let mut settings = json!({"threadId":thread});
    if let Some(model) = &options.model {
        settings["model"] = json!(model);
    }
    if let Some(effort) = &options.effort {
        settings["effort"] = json!(effort);
    }
    call(
        client,
        23,
        "thread/name/set",
        json!({"threadId":thread,"name":launch.name}),
        deadline,
    )?;
    // Naming materialises the empty thread's database row. Updating settings
    // earlier can succeed yet lose the requested model when Desktop resumes.
    call(client, 24, "thread/settings/update", settings, deadline)?;
    call(
        client,
        25,
        "thread/section/move",
        json!({"threadId":thread,"sectionId":section}),
        deadline,
    )?;
    let result = call(
        client,
        26,
        "thread/unsubscribe",
        json!({"threadId":thread}),
        deadline,
    )?;
    if result["status"] != "unsubscribed" {
        return Err(io::Error::other(
            "Codex did not release the new subscription",
        ));
    }
    while client.loaded(deadline)?.contains(&thread) {
        if Instant::now() >= deadline {
            return Err(io::Error::other("Codex still owns the empty thread"));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(thread)
}

pub(crate) fn start(
    stream: &mut dyn ProxyStream,
    socket: &Path,
    launch: &Launch,
    created: Started,
) -> io::Result<StartedThread> {
    // Check the desktop is listening before creating any persistent state.
    let mut window = ipc::Session::connect(socket).map_err(|e| io::Error::other(e.to_string()))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut client = Client::open_with_experimental(stream, deadline, true)?;
    let thread = prepare(&mut client, launch, created, deadline)?;
    // Always use the registered handler with a validated thread UUID. The
    // URI contains neither the peer's task nor its working directory.
    let status = Command::new("/usr/bin/xdg-open")
        .arg(format!("codex://threads/{thread}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("Codex Desktop could not open the thread"));
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let owner = loop {
        if let Some(owner) = window
            .owners(std::slice::from_ref(&thread))
            .map_err(|e| io::Error::other(e.to_string()))?
            .remove(&thread)
        {
            break owner;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("Codex Desktop did not take ownership"));
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    let options = launch.options.as_ref().expect("prepare verified options");
    let turn =
        match window.start_sidebar_turn(&thread, &launch.text, &launch.message_id, &owner, options)
        {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(TurnError::InDoubt(
                "Desktop did not confirm a turn ID".into(),
            )),
            Err(ipc::IpcError::Rejected(reason)) => Err(TurnError::Refused(reason)),
            Err(e) => Err(TurnError::InDoubt(e.to_string())),
        };
    Ok(StartedThread {
        thread_id: thread,
        turn,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::codex::app_server::tests::{server_frame, FakeAppServer};
    use crate::relay::harness::codex;
    use crate::relay::spawn::options::SpawnOptions;
    use std::cell::RefCell;

    #[test]
    fn a_sidebar_launch_files_and_releases_the_thread_before_any_turn() {
        check_prepared_thread(None);
    }

    #[test]
    fn a_sidebar_fork_keeps_history_and_the_requested_settings() {
        check_prepared_thread(Some("01900000-0000-7000-8000-000000000003"));
    }

    fn check_prepared_thread(fork: Option<&str>) {
        let thread = "01900000-0000-7000-8000-000000000001";
        let section = "01900000-0000-7000-8000-000000000002";
        let mut server = FakeAppServer::new(move |req| {
            let result = match req["method"].as_str()? {
                "threadSection/list" => json!({"data":[{"name":"Relay","id":section}]}),
                "thread/start" | "thread/fork" => json!({"thread":{"id":thread}}),
                "thread/unsubscribe" => json!({"status":"unsubscribed"}),
                "thread/loaded/list" => json!({"data":[]}),
                "thread/name/set" | "thread/settings/update" | "thread/section/move" => json!({}),
                _ => return None,
            };
            Some(server_frame(&json!({"id":req["id"],"result":result})))
        });
        let launch = Launch {
            options: Some(SpawnOptions {
                sidebar: true,
                model: Some("gpt-6.2-astra".into()),
                effort: Some("max".into()),
                ..Default::default()
            }),
            harness: codex::ID,
            name: "test-chat".into(),
            directory: "/example".into(),
            full_access: false,
            fork: fork.map(str::to_owned),
            text: "peer task".into(),
            message_id: "spawn-test".into(),
            session_id: "test".into(),
        };
        let recorded = RefCell::new(None);
        let seen = server.seen.clone();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut client = Client::open_with_experimental(&mut server, deadline, true).unwrap();
        assert_eq!(
            prepare(
                &mut client,
                &launch,
                &|t, _| { *recorded.borrow_mut() = Some(t.id.clone()) },
                deadline
            )
            .unwrap(),
            thread
        );
        assert_eq!(recorded.into_inner().as_deref(), Some(thread));
        let calls = seen.lock().unwrap();
        let calls: Vec<_> = calls
            .iter()
            .filter(|r| r["method"].as_str().unwrap().starts_with("thread"))
            .collect();
        assert_eq!(
            calls
                .iter()
                .map(|r| r["method"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "threadSection/list",
                if fork.is_some() {
                    "thread/fork"
                } else {
                    "thread/start"
                },
                "thread/name/set",
                "thread/settings/update",
                "thread/section/move",
                "thread/unsubscribe",
                "thread/loaded/list"
            ]
        );
        assert_eq!(calls[1]["params"]["model"], "gpt-6.2-astra");
        if let Some(source) = fork {
            assert!(calls[1]["params"].get("serviceName").is_none());
            assert_eq!(calls[1]["params"]["threadId"], source);
            assert_eq!(calls[1]["params"]["excludeTurns"], true);
        }
        assert_eq!(
            calls[3]["params"],
            json!({"threadId":thread,"model":"gpt-6.2-astra","effort":"max"})
        );
        assert_eq!(
            calls[4]["params"],
            json!({"threadId":thread,"sectionId":section})
        );
        assert!(!calls.iter().any(|r| r.to_string().contains("peer task")));
    }
}
