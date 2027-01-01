# Environments

Tools never touch the filesystem or start processes themselves. They go through an `Env`: read, write, list and remove files, and run commands. The env decides where that happens. `tools::Local` is this machine; `sandbox::Sandbox` wraps an env so its commands run in a sandbox; a container, a VM or a remote host is an `Env` of your own. The tools do not change.

The runtime has one env (`RuntimeBuilder::env`), and an agent can have its own (`Agent::env`); a session another one started acts in its parent's env unless its agent sets one. A tool reaches it as `cx.env()`. The [tools guide](tools.md#environments) covers `Local` and `Sandbox`.

This guide is about writing an env. The running example is [`examples/container-env.rs`](../examples/container-env.rs): a `Container` that works in a running Docker container through the `docker` CLI. `read`, `grep`, `glob`, `apply_patch`, `exec_command` and `write_stdin` all work in it unchanged:

```rust
let container = Container::start("debian:stable-slim").await?;
let exec = Exec::new().shell("/bin/bash");
let agent = Agent::new("You are a coding agent working in a Linux container.")
    .tools(tools::file_tools())
    .tools(exec.tools())
    .hooks(exec.hooks());
let rt = Runtime::builder().provider(providers::from_env()?).env(container).build();
```

```sh
MANIFATURA_MODEL=llamacpp/qwen3.5-9b cargo run --example container-env
CONTAINER=my-dev-box cargo run --example container-env -- "What is in the workspace?"
```

## The trait

```rust
#[async_trait]
pub trait Env: Send + Sync {
    fn cwd(&self) -> &Path;
    fn temp_dir(&self) -> &Path;
    fn describe(&self) -> String;
    fn is_local(&self) -> bool { true }

    async fn exec(&self, spec: ExecSpec) -> io::Result<Box<dyn Process>>;
    async fn spawn(&self, spec: SpawnSpec) -> io::Result<Spawned> { /* Unsupported */ }

    async fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    async fn read_tail(&self, path: &Path, max: u64) -> io::Result<(Vec<u8>, u64)> { /* via read */ }
    async fn read_range(&self, path: &Path, offset: u64, max: u64) -> io::Result<(Vec<u8>, u64)> { /* via read */ }
    async fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()>;
    async fn stat(&self, path: &Path) -> io::Result<Option<Stat>>;
    async fn list(&self, path: &Path) -> io::Result<Vec<DirEntry>>;
    async fn remove(&self, path: &Path, recursive: bool) -> io::Result<()>;

    fn resolve(&self, path: &Path) -> PathBuf { /* against cwd */ }
}
```

Implement it with `manifatura::async_trait`. `Arc<E>` is an `Env` too, so an app can keep a handle to the env it gives the runtime.

## Paths

Every path is the env's, not this machine's. `/workspace/src/main.rs` means that file in the container.

- `cwd()` is the workspace: relative paths resolve against it. The container's is `/workspace`.
- `resolve(path)` joins a relative path to `cwd()`. The default is usually right. Call it on every path you are given before you use it: the tools pass relative paths as the model wrote them.
- `temp_dir()` is a scratch directory the env owns. `exec_command` keeps each command's output in it, under `exec/`. The container's is a `mktemp -d` in its `/tmp`, made when it starts.
- `is_local()` says whether the env's paths can be read through this machine's filesystem. `grep` and `glob` walk a local env in-process; for an env that is not local they walk it through `list`, `stat` and `read`, skip `.git`, `node_modules`, `target`, `__pycache__` and `.venv`, and stop sooner, since each call is a round trip. The container returns `false`.

The env decides how far paths reach. `Local` lets a path leave the workspace; isolation is the env's job, and the container's boundary is the container.

## Files

