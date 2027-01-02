//! File tools (`read`, `grep`, `glob`, `apply_patch`; `edit` and `write`), managed commands ([`exec`]) and, with
//! the `fetch` feature, web pages (`fetch`). With the `images` feature, `read` shows the model an
//! image file.
//! Each acts through the session's [`Env`], so
//! the same tools run wherever the env points: locally, in a sandbox, or on a host that
//! implements it. [`Local`] (`local` feature, on by default) is the env on this machine.
//!
//! Tools of an app's own are built with [`Tool::new`]; [`ScriptTool`] makes one from a
//! program.
//!
//! ```no_run
//! let agent = manifatura_core::Agent::new("You are a coding agent.")
//!     .tools(manifatura_tools::file_tools());
//! ```

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod edit;
pub mod exec;
#[cfg(feature = "fetch")]
#[cfg_attr(docsrs, doc(cfg(feature = "fetch")))]
pub mod fetch;
mod files;
#[cfg(feature = "images")]
#[cfg_attr(docsrs, doc(cfg(feature = "images")))]
pub mod image;
#[cfg(feature = "local")]
mod local;
mod patch;
#[cfg(feature = "pty")]
mod pty;
mod script;
mod search;
#[cfg(feature = "fetch")]
mod tls;
pub mod truncate;

use std::path::{Path, PathBuf};

use manifatura_core::{Env, Tool};

pub use edit::{edit, write};
pub use files::read;
#[cfg(feature = "local")]
pub use local::{Inherit, Local};
pub use patch::{GRAMMAR as PATCH_GRAMMAR, apply_patch};
pub use script::ScriptTool;
pub use search::{glob, grep};

/// Names accepted by [`by_name`]: those of [`file_tools`] in its order, then [`edit`] and
/// [`write()`].
pub const NAMES: &[&str] = &["read", "grep", "glob", "apply_patch", "edit", "write"];

/// `read`, `grep`, `glob` and `apply_patch`. For models that do better with exact replacements
/// than with a patch, offer [`edit`] and [`write()`] in place of `apply_patch`.
pub fn file_tools() -> Vec<Tool> {
    vec![read(), grep(), glob(), apply_patch()]
}

/// The named file tools. For command tools, use [`exec::Exec::tools`].
pub fn by_name<S: AsRef<str>>(names: &[S]) -> Result<Vec<Tool>, String> {
    let mut tools = file_tools();
    tools.extend([edit(), write()]);
    names
        .iter()
        .map(|n| {
            let name = n.as_ref();
            tools
                .iter()
                .find(|tool| tool.name() == name)
                .cloned()
                .ok_or_else(|| format!("unknown tool `{name}` (file tools: {})", NAMES.join(", ")))
        })
        .collect()
}

/// Resolves a tool path against the workspace. Small models often drop the leading `/` of an
/// absolute workspace path (`home/pi/app/src/x.rs` for `/home/pi/app/src/x.rs`); such a path
/// is taken as absolute when it lands inside the workspace.
pub fn resolve(env: &dyn Env, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_relative() {
        let rooted = Path::new("/").join(p);
        if rooted.starts_with(env.cwd()) {
            return rooted;
        }
    }
    env.resolve(p)
}
