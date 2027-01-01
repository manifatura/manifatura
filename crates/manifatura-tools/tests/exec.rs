use std::sync::Arc;
use std::time::Duration;

use manifatura_core::{Agent, Env, Message, Runtime, SessionId, Tool, ToolCx, ToolResult};
use manifatura_testing::ScriptedProvider;
use manifatura_tools::Local;
use manifatura_tools::exec::{Exec, ExecEvent, is_escalation};
use serde_json::{Value, json};

struct Ws {
    env: Arc<dyn Env>,
    exec: Exec,
    tools: Vec<Tool>,
    session: SessionId,
}

impl Ws {
    fn new() -> Self {
        let exec = Exec::new();
        Self {
            env: Arc::new(Local::new(std::env::temp_dir()).unwrap()),
            tools: exec.tools(),
            exec,
            session: SessionId::from("detached"),
        }
    }

    async fn call(&self, name: &str, input: Value) -> ToolResult {
        let tool = self.tools.iter().find(|t| t.name() == name).unwrap();
        let cx = ToolCx::detached("c").with_env(self.env.clone());
        tool.call(input, cx).await.unwrap()
    }

    async fn exec(&self, input: Value) -> String {
        let r = self.call("exec_command", input).await;
        assert!(!r.is_error, "{}", r.output);
        r.output
    }

    async fn stdin(&self, input: Value) -> ToolResult {
        self.call("write_stdin", input).await
    }
}