| Method | Does | When the path is missing |
| --- | --- | --- |
| `read` | The whole file. | `NotFound` |
| `read_range(path, offset, max)` | Up to `max` bytes from `offset`, and the file's length. Past the end is empty, not an error. | `NotFound` |
| `read_tail(path, max)` | The last `max` bytes, and the file's length. | `NotFound` |
| `write` | Writes the file, replacing it, and creates its parent directories. | Creates it |
| `stat` | Kind, length and modification time (nanoseconds since the epoch), following links. | `Ok(None)` |
| `list` | A directory's entries, in any order, with links reported as `Symlink`. | `NotFound` |
| `remove(path, recursive)` | A file, an empty directory, or a directory and everything in it when `recursive`. | `NotFound` |

Return the `io::ErrorKind` that says what went wrong. The tools look at it: `NotFound` from `stat` means "does not exist" and must be `Ok(None)` instead; `read` and `apply_patch` call `stat` first and tell the model "file not found" with a hint. `IsADirectory`, `NotADirectory` and `PermissionDenied` are worth reporting as themselves too; anything else can be `io::Error::other` with a message the model can act on, because the message is what it sees.

Files may be binary. Move bytes, not strings.

The container runs a short `sh` script per call through `docker exec`. Paths go in as arguments (`$1`, `$2`), never pasted into the script, so no quoting can go wrong. Each script checks the path first and exits with a code of its own, which becomes the error kind:

```rust
const READ: &str = r#"[ -e "$1" ] || exit 10; [ -d "$1" ] && exit 11; exec cat -- "$1""#;
const STAT: &str = r#"[ -e "$1" ] || exit 10; exec stat -L -c '%F|%s|%.9Y' -- "$1""#;
const LIST: &str = r#"[ -e "$1" ] || exit 10; [ -d "$1" ] || exit 12
exec find -H "$1" -mindepth 1 -maxdepth 1 -printf '%y%f\0'"#;
```

```rust
match out.status.code() {
    Some(0) => Ok(out.stdout),
    Some(NOT_FOUND) => Err(io::Error::new(io::ErrorKind::NotFound, format!("{path}: no such file or directory"))),
    Some(IS_DIR) => Err(io::Error::new(io::ErrorKind::IsADirectory, format!("{path}: is a directory"))),
    // …
}
```

`docker exec` without a terminal passes bytes through untouched, so `cat` reads and writes binary files as they are; no base64 is needed. `write` sends the bytes on the script's standard input.

### Reading part of a file

`read_range` and `read_tail` have defaults that read the whole file and cut it. That is correct but slow for a large file far away. `exec_command` reads a command's output with `stat` and `read_range` every time it reports, so an env on another machine should implement both to send only the piece. The container prints the length, then the bytes, with `wc -c` and `tail -c | head -c`.

## Commands

`exec(spec)` starts a command and returns a `Process` straight away. The command runs until it exits or is stopped; `exec` does not wait for it.

| `ExecSpec` field | Meaning |
| --- | --- |
| `argv` | Program and arguments. No shell unless the program is one: `exec_command` runs `["/bin/bash", "-c", cmd]`. |
| `cwd` | The directory to run in, resolved against `cwd()`; `None` is `cwd()`. |
| `env` | Variables added to what the env gives every command. |
| `stdin` | Bytes written to standard input, which is then closed. `None`: no input (end of file at once). |
| `stdout`, `stderr` | Files in the env the output goes to, created or truncated. They may be the same file: both streams then go to it in the order they are written. |
| `tty` | Run in a terminal of this size. An env without terminals returns `ErrorKind::Unsupported`. |
| `unsandboxed` | Run outside the env's sandbox. An env without a sandbox ignores it. |

Output goes to files, in the env, never through memory: a command that prints gigabytes costs disk, not RAM, and output stays readable while the command runs and after the app has gone. `exec_command` gives each command a directory under `temp_dir()/exec/`, writes the command line there, points `stdout` and `stderr` at one `output` file in it, and reads that file as it grows.

