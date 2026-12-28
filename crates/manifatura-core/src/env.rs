//! The environment tools act in (flue's narrow sandbox surface). `manifatura-tools` has `Local`;
//! a sandbox, a remote machine or a Wasm host implements [`Env`] itself.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

/// A command to run. Output always goes to files, so long or chatty commands never sit in
/// memory and a backgrounded command keeps a readable log.
#[derive(Clone, Debug, Default)]
pub struct ExecSpec {
    /// Program and arguments; no shell unless the program is one.
    pub argv: Vec<String>,
    /// Defaults to the env's working directory.
    pub cwd: Option<PathBuf>,
    /// Variables added to the environment the env gives commands.
    pub env: Vec<(String, String)>,
    /// Bytes written to the command's standard input, which is then closed. `None`: no input.
    pub stdin: Option<Vec<u8>>,
    /// The file standard output goes to.
    pub stdout: PathBuf,
    /// The file standard error goes to. It may be the same file as `stdout`: both streams
    /// then go to it in the order they are written.
    pub stderr: PathBuf,
    /// Runs the command in a terminal of this size, for programs that need one (prompts,
    /// REPLs, full-screen tools). Everything it prints goes to `stdout`, `stderr` is not
    /// written, and what is typed goes in through [`Process::take_input`]. An env that has no
    /// terminals refuses the spec.
    pub tty: Option<TtySize>,
    /// Runs the command outside the env's sandbox, if it has one. An env with a sandbox does
    /// this only when it was set up to allow it, and an app should ask the user first; an env
    /// without one ignores the flag.
    pub unsandboxed: bool,
}

/// A program that keeps running and is spoken to over its standard input and output, such as an MCP
/// server: what to run, where, and with which variables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpawnSpec {
    /// Program and arguments; no shell unless the program is one.
    pub argv: Vec<String>,
    /// Defaults to the env's working directory.
    pub cwd: Option<PathBuf>,
    /// Variables added to the environment the env gives commands.
    pub env: Vec<(String, String)>,
}

impl SpawnSpec {
    /// Runs `argv`, in the env's working directory, with the environment it gives commands.
    pub fn new<S: Into<String>>(argv: impl IntoIterator<Item = S>) -> Self {
        Self {
            argv: argv.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// Runs it in `cwd`, resolved against the env's working directory.
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Adds `name=value` to its environment.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }
}

/// A program started with [`Env::spawn`]: its standard input, output and error as pipes, and the
/// process, which stops it.
#[non_exhaustive]
pub struct Spawned {
    /// What is written here reaches its standard input.
    pub stdin: std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>,
    /// Its standard output.
    pub stdout: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    /// Its standard error.
    pub stderr: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    /// The running program: [`Process::kill`] stops it.
    pub process: Box<dyn Process>,
}

impl Spawned {
    /// A spawned program, from its pipes and its process.
    pub fn new(
        stdin: impl tokio::io::AsyncWrite + Send + 'static,
        stdout: impl tokio::io::AsyncRead + Send + 'static,
        stderr: impl tokio::io::AsyncRead + Send + 'static,
        process: Box<dyn Process>,
    ) -> Self {
        Self {
            stdin: Box::pin(stdin),
            stdout: Box::pin(stdout),
            stderr: Box::pin(stderr),
            process,
        }
    }
}

impl std::fmt::Debug for Spawned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Spawned")
            .field("pid", &self.process.id())
            .finish_non_exhaustive()
    }
}

/// The size of a terminal, in character cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TtySize {
    /// Rows.
    pub rows: u16,
    /// Columns.
    pub cols: u16,
}

impl TtySize {
    /// A terminal of `rows` by `cols`.
    pub fn new(rows: u16, cols: u16) -> Self {
        Self { rows, cols }
    }
}

/// Input to a running command: what is typed into its terminal.
#[async_trait]
pub trait ProcessInput: Send {
    /// Writes `bytes` (`\u{3}` is Ctrl-C, `\r` is Enter).
    async fn write(&mut self, bytes: &[u8]) -> io::Result<()>;
}

