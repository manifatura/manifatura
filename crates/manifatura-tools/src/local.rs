//! [`Local`], the environment on this machine: no isolation; commands run as the current user. By default child
//! processes get only the core variables (`PATH HOME USER LANG LC_ALL TERM`), `TMPDIR` set to the env's scratch
//! directory, and variables named explicitly; [`Inherit`] widens or narrows what they start from.
//!
//! Other environments (a sandbox, a remote machine, a Wasm host) implement
//! [`Env`] themselves.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use manifatura_core::{DirEntry, Env, ExecSpec, FileKind, Process, SpawnSpec, Spawned, Stat};
use tokio::io::AsyncWriteExt;

const CORE_VARS: &[&str] = &["PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM"];

/// Which of this process's variables commands start from, before [`Local::pass_env`] adds to them and
/// [`Local::exclude_env`] takes away.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Inherit {
    /// All of them.
    All,
    /// `PATH HOME USER LANG LC_ALL TERM`.
    #[default]
    Core,
    /// None.
    None,
}

/// An env without isolation.
pub struct Local {
    cwd: PathBuf,
    temp: PathBuf,
    inherit: Inherit,
    pass: Vec<String>,
    exclude: Vec<String>,
    set: Vec<(String, String)>,
}

/// Names the variables set for commands, not their values, which can be secrets.
impl std::fmt::Debug for Local {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let set: Vec<&str> = self.set.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("Local")
            .field("cwd", &self.cwd)
            .field("inherit", &self.inherit)
            .field("pass", &self.pass)
            .field("exclude", &self.exclude)
            .field("set", &set)
            .finish_non_exhaustive()
    }
}

impl Local {
    /// Uses `cwd` (canonicalised) as the workspace and creates a private scratch directory
    /// under the system temp dir.
    pub fn new(cwd: impl AsRef<Path>) -> io::Result<Self> {
        let cwd = std::fs::canonicalize(cwd)?;
        let temp = std::env::temp_dir().join(format!(
            "mf-{}-{}",
            std::process::id(),
            &manifatura_core::new_id()[..6]
        ));
        std::fs::create_dir_all(&temp)?;
        Ok(Self {
            cwd,
            temp: std::fs::canonicalize(temp)?,
            inherit: Inherit::default(),
            pass: Vec::new(),
            exclude: Vec::new(),
            set: Vec::new(),
        })
    }

    /// Which of this process's variables commands start from: [`Inherit::Core`] unless set.
    pub fn inherit_env(mut self, inherit: Inherit) -> Self {
        self.inherit = inherit;
        self
    }

    /// Passes more of this process's variables to commands: a name, or a pattern where `*` matches any run of
    /// characters (`UV_INDEX_*`).
    pub fn pass_env(mut self, pattern: impl Into<String>) -> Self {
        self.pass.push(pattern.into());
        self
    }

    /// Keeps this process's variables that match `pattern` (a name, or `*` for any run of characters) from
    /// commands, whether inherited or passed. What [`Local::set_env`] sets is not affected.
    pub fn exclude_env(mut self, pattern: impl Into<String>) -> Self {
        self.exclude.push(pattern.into());
        self
    }