`Process::wait` returns the exit code. A command killed by signal `n` is `128 + n`, as a shell reports it: 137 for `SIGKILL`, 130 for `SIGINT`.

A program that is not found, or a `cwd` that does not exist, may fail in `exec` (an `io::Error`, as `Local` does) or as the command's exit code with a message in its output (as a shell would, and as the container does). Either reaches the model.

### Running a command in the container

The container runs every command under a small wrapper script:

```sh
pgid=$1 dir=$2 out=$3 err=$4; shift 4
if [ "$out" = "$err" ]; then exec 4>"$out" 5>&4; else exec 4>"$out" 5>"$err"; fi
cd -- "$dir" 2>&5 || exit 1
setsid -w sh -c 'echo $$ > "$0" && exec "$@"' "$pgid" "$@" >&4 2>&5 4>&- 5>&-
code=$?
rm -f -- "$pgid"
exit $code
```

```text
docker exec --interactive --env TMPDIR=… --env NAME=value <id> sh -c '<wrapper>' sh <pgid file> <dir> <stdout> <stderr> <argv…>
```

- The output files are opened by the wrapper, inside the container, so output never crosses to this machine. When `stdout` and `stderr` are the same path, fd 5 is a copy of fd 4, one open file, so the streams interleave as they would in a terminal.
- `argv` is passed as arguments, and `"$@"` runs it as it is, with no quoting.
- Standard input is the `docker exec` client's. With `ExecSpec::stdin` set, the client writes it and closes the pipe; otherwise the client's input is `/dev/null`.
- `setsid` makes the command the leader of a new process group and session, and the inner `sh` writes its pid, which is the group's id, to a file in `temp_dir()` before it `exec`s the command. That file is what stopping the command uses (below).
- The command runs in the foreground of the wrapper. In the background (`&`) a non-interactive shell would start it with `SIGINT` ignored, and Ctrl-C could not interrupt it.
- The wrapper exits with the command's code, `128 + n` for a signal, and `docker exec` exits with the wrapper's, which `wait` returns.

## Stopping a command

`Process::kill` stops the command and everything it started. `Process::interrupt` sends what Ctrl-C would (`SIGINT`) to all of it; its default kills. `exec_command` calls them:

