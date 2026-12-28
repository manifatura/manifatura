#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use manifatura_core::{Env, ExecSpec, TtySize};
use manifatura_sandbox::Sandbox;
use manifatura_tools::Local;

struct Ws {
    dir: PathBuf,
    outside: PathBuf,
}

impl Ws {
    fn new(name: &str) -> Self {
        // Not under /tmp, which the sandbox lets commands write to.
        let base = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("mf-sbx-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        Self {
            dir: std::fs::canonicalize(dir).unwrap(),
            outside: std::fs::canonicalize(outside).unwrap(),
        }
    }

    fn sandbox(&self) -> Sandbox<Local> {
        Sandbox::new(Local::new(&self.dir).unwrap()).unwrap()
    }
}

impl Drop for Ws {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.dir.parent().unwrap());
    }
}

/// Runs `script` with bash; its exit code and output.
async fn run(env: &dyn Env, script: &str, unsandboxed: bool) -> (i32, String) {
    let out = env
        .temp_dir()
        .join(format!("out-{}", manifatura_core::new_id()));
    let mut p = env
        .exec(ExecSpec {
            argv: vec!["/bin/bash".into(), "-c".into(), script.into()],
            stdout: out.clone(),
            stderr: out.clone(),
            unsandboxed,
            ..Default::default()
        })
        .await
        .unwrap();
    let code = tokio::time::timeout(Duration::from_secs(20), p.wait())
        .await
        .unwrap()
        .unwrap();
    (
        code,
        String::from_utf8_lossy(&env.read(&out).await.unwrap()).into_owned(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_workspace_commands_inspect_nested_worktrees_without_changing_them() {
    let ws = Ws::new("inspection");
    let env = ws.sandbox();
    let (code, out) = run(&env, "export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1; for repo in one two; do git init -q \"$repo\" && echo before > \"$repo/file\" && git -C \"$repo\" add file && git -C \"$repo\" -c user.name=test -c user.email=test@example.org commit -qm initial || exit 1; done", false).await;
    assert_eq!(code, 0, "{out}");
    let index = std::fs::read(ws.dir.join("two/.git/index")).unwrap();
    let env = env.workspace_writable(false);
    let (code, out) = run(
        &env,
        "git -C one diff --name-status HEAD && git -C two show HEAD:file",
        false,
    )
    .await;
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.lines().last(), Some("before"));
    for cmd in [
        "echo after > two/file",
        "git -C two show HEAD:file > two/.git/index",
        "touch new-file",
    ] {
        assert_ne!(run(&env, cmd, false).await.0, 0);
    }
    assert!(env.write(Path::new("two/file"), b"after").await.is_err());
    assert_eq!(std::fs::read(ws.dir.join("two/file")).unwrap(), b"before\n");
    assert_eq!(std::fs::read(ws.dir.join("two/.git/index")).unwrap(), index);
    assert!(
        env.exec(ExecSpec {
            unsandboxed: true,
            ..Default::default()
        })
        .await
        .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_write_to_the_workspace_only() {
    let ws = Ws::new("write");
    let env = ws.sandbox();
    let (code, out) = run(
        &env,
        "echo hi > a.txt && mkdir -p src && touch src/b.rs && cat a.txt",
        false,
    )
    .await;
    assert_eq!((code, out.as_str()), (0, "hi\n"));
    assert!(ws.dir.join("src/b.rs").exists());

    let (code, out) = run(
        &env,
        &format!("echo no > {}/x.txt", ws.outside.display()),
        false,
    )
    .await;
    assert_ne!(code, 0);
    assert!(
        out.contains("Operation not permitted") || out.contains("Read-only file system"),
        "{out}"
    );
    assert!(!ws.outside.join("x.txt").exists());

    // On Linux a protected name that does not exist yet can be created.
    #[cfg(target_os = "macos")]
    {
        let (code, _) = run(&env, "mkdir .git", false).await;
        assert_ne!(code, 0, ".git may not be created");
    }
    std::fs::create_dir(ws.dir.join(".git")).unwrap();
    let (code, _) = run(&env, "touch .git/HEAD", false).await;
    assert_ne!(code, 0, ".git is read-only");
    let (code, out) = run(&env, "cat /etc/hosts > /dev/null && echo read", false).await;
    assert_eq!(
        (code, out.as_str()),
        (0, "read\n"),
        "reads are not restricted"
    );
    let (code, _) = run(
        &env,
        "echo t > /tmp/mf-sbx-tmp-$$ && rm /tmp/mf-sbx-tmp-$$",
        false,
    )
    .await;
    assert_eq!(code, 0, "/tmp is writable");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_envs_own_writes_follow_the_same_rules() {
    let ws = Ws::new("files");
    let env = ws.sandbox();
    env.write(Path::new("notes/a.md"), b"x").await.unwrap();
    assert!(ws.dir.join("notes/a.md").exists());
    let e = env.write(&ws.outside.join("y"), b"x").await.unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
    let e = env.write(Path::new(".git/config"), b"x").await.unwrap_err();
    assert!(e.to_string().contains("`.git` is read-only"), "{e}");
    let e = env
        .write(Path::new("../outside/z"), b"x")
        .await
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(env.remove(&ws.outside, true).await.is_err());
    assert!(ws.outside.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_refuses_output_files_outside_writable_roots() {
    let ws = Ws::new("exec-out");
    let env = ws.sandbox();
    let ok_out = env.temp_dir().join("ok-out");
    let outside_out = ws.outside.join("leak.txt");
    let err = env
        .exec(ExecSpec {
            argv: vec!["/bin/bash".into(), "-c".into(), "echo hi".into()],
            stdout: outside_out.clone(),
            stderr: ok_out.clone(),
            ..Default::default()
        })
        .await
        .err()
        .expect("stdout outside writable roots must be refused");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(!outside_out.exists());

    let protected_err = ws.dir.join(".git/leak.txt");
    let err = env
        .exec(ExecSpec {
            argv: vec!["/bin/bash".into(), "-c".into(), "echo hi".into()],
            stdout: ok_out,
            stderr: protected_err.clone(),
            ..Default::default()
        })
        .await
        .err()
        .expect("stderr inside protected dir must be refused");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(!protected_err.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_writable_false_blocks_workspace_writes_but_allows_extra_writable() {
    let ws = Ws::new("ro-ws");
    std::fs::write(ws.dir.join("keep.txt"), "hello").unwrap();
    let extra = ws.outside.join("cache");
    std::fs::create_dir_all(&extra).unwrap();
    let env = ws.sandbox().workspace_writable(false).writable(&extra);

    // Commands can read the workspace, write to extra writable dirs, and cannot write to workspace.
    let (code, out) = run(&env, "cat keep.txt", false).await;
    assert_eq!(code, 0, "{out}");
    assert_eq!(out, "hello");

    let (code, _) = run(&env, "echo nope > new.txt", false).await;
    assert_ne!(code, 0, "workspace write must fail");
    assert!(!ws.dir.join("new.txt").exists());

    let cache_file = extra.join("item.txt");
    let (code, out) = run(
        &env,
        &format!("echo ok > '{}'", cache_file.display()),
        false,
    )
    .await;
    assert_eq!(code, 0, "{out}");
    assert_eq!(std::fs::read_to_string(&cache_file).unwrap(), "ok\n");

    // Env's own writes follow the same rules.
    assert!(env.write(Path::new("direct.txt"), b"x").await.is_err());
    assert!(!ws.dir.join("direct.txt").exists());
    env.write(&extra.join("direct.txt"), b"ok").await.unwrap();
    assert_eq!(
        std::fs::read_to_string(extra.join("direct.txt")).unwrap(),
        "ok"
    );
    assert!(env.describe().contains("read-only workspace"));
}

#[tokio::test(flavor = "multi_thread")]
async fn unsandboxed_commands_need_permission() {
    let ws = Ws::new("escalate");
    let script = format!("echo yes > {}/x.txt", ws.outside.display());
    let env = ws.sandbox();
    let out = env.temp_dir().join("o");
    let refused = env
        .exec(ExecSpec {
            argv: vec!["/bin/bash".into(), "-c".into(), script.clone()],
            stdout: out.clone(),
            stderr: out,
            unsandboxed: true,
            ..Default::default()
        })
        .await;
    assert_eq!(
        refused.err().unwrap().kind(),
        std::io::ErrorKind::PermissionDenied
    );

    let env = ws.sandbox().allow_unsandboxed(true);
    let (code, _) = run(&env, &script, true).await;
    assert_eq!(code, 0);
    assert!(ws.outside.join("x.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn localhost_works_without_the_network() {
    let ws = Ws::new("net");
    let env = ws.sandbox();
    // A server on a loopback port and a client to it, both in the sandbox.
    let script = r#"python3 - <<'PY'
import socket
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen(1)
c = socket.create_connection(s.getsockname(), timeout=5)
a, _ = s.accept(); c.sendall(b"ok"); print(a.recv(2).decode())
PY"#;
    let (code, out) = run(&env, script, false).await;
    assert_eq!((code, out.trim()), (0, "ok"), "{out}");
    let (code, out) = run(
        &env,
        "python3 -c 'import socket; socket.create_connection((\"1.1.1.1\", 53), timeout=3)'",
        false,
    )
    .await;
    assert_ne!(code, 0, "{out}");
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn a_second_seatbelt_command_can_reach_a_background_service() {
    let ws = Ws::new("background-net");
    let env = ws.sandbox();
    let out = env.temp_dir().join("server-out");
    let script = r#"python3 - <<'PY' &
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
s.listen(1)
with open("port", "w") as f:
    print(s.getsockname()[1], file=f)
while True:
    c, _ = s.accept()
    with c:
        c.sendall(b"ok")
PY
"#;
    let mut process = env
        .exec(ExecSpec {
            argv: vec!["/bin/bash".into(), "-c".into(), script.into()],
            stdout: out.clone(),
            stderr: out,
            ..Default::default()
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !std::fs::read_to_string(ws.dir.join("port"))
            .is_ok_and(|value| value.trim().parse::<u16>().is_ok())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("server did not start");
    assert_eq!(process.wait().await.unwrap(), 0);
    let client = r#"python3 -c 'import socket; print(socket.create_connection(("127.0.0.1", int(open("port").read())), timeout=2).recv(2).decode())'"#;
    let (code, output) = run(&env, client, false).await;
    assert_eq!((code, output.trim()), (0, "ok"), "{output}");
    process.kill();
    tokio::time::timeout(Duration::from_secs(5), async {
        while run(&env, client, false).await.0 == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("server still reachable after stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_work_in_the_sandbox() {
    let ws = Ws::new("tty");
    let env = ws.sandbox();
    let out = env.temp_dir().join("tty-out");
    let mut p = env
        .exec(ExecSpec {
            argv: vec![
                "/bin/bash".into(),
                "-c".into(),
                "tty; test -t 0 && echo interactive".into(),
            ],
            stdout: out.clone(),
            stderr: out.clone(),
            tty: Some(TtySize::new(24, 80)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(p.wait().await.unwrap(), 0);
    let text = String::from_utf8_lossy(&env.read(&out).await.unwrap()).into_owned();
    assert!(
        text.contains("/dev/") && text.contains("interactive"),
        "{text}"
    );
}

#[tokio::test]
async fn a_spawned_program_runs_in_the_sandbox() {
    use manifatura_core::SpawnSpec;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let ws = Ws::new("spawn");
    let env = ws.sandbox();
    let script = format!(
        "echo yes > in.txt && echo inside ok; echo no > {}/x.txt 2>/dev/null || echo outside refused",
        ws.outside.display()
    );
    let spawned = env
        .spawn(SpawnSpec::new(["/bin/bash", "-c", script.as_str()]))
        .await
        .unwrap();
    let mut process = spawned.process;
    let mut out = BufReader::new(spawned.stdout).lines();
    let mut lines = Vec::new();
    while let Some(line) = out.next_line().await.unwrap() {
        lines.push(line);
    }
    let _ = process.wait().await;
    assert_eq!(lines, ["inside ok", "outside refused"]);
    assert!(ws.dir.join("in.txt").exists());
    assert!(!ws.outside.join("x.txt").exists());
}