    /// Sets a variable for every command.
    pub fn set_env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.set.push((name.into(), value.into()));
        self
    }

    /// Where a command runs.
    fn workdir(&self, spec: &ExecSpec) -> PathBuf {
        self.dir(spec.cwd.as_deref())
    }

    fn dir(&self, cwd: Option<&Path>) -> PathBuf {
        cwd.map(|c| self.resolve(c))
            .unwrap_or_else(|| self.cwd.clone())
    }

    fn vars(&self, spec: &ExecSpec) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        self.environment(&spec.env)
    }

    /// A program's whole environment: what it inherits and is passed, less what is excluded, then the scratch
    /// `TMPDIR`, then what the env and the program set.
    fn environment(
        &self,
        extra: &[(String, String)],
    ) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        let any = |patterns: &[String], name: &str| patterns.iter().any(|p| matches(p, name));
        let mut vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
            .filter(|(k, _)| {
                // A name that is not UTF-8 cannot match a pattern; only `All` passes it on.
                let Some(name) = k.to_str() else {
                    return self.inherit == Inherit::All && self.exclude.is_empty();
                };
                let inherited = match self.inherit {
                    Inherit::All => true,
                    Inherit::Core => CORE_VARS.contains(&name),
                    Inherit::None => false,
                };
                // The env's scratch directory takes the place of this process's.
                name != "TMPDIR"
                    && (inherited || any(&self.pass, name))
                    && !any(&self.exclude, name)
            })
            .collect();
        vars.push(("TMPDIR".into(), self.temp.clone().into()));
        for (k, v) in self.set.iter().chain(extra) {
            vars.push((k.into(), v.into()));
        }
        vars
    }

    fn command(
        &self,
        program: &std::ffi::OsStr,
        args: &[std::ffi::OsString],
        spec: &ExecSpec,
    ) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args)
            .current_dir(self.workdir(spec))
            .env_clear()
            .envs(self.vars(spec));
        #[cfg(unix)]
        cmd.process_group(0);
        cmd
    }

    async fn spawn(
        &self,
        mut cmd: tokio::process::Command,
        spec: ExecSpec,
    ) -> io::Result<Box<dyn Process>> {
        let stdout = std::fs::File::create(&spec.stdout)?;
        // The same file for both: one handle, so the streams interleave instead of
        // overwriting each other.
        let stderr = if spec.stderr == spec.stdout {
            stdout.try_clone()?
        } else {
            std::fs::File::create(&spec.stderr)?
        };
        cmd.stdout(stdout)
            .stderr(stderr)
            .stdin(if spec.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        let mut child = cmd.spawn()?;
        if let (Some(input), Some(mut pipe)) = (spec.stdin, child.stdin.take()) {
            // A command may exit without reading its input; that is not an error here.
            tokio::spawn(async move {
                let _ = pipe.write_all(&input).await;
            });
        }
        let pgid = child.id();
        Ok(Box::new(LocalProcess { child, pgid }))
    }
}