- When a turn is aborted (`turn.abort()`, or the turn's `Abort` from elsewhere) while `exec_command` waits on a command, the command is killed and the tool returns "aborted; the command was killed".
- `write_stdin` with `"\u0003"` interrupts a command running in the background.
- Dropping the last handle to an `Exec` kills every command it started, but for the jobs it let go of with `Exec::release`.

Dropping a `Process` stops the command and everything it started, as `kill` does, so a tool whose work is abandoned (an abort past `abort_grace`, a runtime shutting down) leaves nothing running.

`exec_command` waits for the launcher with `Process::wait`, then for the job with `Process::wait_job`, which defaults to `Process::wait`: once `wait` has returned, waiting again must give the same exit code. When the last command handle is removed, it calls `kill` and waits for the launcher with `Process::wait`. Both waits must be safe to cancel and restart. `kill` and `interrupt` are not `async`: they start the stop and return.

"Everything it started" matters. `bash -c 'npm run dev'` starts a shell, npm and a node server; killing only the shell leaves the server running. `Local` starts each command as a process group and signals the group.

For a non-terminal `Local` command, `wait_job` keeps the command tracked while children remain in the process group, even after the launcher exits. The job reports the launcher's exit code when the group is gone. A background child does not outlive the owning `Exec` unless the app releases it. Programs that leave the process group are not tracked by this mechanism.

An app that needs to check a running service after an agent turn can retain a clone of `Exec`.
Wait for the turn, perform the check in the same environment, then call `Exec::kill_all` for
the session while the async runtime is still running. The app must keep the service's
environment alive through the check.

An app that exits after a turn, and should leave behind the server the turn was asked to start, calls `Exec::release` for it while the async runtime is still running. That works for what a command put in the background (`server &`), once its shell has exited; a command whose shell still runs is not released, and stops with the `Exec`. A released job is no longer tracked, so take its `ProcessInfo` first: with `Local`, `kill -- -<pid>` stops it. The environment has to let a job run on without the app: bubblewrap's sandbox stops everything as soon as the shell exits, so nothing is left there to release.

The container cannot use the `docker exec` client for this. Killing the client stops the client: the command in the container keeps running. Docker gives no way to signal a process started by `docker exec`. So the wrapper records the process group's id, and `kill` signals the group from a second `docker exec`:

```sh
i=0
while [ ! -s "$1" ]; do
  i=$((i + 1)); [ $i -gt 50 ] && exit 0
  sleep 0.1
done
kill -s "$2" -- "-$(cat -- "$1")"
```

```rust
fn signal(&self, signal: &str) {
    if self.exit.is_some() {
        return; // Already exited: its group id may belong to something else now.
    }
    let mut cmd = std::process::Command::new("docker");
    cmd.args(["exec", &self.container, "sh", "-c", SIGNAL, "sh", &self.pgid, signal]);
    std::thread::spawn(move || cmd.status());
}
```

The loop covers a command stopped as it starts, before it has written the file. The group's processes die, the wrapper's `setsid -w` returns `128 + n`, the client exits with it, and `wait` returns. The container is started with `--init`, so the processes a killed command leaves are reaped instead of lingering as zombies.

The pid is the container's, so `Process::id` returns `None`.

## Other methods

- `describe()` is a short line for diagnostics and logs: `local (no sandbox)`, `docker container 9260744726fa`.
- `spawn(spec)` starts a long-running program with pipes for its standard input and output: an MCP server run with `McpServer::start_in(name, config, env)`. The default returns `Unsupported`; the container leaves it so.

## The shell

`Exec::new` picks `/bin/bash` when this machine has it and `/bin/sh` otherwise. It looks at this machine, not the env. Name the env's shell when they differ: `Exec::new().shell("/bin/bash")`.

## The environment of a command

`Local` gives commands the core variables of this process by default, never its secrets unless named; `Local::inherit_env` and `exclude_env` widen or narrow that. A container or remote host has an environment of its own, and its commands get that, plus `ExecSpec::env`. The container also sets `TMPDIR` to its scratch directory.

The container passes variables as `docker exec --env NAME=value`, so their values show in this machine's process list while the command starts. A secret belongs in the container's own environment (`docker run --env`), not in `ExecSpec::env`.

## Many sessions, one runtime

One runtime can run many sessions, each acting in an env of its own: a VM per task, a worktree per worker, a container per user. A session's tools act in its agent's env, or in the runtime's when the agent has none.

```rust
let rt = Runtime::builder().provider(models).store(store).build(); // no env
let base = Agent::new(INSTRUCTIONS).tools(tools).hooks(policy);

let agent = base.clone().env(VsockEnv::connect(task.vm).await?);
let session = rt.session(&agent, task.session_id());
```

- **An agent per session.** Agents are cheap to clone, and `.env(…)` on a clone leaves the original alone.
- **Leave the runtime's env unset in a server.** It is then `NoEnv`, which refuses every file and command operation, so an agent built without an env is refused instead of working on the host.
- **Subagents** work where the function that builds them says ([child agents](child-agents.md#defining-subagents)): in the parent's env when it starts from the parent's agent, as a fork or a definition does; in its own agent's otherwise.
- **A session opened again keeps its first agent.** `Runtime::session` on an id already open returns that session, with the agent and env it was opened with. To change a session's env, close every handle to it and open it again.
- **MCP servers** started with `McpServer::start_in` run through the env given (`Env::spawn`): give the session's, so they run where its tools do.
- **`web_fetch` runs in the app's process,** not in the env: leave it out, or ask about its hosts with `Authorize` hooks.
- **`Exec` and `Approvals`** are shared by sessions and keep their state per session; an approval request names the top-level session its subagent came from (`root`), so a client can show a task's questions together.

## Testing an env

Test the env directly, then the tools through it, with a scripted model.

To test tools, hooks or an app without a disk, `manifatura::testing::MemoryEnv` (the `testing` feature) keeps files in memory: `MemoryEnv::new("/repo").file("src/main.rs", "fn main() {}")`. It runs no commands, and `fail(op, path, kind)` makes one operation on one path fail, to see what a tool does then.

`manifatura::testing::ScriptedProvider` (the `testing` feature) plays the model: each step calls the tools you list, and the test checks what came back. The container's tests write a file with `apply_patch`, read it, `grep` and `glob` for it, run a command with `exec_command` and check its output and exit code, leave one running and interrupt it with `write_stdin`, and abort a turn while a command runs:

```rust
let p = ScriptedProvider::new()
    .call("apply_patch", json!({ "input": patch }))
    .call("read", json!({ "path": "notes/hello.txt" }))
    .call("grep", json!({ "pattern": "second" }))
    .call("exec_command", json!({ "cmd": "cat notes/hello.txt; exit 3" }))
    .call("exec_command", json!({ "cmd": "sleep 75", "yield_time_ms": 250 }))
    .call("write_stdin", json!({ "session_id": 2, "chars": "\u{3}", "yield_time_ms": 10000 }))
    .text("done");
let rt = Runtime::builder().provider(p).env(container.clone()).build();
```

`manifatura::testing::EnvChecks` checks an env against everything the `Env` docs promise, in one test. It gives each check a fresh env, runs them all, and reports every failure by name:

```rust
#[tokio::test]
async fn keeps_the_env_contract() {
    EnvChecks::new(|| async { Fresh::new(Container::start(IMAGE).await.unwrap()) })
        .without_tty()
        .without_spawn()
        .run()
        .await
        .assert_passed();
}
```

`Fresh::new(env).keep(guard)` keeps a temporary directory or a VM alive until the check ends. What the env doesn't offer is turned off, and the checks then expect a refusal: `without_commands`, `without_tty`, `without_spawn` and `without_symlinks`. The checks cover:

- Paths: relative ones resolve against `cwd`, `temp_dir` can be written, and a local env's files are on this machine.
- Files: bytes round-trip, writes create parents, `stat` of a missing path is `Ok(None)` and `read`, `list` and `remove` of one are `NotFound`, and a directory with entries is removed only with `recursive`.
- `read_tail` and `read_range`.
- Commands: argv without a shell, exit codes, `stdout` and `stderr` apart or as one file in order, standard input, `cwd` and variables, `kill` of a command and what it started (checked by a file its child would write later, not by the exit code), `kill` right after `exec`, a dropped process, and `interrupt` as `128 + 2`. They run `sh`, `printf`, `cat`, `sleep` and `ln`.
- Terminals, `spawn`, and links: `list` reports a link, `stat` and `read` follow it, and `remove` takes the link, not its target.

`Local`, `Sandbox<Local>`, `MemoryEnv` and the container pass them.

The container's tests need Docker. Without it they pass without doing anything, unless `MANIFATURA_DOCKER_TESTS=1` says Docker must be there; CI sets it on Linux, where runners have Docker:

```sh
cargo test -p manifatura-examples --example container-env
```

## What the container leaves out

It is an example, kept short. A real one would add:

- Terminals: `docker exec --tty` for `ExecSpec::tty`, with `Process::take_input` writing to it.
- `spawn`, for MCP servers in the container.
- Fewer round trips: every call is one `docker exec`, about as slow as starting a process. A long-lived helper in the container, or the Docker API over its socket, would be faster.
- Images without GNU tools: BusyBox (Alpine) has no `stat -c '%.9Y'`, no `find -printf` and no `setsid -w`.