/// A running command. Dropping it stops the command and everything it started, as
/// [`kill`](Self::kill) does.
#[async_trait]
pub trait Process: Send {
    /// The process id, while there is one.
    fn id(&self) -> Option<u32>;
    /// The exit code; a signal `n` is reported as `128 + n`.
    async fn wait(&mut self) -> io::Result<i32>;
    /// Waits for the job, including children the environment still tracks after the
    /// launcher exits. Returns the launcher's exit code. Like `wait`, it can be dropped
    /// and started again. The default waits for the launcher alone.
    async fn wait_job(&mut self) -> io::Result<i32> {
        self.wait().await
    }
    /// Kills the command and everything it started.
    fn kill(&mut self);
    /// Interrupts the command and everything it started, as Ctrl-C would (`SIGINT`). The
    /// default kills it.
    fn interrupt(&mut self) {
        self.kill();
    }
    /// The command's input, for a command started in a terminal ([`ExecSpec::tty`]); handed
    /// out once.
    fn take_input(&mut self) -> Option<Box<dyn ProcessInput>> {
        None
    }
}

/// What a path is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileKind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link, as [`Env::list`] reports one; [`Env::stat`] follows links.
    Symlink,
    /// Anything else: a socket, a device, a pipe.
    Other,
}

/// What [`Env::stat`] reports about a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stat {
    /// What the path is.
    pub kind: FileKind,
    /// Size in bytes.
    pub len: u64,
    /// Modification time in nanoseconds since the Unix epoch.
    pub modified: u128,
}

/// One entry of a directory listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// The entry's file name, without its directory.
    pub name: String,
    /// What the entry is.
    pub kind: FileKind,
}

/// Where tools act: files, commands and a scratch directory. The core and kit reach the
/// outside world only through it, so the same tools run locally, in a sandbox or on a remote
/// host.
///
/// `EnvChecks`, in the `manifatura-testing` crate, checks that an implementation keeps what these
/// docs promise.
#[async_trait]
pub trait Env: Send + Sync {
    /// The workspace root. Relative paths resolve against it.
    fn cwd(&self) -> &Path;
    /// A scratch directory owned by this env (job logs, spilled output).
    fn temp_dir(&self) -> &Path;
    /// A short description for diagnostics, e.g. `local (no sandbox)`.
    fn describe(&self) -> String;

    /// Whether paths of this env can be read through this machine's filesystem directly.
    /// Tools that walk directories in-process (grep, glob) go through [`list`](Self::list)
    /// and [`read`](Self::read) instead when it cannot (a remote env).
    fn is_local(&self) -> bool {
        true
    }

    /// Starts a command; its output goes to the files `spec` names.
    async fn exec(&self, spec: ExecSpec) -> io::Result<Box<dyn Process>>;