/// Whether `name` matches `pattern`, where `*` matches any run of characters.
fn matches(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let mut parts: Vec<&str> = parts.collect();
    let Some(last) = parts.pop() else {
        return rest.is_empty();
    };
    for part in parts {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

struct LocalProcess {
    child: tokio::process::Child,
    pgid: Option<u32>,
}

#[async_trait]
impl Process for LocalProcess {
    fn id(&self) -> Option<u32> {
        self.pgid
    }

    async fn wait(&mut self) -> io::Result<i32> {
        let status = self.child.wait().await?;
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(sig) = status.signal() {
                return Ok(128 + sig);
            }
        }
        Ok(status.code().unwrap_or(-1))
    }

    async fn wait_job(&mut self) -> io::Result<i32> {
        let code = self.wait().await?;
        while let Some(pgid) = self.pgid {
            // SAFETY: signal 0 checks for a process group without sending a signal.
            if unsafe { libc::kill(-(pgid as i32), 0) } == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                self.pgid = None;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Ok(code)
    }

    fn kill(&mut self) {
        signal_group(self.pgid.take(), libc::SIGKILL);
        let _ = self.child.start_kill();
    }

    fn interrupt(&mut self) {
        signal_group(self.pgid, libc::SIGINT);
    }
}

/// A dropped process stops, with everything it started, as [`Process::kill`] stops it.
impl Drop for LocalProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Sends `sig` to the process group `pgid` leads.
pub(crate) fn signal_group(pgid: Option<u32>, sig: libc::c_int) {
    if let Some(pgid) = pgid {
        // SAFETY: plain syscall; a negative pid addresses the whole process group.
        unsafe {
            libc::kill(-(pgid as i32), sig);
        }
    }
}

fn stat_of(m: &std::fs::Metadata) -> Stat {
    let kind = if m.is_symlink() {
        FileKind::Symlink
    } else if m.is_dir() {
        FileKind::Dir
    } else if m.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    };
    Stat {
        kind,
        len: m.len(),
        modified: m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    }
}

#[async_trait]
impl Env for Local {
    fn cwd(&self) -> &Path {
        &self.cwd
    }

    fn temp_dir(&self) -> &Path {
        &self.temp
    }

    fn describe(&self) -> String {
        "local (no sandbox)".into()
    }

    async fn exec(&self, spec: ExecSpec) -> io::Result<Box<dyn Process>> {
        if let Some(size) = spec.tty {
            #[cfg(feature = "pty")]
            return crate::pty::spawn(&spec, size, self.workdir(&spec), self.vars(&spec));
            #[cfg(not(feature = "pty"))]
            {
                let _ = size;
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "terminals need manifatura-tools' `pty` feature",
                ));
            }
        }
        let (program, args) = split_argv(&spec)?;
        let cmd = self.command(program.as_ref(), &args, &spec);
        self.spawn(cmd, spec).await
    }

    async fn spawn(&self, spec: SpawnSpec) -> io::Result<Spawned> {
        let (program, args) = spec
            .argv
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty argv"))?;
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args)
            .current_dir(self.dir(spec.cwd.as_deref()))
            .env_clear()
            .envs(self.environment(&spec.env))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn()?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            return Err(io::Error::other("the program's pipes were not opened"));
        };
        let pgid = child.id();
        Ok(Spawned::new(
            stdin,
            stdout,
            stderr,
            Box::new(LocalProcess { child, pgid }),
        ))
    }

    async fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        tokio::fs::read(self.resolve(path)).await
    }

    async fn read_tail(&self, path: &Path, max: u64) -> io::Result<(Vec<u8>, u64)> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let mut file = tokio::fs::File::open(self.resolve(path)).await?;
        let len = file.metadata().await?.len();
        let start = len.saturating_sub(max);
        file.seek(io::SeekFrom::Start(start)).await?;
        let mut bytes = Vec::with_capacity((len - start) as usize);
        file.take(len - start).read_to_end(&mut bytes).await?;
        Ok((bytes, len))
    }

    async fn read_range(&self, path: &Path, offset: u64, max: u64) -> io::Result<(Vec<u8>, u64)> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let mut file = tokio::fs::File::open(self.resolve(path)).await?;
        let len = file.metadata().await?.len();
        let start = offset.min(len);
        file.seek(io::SeekFrom::Start(start)).await?;
        let n = max.min(len - start);
        let mut bytes = Vec::with_capacity(n as usize);
        file.take(n).read_to_end(&mut bytes).await?;
        Ok((bytes, len))
    }

    async fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let path = self.resolve(path);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(path, bytes).await
    }

    async fn stat(&self, path: &Path) -> io::Result<Option<Stat>> {
        match tokio::fs::metadata(self.resolve(path)).await {
            Ok(m) => Ok(Some(stat_of(&m))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn list(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let mut rd = tokio::fs::read_dir(self.resolve(path)).await?;
        let mut out = Vec::new();
        while let Some(e) = rd.next_entry().await? {
            let kind = match e.file_type().await {
                Ok(t) if t.is_symlink() => FileKind::Symlink,
                Ok(t) if t.is_dir() => FileKind::Dir,
                Ok(t) if t.is_file() => FileKind::File,
                _ => FileKind::Other,
            };
            out.push(DirEntry {
                name: e.file_name().to_string_lossy().into_owned(),
                kind,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    async fn remove(&self, path: &Path, recursive: bool) -> io::Result<()> {
        let path = self.resolve(path);
        if tokio::fs::symlink_metadata(&path).await?.is_dir() {
            if recursive {
                tokio::fs::remove_dir_all(path).await
            } else {
                tokio::fs::remove_dir(path).await
            }
        } else {
            tokio::fs::remove_file(path).await
        }
    }
}

fn split_argv(spec: &ExecSpec) -> io::Result<(String, Vec<std::ffi::OsString>)> {
    let (program, args) = spec
        .argv
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty argv"))?;
    Ok((program.clone(), args.iter().map(Into::into).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `sh` prints for `script` in `env`.
    async fn output(env: &Local, script: &str) -> String {
        let out = env.temp_dir().join("vars");
        let mut p = env
            .exec(ExecSpec {
                argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
                stdout: out.clone(),
                stderr: env.temp_dir().join("vars.err"),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(p.wait().await.unwrap(), 0);
        std::fs::read_to_string(out).unwrap()
    }

    #[test]
    fn a_star_matches_any_run_of_characters() {
        assert!(matches("GH_TOKEN", "GH_TOKEN"));
        assert!(!matches("GH_TOKEN", "GH_TOKENS"));
        assert!(matches("UV_INDEX_*", "UV_INDEX_A_PASSWORD"));
        assert!(matches("*KEY*", "OPENAI_API_KEY"));
        assert!(matches("*_KEY", "OPENAI_API_KEY"));
        assert!(matches("A*B*C", "AxxBxxC"));
        assert!(!matches("AB*BC", "ABC"));
        assert!(matches("*", "ANY"));
    }

    #[tokio::test]
    async fn inheriting_all_keeps_out_what_is_excluded() {
        // SAFETY: test-only; these names are this test's own.
        unsafe {
            std::env::set_var("MF_ALL_KEPT", "kept");
            std::env::set_var("MF_ALL_API_KEY", "secret");
        }
        let env = Local::new(".")
            .unwrap()
            .inherit_env(Inherit::All)
            .exclude_env("*_API_KEY")
            .set_env("MF_ALL_API_KEY", "set");
        // The scratch directory replaces this process's TMPDIR, which macOS always sets.
        let text = output(&env, "echo $MF_ALL_KEPT $MF_ALL_API_KEY $TMPDIR").await;
        assert_eq!(text, format!("kept set {}\n", env.temp_dir().display()));
    }

    #[tokio::test]
    async fn passed_patterns_add_to_what_is_inherited() {
        // SAFETY: test-only; these names are this test's own.
        unsafe {
            std::env::set_var("MF_PASS_INDEX_USER", "u");
            std::env::set_var("MF_PASS_INDEX_PASSWORD", "p");
            std::env::set_var("MF_PASS_OTHER", "o");
        }
        let env = Local::new(".")
            .unwrap()
            .inherit_env(Inherit::None)
            .pass_env("MF_PASS_INDEX_*")
            .exclude_env("*PASSWORD");
        let text = output(
            &env,
            "echo $MF_PASS_INDEX_USER ${MF_PASS_INDEX_PASSWORD:-unset} ${MF_PASS_OTHER:-unset} ${USER:-nouser}",
        )
        .await;
        assert_eq!(text, "u unset unset nouser\n");
    }

    #[tokio::test]
    async fn local_exec_uses_allowlisted_env_and_files() {
        // SAFETY: test-only; set before any command is spawned.
        unsafe { std::env::set_var("MF_TEST_SECRET", "hunter2") };
        let env = Local::new(".").unwrap().set_env("GREETING", "hi");
        let out = env.temp_dir().join("out");
        let err = env.temp_dir().join("err");
        let mut p = env
            .exec(ExecSpec {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "echo $GREETING ${MF_TEST_SECRET:-unset} $TMPDIR; cat; exit 3".into(),
                ],
                stdin: Some(b"from stdin".to_vec()),
                stdout: out.clone(),
                stderr: err,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(p.wait().await.unwrap(), 3);
        let text = std::fs::read_to_string(out).unwrap();
        assert_eq!(
            text,
            format!("hi unset {}\nfrom stdin", env.temp_dir().display())
        );
    }

    #[tokio::test]
    async fn kill_stops_the_process_group() {
        let env = Local::new(".").unwrap();
        let mut p = env
            .exec(ExecSpec {
                argv: vec!["sh".into(), "-c".into(), "sleep 30 & sleep 30".into()],
                stdout: env.temp_dir().join("o"),
                stderr: env.temp_dir().join("e"),
                ..Default::default()
            })
            .await
            .unwrap();
        p.kill();
        let code = tokio::time::timeout(std::time::Duration::from_secs(5), p.wait())
            .await
            .expect("killed process did not exit")
            .unwrap();
        assert_eq!(code, 128 + libc::SIGKILL);
    }

    #[tokio::test]
    async fn write_creates_parents_and_stat_reports_missing() {
        let env = Local::new(std::env::temp_dir()).unwrap();
        let p = env.temp_dir().join("a/b/c.txt");
        env.write(&p, b"x").await.unwrap();
        assert_eq!(env.stat(&p).await.unwrap().unwrap().len, 1);
        assert!(
            env.stat(&env.temp_dir().join("nope"))
                .await
                .unwrap()
                .is_none()
        );
        env.remove(&env.temp_dir().join("a"), true).await.unwrap();
    }
}
