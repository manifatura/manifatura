//! `read`, and what the tools that change files share: diagnostics and locks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use manifatura_core::{Env, FileKind, Stat, Tool, ToolCx, ToolError, ToolResult};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::truncate::{MAX_BYTES, MAX_LINES, clip_line, is_binary};

pub(crate) fn display(env: &dyn Env, path: &Path) -> String {
    path.strip_prefix(env.cwd())
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Small models often guess paths; say where paths resolve and how to look.
pub(crate) fn not_found(env: &dyn Env, shown: &str, extra: &str) -> ToolError {
    ToolError::msg(format!(
        "file not found: {shown}. Relative paths resolve against {}; use glob to find \
         files.{extra}",
        env.cwd().display()
    ))
}

pub(crate) async fn stat_file(
    env: &dyn Env,
    path: &Path,
    shown: &str,
) -> Result<Option<Stat>, ToolError> {
    match env.stat(path).await? {
        Some(s) if s.kind == FileKind::Dir => Err(ToolError::msg(format!(
            "{shown} is a directory; use glob (e.g. `{shown}/*`) to list it"
        ))),
        s => Ok(s),
    }
}

/// The files being changed now, by any tool of any session.
static LOCKS: Mutex<BTreeMap<PathBuf, Arc<tokio::sync::Mutex<()>>>> = Mutex::new(BTreeMap::new());

/// Holds `paths` until the guards are dropped, so that two calls changing a file take turns.
pub(crate) async fn lock(
    paths: impl IntoIterator<Item = PathBuf>,
) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
    // In a fixed order, so that two calls cannot wait for each other.
    let paths: BTreeSet<PathBuf> = paths.into_iter().collect();
    let locks: Vec<_> = {
        let mut all = LOCKS.lock().unwrap();
        all.retain(|_, l| Arc::strong_count(l) > 1);
        paths
            .into_iter()
            .map(|p| all.entry(p).or_default().clone())
            .collect()
    };
    let mut guards = Vec::with_capacity(locks.len());
    for l in locks {
        guards.push(l.lock_owned().await);
    }
    guards
}

#[derive(Deserialize, JsonSchema)]
struct ReadInput {
    /// File path, relative to the workspace or absolute.
    path: String,
    /// First line to show, 1-based.
    offset: Option<usize>,
    /// Maximum number of lines to show (default 2000).
    limit: Option<usize>,
}

/// `read`: a text file, line-numbered, a page at a time.
pub fn read() -> Tool {
    let text = "Read a text file. Output is line-numbered and capped at 2000 lines or 50 KB; use \
                offset and limit to page through larger files. Read a file before editing it.";
    let images = if cfg!(feature = "images") {
        " An image file (PNG, JPEG, GIF or WebP) is shown to you as an image."
    } else {
        ""
    };
    Tool::new("read", format!("{text}{images}"))
        .guideline(
            "Read files with `read` (not cat); page through large files with offset and limit.",
        )
        .run(|i: ReadInput, cx: ToolCx| async move {
            let env = cx.env().as_ref();
            let path = crate::resolve(env, &i.path);
            let shown = display(env, &path);
            if stat_file(env, &path, &shown).await?.is_none() {
                return Err(not_found(env, &shown, ""));
            }
            let bytes = env.read(&path).await?;
            if is_binary(&bytes) {
                #[cfg(feature = "images")]
                if let Some(kind) = crate::image::kind(&bytes) {
                    return Ok(show(shown, bytes, kind).await);
                }
                return Ok(ToolResult::ok(format!(
                    "{shown} is a binary file ({} bytes); not shown.",
                    bytes.len()
                )));
            }
            let text = String::from_utf8_lossy(&bytes);
            if text.is_empty() {
                return Ok(ToolResult::ok(format!("{shown} is empty.")));
            }
            let lines: Vec<&str> = text.lines().collect();
            let start = i.offset.unwrap_or(1).max(1) - 1;
            if start >= lines.len() {
                return Err(ToolError::msg(format!(
                    "offset {} is past the end of {shown} ({} lines)",
                    start + 1,
                    lines.len()
                )));
            }
            let limit = i.limit.unwrap_or(MAX_LINES).clamp(1, MAX_LINES);
            let mut out = String::new();
            let mut end = start;
            for (n, line) in lines.iter().enumerate().skip(start).take(limit) {
                let row = format!("{:>6}\t{}\n", n + 1, clip_line(line));
                if out.len() + row.len() > MAX_BYTES && end > start {
                    break;
                }
                out.push_str(&row);
                end = n + 1;
            }
            if end < lines.len() {
                out.push_str(&format!(
                    "\n[Showing lines {}-{end} of {}. Use offset={} to continue.]",
                    start + 1,
                    lines.len(),
                    end + 1
                ));
            }
            Ok(ToolResult::ok(out))
        })
}

/// The image with its file's name, which tells it from others read at the same time.
#[cfg(feature = "images")]
async fn show(shown: String, bytes: Vec<u8>, kind: ::image::ImageFormat) -> ToolResult {
    let opened = tokio::task::spawn_blocking(move || crate::image::open_as(&bytes, kind)).await;
    match opened.unwrap_or_else(|e| Err(e.to_string())) {
        Ok(image) => ToolResult::ok(format!("{shown}: {}.", image.about)).with_media(image.media),
        Err(why) => ToolResult::error(format!(
            "{shown} is a {} image that can't be opened: {why}",
            crate::image::name(kind)
        )),
    }
}