    /// Starts a program that keeps running, with its standard input, output and error as pipes: an
    /// MCP server spoken to over stdio. An env with a sandbox runs it in the sandbox. The default
    /// refuses with [`io::ErrorKind::Unsupported`].
    async fn spawn(&self, spec: SpawnSpec) -> io::Result<Spawned> {
        let _ = spec;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this env cannot start a program over pipes",
        ))
    }
    /// The whole file.
    async fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    /// The last `max` bytes of a file, and the file's length. The default reads the whole file;
    /// an env that can seek reads only the end, so a command's huge output costs no memory.
    async fn read_tail(&self, path: &Path, max: u64) -> io::Result<(Vec<u8>, u64)> {
        let mut bytes = self.read(path).await?;
        let len = bytes.len() as u64;
        let start = bytes
            .len()
            .saturating_sub(usize::try_from(max).unwrap_or(usize::MAX));
        bytes.drain(..start);
        Ok((bytes, len))
    }
    /// Up to `max` bytes of a file from byte `offset`, and the file's length: a command's
    /// output read as it grows. The default reads the whole file; an env that can seek reads
    /// only the range.
    async fn read_range(&self, path: &Path, offset: u64, max: u64) -> io::Result<(Vec<u8>, u64)> {
        let bytes = self.read(path).await?;
        let len = bytes.len() as u64;
        let start = offset.min(len) as usize;
        let end = offset.saturating_add(max).min(len) as usize;
        Ok((bytes[start..end].to_vec(), len))
    }
    /// Writes the file, creating parent directories.
    async fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()>;
    /// `None` when the path does not exist. A symbolic link is followed to what it points at.
    async fn stat(&self, path: &Path) -> io::Result<Option<Stat>>;
    /// The entries of a directory, in no particular order. A symbolic link is listed as
    /// [`FileKind::Symlink`], not followed, so a walk does not loop.
    async fn list(&self, path: &Path) -> io::Result<Vec<DirEntry>>;
    /// Removes a file, or a directory with everything in it when `recursive`. A symbolic link
    /// is removed, not what it points at.
    async fn remove(&self, path: &Path, recursive: bool) -> io::Result<()>;

    /// Resolves `path` against [`cwd`](Self::cwd).
    fn resolve(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd().join(path)
        }
    }
}

#[async_trait]
impl<E: Env + ?Sized> Env for Arc<E> {
    fn cwd(&self) -> &Path {
        (**self).cwd()
    }
    fn temp_dir(&self) -> &Path {
        (**self).temp_dir()
    }
    fn describe(&self) -> String {
        (**self).describe()
    }
    fn is_local(&self) -> bool {
        (**self).is_local()
    }
    async fn exec(&self, spec: ExecSpec) -> io::Result<Box<dyn Process>> {
        (**self).exec(spec).await
    }
    async fn spawn(&self, spec: SpawnSpec) -> io::Result<Spawned> {
        (**self).spawn(spec).await
    }
    async fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        (**self).read(path).await
    }
    async fn read_tail(&self, path: &Path, max: u64) -> io::Result<(Vec<u8>, u64)> {
        (**self).read_tail(path, max).await
    }
    async fn read_range(&self, path: &Path, offset: u64, max: u64) -> io::Result<(Vec<u8>, u64)> {
        (**self).read_range(path, offset, max).await
    }
    async fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        (**self).write(path, bytes).await
    }
    async fn stat(&self, path: &Path) -> io::Result<Option<Stat>> {
        (**self).stat(path).await
    }
    async fn list(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        (**self).list(path).await
    }
    async fn remove(&self, path: &Path, recursive: bool) -> io::Result<()> {
        (**self).remove(path, recursive).await
    }
    fn resolve(&self, path: &Path) -> PathBuf {
        (**self).resolve(path)
    }
}

/// Used when no env is configured: every operation fails with a clear message.
pub(crate) struct NoEnv;

fn no_env() -> io::Error {
    io::Error::other("no environment configured (RuntimeBuilder::env)")
}

#[async_trait]
impl Env for NoEnv {
    fn cwd(&self) -> &Path {
        Path::new(".")
    }
    fn temp_dir(&self) -> &Path {
        Path::new(".")
    }
    fn describe(&self) -> String {
        "none".into()
    }
    async fn exec(&self, _: ExecSpec) -> io::Result<Box<dyn Process>> {
        Err(no_env())
    }
    async fn read(&self, _: &Path) -> io::Result<Vec<u8>> {
        Err(no_env())
    }
    async fn write(&self, _: &Path, _: &[u8]) -> io::Result<()> {
        Err(no_env())
    }
    async fn stat(&self, _: &Path) -> io::Result<Option<Stat>> {
        Err(no_env())
    }
    async fn list(&self, _: &Path) -> io::Result<Vec<DirEntry>> {
        Err(no_env())
    }
    async fn remove(&self, _: &Path, _: bool) -> io::Result<()> {
        Err(no_env())
    }
}

pub(crate) fn no_env_arc() -> Arc<dyn Env> {
    Arc::new(NoEnv)
}