fn output(report: &str) -> &str {
    report.split_once("Output:\n").unwrap().1
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quick_command_returns_its_output_and_exit_code() {
    let ws = Ws::new();
    let r = ws
        .exec(json!({"cmd": "echo out; echo err >&2; exit 3"}))
        .await;
    assert!(r.starts_with("Chunk ID: "), "{r}");
    assert!(r.contains("Process exited with code 3\n"), "{r}");
    assert!(!r.contains("Original token count"));
    assert_eq!(output(&r), "out\nerr\n");
    assert!(
        ws.exec.processes(&ws.session).is_empty(),
        "a finished command is forgotten"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_child_stays_tracked_after_its_launcher_exits() {
    let ws = Ws::new();
    let pid_file = ws.env.temp_dir().join("background.pid");
    let r = ws
        .exec(json!({
            "cmd": "sleep 30 & echo $! > background.pid",
            "workdir": ws.env.temp_dir(),
            "yield_time_ms": 250,
        }))
        .await;
    assert!(r.contains("Process running with session ID 1\n"), "{r}");
    let pid: u32 = std::fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let r = ws
        .exec(json!({"cmd": format!("kill -0 {pid} && echo alive")}))
        .await;
    assert_eq!(output(&r), "alive\n");
    let jobs = ws.exec.processes(&ws.session);
    assert_eq!((jobs.len(), jobs[0].id, jobs[0].exit), (1, 1, None));
    let mut events = ws.exec.subscribe();
    assert!(ws.exec.kill(&ws.session, 1));
    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(event, ExecEvent::Exited { id: 1, .. }));
    assert!(ws.exec.processes(&ws.session).is_empty());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&state.stdout);
            if state.trim().is_empty() || state.trim_start().starts_with('Z') {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("background child was not stopped");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_returns_once_only_background_children_are_left() {
    let ws = Ws::new();
    let began = std::time::Instant::now();
    let r = ws
        .exec(json!({
            "cmd": "sleep 30 & echo started; exit 3",
            "yield_time_ms": 20000,
        }))
        .await;
    assert!(began.elapsed() < Duration::from_secs(10), "{r}");
    assert!(r.contains("Process running with session ID 1\n"), "{r}");
    assert!(r.contains("The shell exited with code 3;"), "{r}");
    assert_eq!(output(&r), "started\n");
    assert_eq!(ws.exec.processes(&ws.session)[0].exit, None);
    let r = ws.stdin(json!({"session_id": 1, "chars": "\u{3}"})).await;
    assert!(!r.is_error, "{}", r.output);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_children_that_end_at_once_end_the_command() {
    let ws = Ws::new();
    let r = ws
        .exec(json!({"cmd": "(sleep 0.1; echo late) & exit 3"}))
        .await;
    assert!(r.contains("Process exited with code 3\n"), "{r}");
    assert_eq!(output(&r), "late\n");
    assert!(ws.exec.processes(&ws.session).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_poll_returns_when_the_shell_exits_then_waits_for_the_rest() {
    let ws = Ws::new();
    let r = ws
        .exec(json!({
            "cmd": "(sleep 4; echo late) & sleep 1; echo ready",
            "yield_time_ms": 250,
        }))
        .await;
    assert!(!r.contains("The shell exited"), "{r}");
    let r = ws
        .stdin(json!({"session_id": 1, "yield_time_ms": 20000}))
        .await;
    assert!(
        r.output.contains("The shell exited with code 0;"),
        "{}",
        r.output
    );
    assert_eq!(output(&r.output), "ready\n");
    let r = ws
        .stdin(json!({"session_id": 1, "yield_time_ms": 20000}))
        .await;
    assert!(
        r.output.contains("Process exited with code 0\n"),
        "{}",
        r.output
    );
    assert_eq!(output(&r.output), "late\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_command_keeps_running_and_is_polled_to_its_end() {
    let ws = Ws::new();
    let mut events = ws.exec.subscribe();
    let r = ws
        .exec(json!({"cmd": "echo start; sleep 1; echo end", "yield_time_ms": 250}))
        .await;
    assert!(r.contains("Process running with session ID 1\n"), "{r}");
    assert_eq!(output(&r), "start\n");
    let listed = ws.exec.processes(&ws.session);
    assert_eq!((listed.len(), listed[0].exit), (1, None));

    let r = ws.stdin(json!({"session_id": 1})).await;
    assert!(!r.is_error, "{}", r.output);
    assert!(
        r.output.contains("Process exited with code 0"),
        "{}",
        r.output
    );
    assert_eq!(output(&r.output), "end\n", "only the new output");
    assert!(
        ws.stdin(json!({"session_id": 1})).await.is_error,
        "its session ended"
    );

    assert!(matches!(
        events.recv().await.unwrap(),
        ExecEvent::Started { info, .. } if info.id == 1 && !info.background
    ));
    assert!(matches!(
        events.recv().await.unwrap(),
        ExecEvent::Backgrounded { id: 1, .. }
    ));
    assert!(matches!(
        events.recv().await.unwrap(),
        ExecEvent::Exited { id: 1, code: 0, .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_gives_the_commands_kept_and_what_follows() {
    let ws = Ws::new();
    let r = ws
        .exec(json!({"cmd": "sleep 0.5", "yield_time_ms": 250}))
        .await;
    assert!(r.contains("Process running with session ID 1\n"), "{r}");
    ws.exec(json!({"cmd": "exit 0"})).await;
    let (now, mut events) = ws.exec.watch();
    // The quick one was read to its end and forgotten; the slow one runs in the background.
    assert_eq!(now.len(), 1);
    let (session, info) = &now[0];
    assert_eq!((session, &info.root), (&ws.session, &ws.session));
    assert_eq!((info.id, info.background, info.exit), (1, true, None));
    assert!(matches!(
        events.recv().await.unwrap(),
        ExecEvent::Exited { id: 1, code: 0, .. }
    ));
    let (now, _) = ws.exec.watch();
    assert_eq!(
        now[0].1.exit,
        Some(0),
        "kept until the model reads its exit"
    );
    let json = serde_json::to_value(ExecEvent::Backgrounded {
        session: ws.session.clone(),
        id: 1,
    })
    .unwrap();
    assert_eq!(json["type"], "backgrounded");
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_interrupts_and_other_input_needs_a_terminal() {
    let ws = Ws::new();
    ws.exec(json!({"cmd": "sleep 30", "yield_time_ms": 250}))
        .await;
    let r = ws.stdin(json!({"session_id": 1, "chars": "y\n"})).await;
    assert!(r.is_error && r.output.contains("tty: true"), "{}", r.output);
    let r = ws.stdin(json!({"session_id": 1, "chars": "\u{3}"})).await;
    assert!(
        r.output.contains("Process exited with code 130"),
        "{}",
        r.output
    );
}

#[cfg(feature = "pty")]
#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_takes_input() {
    let ws = Ws::new();
    let r = ws
        .exec(json!({"cmd": "read -r line; echo got:$line", "tty": true, "yield_time_ms": 500}))
        .await;
    assert!(r.contains("Process running with session ID 1"), "{r}");
    let r = ws
        .stdin(json!({"session_id": 1, "chars": "hello\n", "yield_time_ms": 2000}))
        .await;
    assert!(!r.is_error, "{}", r.output);
    assert!(r.output.contains("got:hello"), "{}", r.output);
    assert!(!r.output.contains('\x1b'), "escape sequences are stripped");
}

#[tokio::test(flavor = "multi_thread")]
async fn long_output_keeps_its_beginning_and_end() {
    let ws = Ws::new();
    let r = ws
        .exec(json!({"cmd": "seq 1 100000", "max_output_tokens": 100}))
        .await;
    assert!(r.contains("Original token count: "), "{r}");
    let out = output(&r);
    assert!(out.starts_with("1\n2\n3\n"), "{out}");
    assert!(out.contains("tokens truncated"));
    assert!(out.ends_with("99999\n100000\n"), "{out}");
    assert!(out.len() < 600);
}

#[tokio::test(flavor = "multi_thread")]
async fn kill_stops_a_command_and_dropping_exec_stops_the_rest() {
    let ws = Ws::new();
    let mut events = ws.exec.subscribe();
    ws.exec(json!({"cmd": "sleep 30", "yield_time_ms": 250}))
        .await;
    ws.exec(json!({"cmd": "sleep 30", "yield_time_ms": 250}))
        .await;
    assert!(ws.exec.kill(&ws.session, 1));
    assert!(!ws.exec.kill(&ws.session, 1));
    let mut exits = Vec::new();
    let mut next = async || loop {
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Ok(ExecEvent::Exited { id, code, .. })) => return (id, code),
            Ok(Ok(_)) => continue,
            other => panic!("{other:?}"),
        }
    };
    exits.push(next().await);
    drop(ws); // the last handles to the Exec: its tools and itself
    exits.push(next().await);
    assert_eq!(exits, [(1, 137), (2, 137)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_model_hears_of_a_background_exit_before_its_next_call() {
    let exec = Exec::new();
    let p = ScriptedProvider::new()
        .call(
            "exec_command",
            json!({"cmd": "sleep 0.3", "yield_time_ms": 250}),
        )
        .call(
            "exec_command",
            json!({"cmd": "sleep 1", "yield_time_ms": 5000}),
        )
        .text("done");
    let env = Local::new(std::env::temp_dir()).unwrap();
    let rt = Runtime::builder()
        .provider(p.clone())
        .env(env)
        .model("m")
        .build();
    let agent = Agent::new("test").tools(exec.tools()).hooks(exec.hooks());
    let session = rt.session(&agent, SessionId::new());
    session.prompt("go").await.unwrap().wait().await.unwrap();

    let reqs = p.requests();
    assert_eq!(reqs.len(), 3);
    let last = reqs[2]
        .messages
        .iter()
        .map(Message::text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        last.contains("Background command 1 (`sleep 0.3`) exited with code 0"),
        "{last}"
    );
    let second = reqs[1]
        .messages
        .iter()
        .map(Message::text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !second.contains("Background command"),
        "not before it exits"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_caller_can_keep_jobs_alive_through_verification() {
    let exec = Exec::new();
    let env = Local::new(std::env::temp_dir()).unwrap();
    let workdir = env.temp_dir().to_path_buf();
    let id = SessionId::new();
    {
        let provider = ScriptedProvider::new()
            .call(
                "exec_command",
                json!({
                    "cmd": "sleep 30 & echo $! > service.pid",
                    "workdir": workdir,
                    "yield_time_ms": 250,
                }),
            )
            .text("Done");
        let rt = Runtime::builder()
            .provider(provider)
            .env(env)
            .model("m")
            .build();
        let agent = Agent::new("test").tools(exec.tools()).hooks(exec.hooks());
        let session = rt.session(&agent, id.clone());
        session.prompt("start").await.unwrap().wait().await.unwrap();
    }

    let jobs = exec.processes(&id);
    assert_eq!(jobs.len(), 1);
    assert!(jobs[0].background && jobs[0].exit.is_none());
    let pid = std::fs::read_to_string(workdir.join("service.pid")).unwrap();
    let verified = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .status()
        .unwrap();
    assert!(verified.success(), "the caller still owns the job");

    let mut events = exec.subscribe();
    exec.kill_all(&id);
    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(event, ExecEvent::Exited { session, id: 1, .. }
        if session == id));
    assert!(exec.processes(&id).is_empty());
}

/// Whether `pid` runs: a zombie doesn't.
fn runs(pid: u32) -> bool {
    let state = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&state.stdout);
    !state.trim().is_empty() && !state.trim_start().starts_with('Z')
}

async fn stops(pid: u32) -> bool {
    for _ in 0..200 {
        if !runs(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

/// The pid `cmd` writes to `name` in the scratch directory.
fn pid_in(ws: &Ws, name: &str) -> u32 {
    let text = std::fs::read_to_string(ws.env.temp_dir().join(name)).unwrap();
    text.trim().parse().unwrap()
}

#[test]
fn a_released_job_outlives_its_exec_and_the_async_runtime() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (released, kept, group) = rt.block_on(async {
        let ws = Ws::new();
        let dir = ws.env.temp_dir().to_owned();
        for name in ["released", "kept"] {
            let cmd = format!("sleep 30 & echo $! > {name}");
            ws.exec(json!({"cmd": cmd, "workdir": dir})).await;
        }
        let group = ws.exec.processes(&ws.session)[0].pid.unwrap();
        let mut events = ws.exec.subscribe();
        assert!(ws.exec.release(&ws.session, 1).await);
        let event = events.recv().await.unwrap();
        assert!(matches!(event, ExecEvent::Released { id: 1, .. }));

        let left = ws.exec.processes(&ws.session);
        assert_eq!((left.len(), left[0].id), (1, 2), "no longer tracked");
        assert!(!ws.exec.release(&ws.session, 1).await, "released once");
        (pid_in(&ws, "released"), pid_in(&ws, "kept"), group)
    });
    drop(rt);

    let wait = tokio::runtime::Runtime::new().unwrap();
    assert!(wait.block_on(stops(kept)), "one not released still stops");
    assert!(runs(released));
    let killed = std::process::Command::new("kill")
        .args(["--", &format!("-{group}")])
        .status()
        .unwrap();
    assert!(killed.success());
    assert!(wait.block_on(stops(released)), "its pid names its group");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_whose_shell_still_runs_is_not_released() {
    let ws = Ws::new();
    ws.exec(json!({
        "cmd": "echo $$ > shell; sleep 30; echo done",
        "workdir": ws.env.temp_dir(),
        "yield_time_ms": 500,
    }))
    .await;
    assert!(!ws.exec.release(&ws.session, 1).await);
    assert_eq!(ws.exec.processes(&ws.session).len(), 1, "still tracked");
    let pid = pid_in(&ws, "shell");
    drop(ws);
    assert!(stops(pid).await);
}

#[test]
fn escalation_adds_its_fields_only_when_on() {
    let props = |exec: &Exec| exec.tools()[0].spec().input_schema["properties"].clone();
    assert!(props(&Exec::new()).get("sandbox_permissions").is_none());
    let p = props(&Exec::new().escalation(true));
    assert!(p.get("sandbox_permissions").is_some() && p.get("justification").is_some());
    assert!(p.get("cmd").is_some(), "the usual fields stay");

    let escalated = json!({"cmd": "npm i", "sandbox_permissions": "require_escalated"});
    assert!(is_escalation("exec_command", &escalated));
    assert!(!is_escalation("exec_command", &json!({"cmd": "ls"})));
    assert!(!is_escalation("other", &escalated), "only exec_command");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread")]
async fn an_escalated_command_runs_outside_the_sandbox() {
    // Not under /tmp, which the sandbox lets commands write to.
    let base = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("mf-exec-esc-{}", std::process::id()));
    let (dir, outside) = (base.join("ws"), base.join("outside"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let outside = std::fs::canonicalize(outside).unwrap();
    let sandbox = manifatura_sandbox::Sandbox::new(Local::new(&dir).unwrap())
        .unwrap()
        .allow_unsandboxed(true);
    let exec = Exec::new().escalation(true);
    let ws = Ws {
        env: Arc::new(sandbox),
        tools: exec.tools(),
        exec,
        session: SessionId::from("detached"),
    };
    let cmd = format!("echo yes > {}/x.txt", outside.display());

    let r = ws.exec(json!({"cmd": cmd})).await;
    assert!(r.contains("Process exited with code 1"), "{r}");
    assert!(r.contains("require_escalated"), "a hint: {r}");
    let r = ws
        .call(
            "exec_command",
            json!({"cmd": cmd, "sandbox_permissions": "require_escalated"}),
        )
        .await;
    assert!(
        r.is_error && r.output.contains("justification"),
        "{}",
        r.output
    );
    let r = ws
        .exec(json!({
            "cmd": format!("{cmd}; sleep 1"),
            "sandbox_permissions": "require_escalated",
            "justification": "Writes the test file outside the workspace.",
            "yield_time_ms": 250
        }))
        .await;
    assert!(r.contains("session ID 2"), "the failed attempt was 1: {r}");
    assert!(ws.exec.processes(&ws.session)[0].escalated);
    let typing = |chars: &str| json!({"session_id": 2, "chars": chars});
    let escalated = |chars: &str| {
        ws.exec
            .types_into_escalated("write_stdin", &typing(chars), &ws.session)
    };
    assert!(escalated("rm -rf ~\n"));
    assert!(!escalated("\u{3}"));
    assert!(!escalated(""));
    assert!(
        !ws.exec
            .types_into_escalated("exec_command", &typing("ls\n"), &ws.session),
        "only write_stdin"
    );
    let r = ws.stdin(json!({"session_id": 2})).await;
    assert!(
        r.output.contains("Process exited with code 0"),
        "{}",
        r.output
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("x.txt")).unwrap(),
        "yes\n"
    );
    let _ = std::fs::remove_dir_all(base);
}
