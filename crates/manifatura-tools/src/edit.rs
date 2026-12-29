//! `edit` and `write`: exact replacements in a file, and a whole file at once. Models that were
//! not trained on `apply_patch`'s format tend to do better with these.

use manifatura_core::{Tool, ToolCx, ToolError};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::files::{display, lock, not_found, stat_file};

#[derive(Deserialize, JsonSchema)]
struct EditInput {
    /// File path, relative to the workspace or absolute.
    path: String,
    /// The replacements. Each is matched against the file as it is before the call.
    edits: Vec<Replacement>,
}

#[derive(Deserialize, JsonSchema)]
struct Replacement {
    /// The exact text to replace, whitespace included. It must occur once in the file: add
    /// surrounding lines when it does not.
    old_text: String,
    /// The text to put in its place; empty to delete.
    new_text: String,
}

/// `edit`: replaces exact text in one file, in one or more places.
///
/// Every replacement is matched against the file as it was, must occur there exactly once, and
/// may not overlap another; if one fails, nothing is written. In a file with `\r\n` line
/// endings, `\n` in the texts stands for them.
///
/// With [`write()`] it does what [`apply_patch`](crate::apply_patch) does, for models not trained
/// on that format. Offer a model one or the other.
pub fn edit() -> Tool {
    Tool::new(
        "edit",
        "Edit a file by replacing exact text. Put several changes to one file in one call. If \
         one replacement fails, nothing is written.",
    )
    .guideline(
        "Change existing files with `edit`. Keep each `old_text` short but unique in the file, \
         and copy it exactly, without line numbers.",
    )
    .sequential()
    .run(|i: EditInput, cx: ToolCx| async move {
        let env = cx.env().as_ref();
        let path = crate::resolve(env, &i.path);
        let shown = display(env, &path);
        let _guard = lock([path.clone()]).await;
        if stat_file(env, &path, &shown).await?.is_none() {
            return Err(not_found(env, &shown, " To create it, use write."));
        }
        let original = String::from_utf8(env.read(&path).await?)
            .map_err(|_| ToolError::msg(format!("{shown} is not valid UTF-8")))?;
        let updated = replace(&original, &i.edits, &shown).map_err(ToolError::msg)?;
        env.write(&path, updated.as_bytes()).await?;
        let n = i.edits.len();
        let places = if n == 1 { "place" } else { "places" };
        Ok(format!("Edited {shown} in {n} {places}."))
    })
}

fn replace(original: &str, edits: &[Replacement], shown: &str) -> Result<String, String> {
    if edits.is_empty() {
        return Err("`edits` is empty: give at least one replacement".into());
    }
    let crlf = original.contains("\r\n");
    let endings = |text: &str| match crlf {
        true => text.replace("\r\n", "\n").replace('\n', "\r\n"),
        false => text.to_owned(),
    };
    // Where each replacement goes: its start, its end and the new text.
    let mut places: Vec<(usize, usize, String)> = Vec::with_capacity(edits.len());
    for (n, e) in edits.iter().enumerate() {
        // Which one is wrong, when there are several.
        let which = match edits.len() {
            1 => "old_text".to_owned(),
            _ => format!("old_text of edit {}", n + 1),
        };
        if e.old_text.is_empty() {
            return Err(format!("{which} is empty: give the text to replace"));
        }
        let (old, new) = (endings(&e.old_text), endings(&e.new_text));
        if old == new {
            return Err(format!("{which} and its new_text are the same"));
        }
        let Some(at) = original.find(&old) else {
            return Err(format!(
                "{which} was not found in {shown}. Read the file again and copy the text \
                 exactly, whitespace included and without line numbers."
            ));
        };
        // From the next character on, so that overlapping matches count too.
        let next = at + old.chars().next().map_or(1, char::len_utf8);
        if original[next..].contains(&old) {
            return Err(format!(
                "{which} occurs more than once in {shown}. Add surrounding lines so that it \
                 matches one place."
            ));
        }
        places.push((at, at + old.len(), new));
    }
    places.sort_by_key(|p| p.0);
    if places.windows(2).any(|p| p[1].0 < p[0].1) {
        return Err(format!(
            "two edits of {shown} overlap. Merge them into one."
        ));
    }
    let mut out = String::with_capacity(original.len());
    let mut from = 0;
    for (start, end, new) in &places {
        out.push_str(&original[from..*start]);
        out.push_str(new);
        from = *end;
    }
    out.push_str(&original[from..]);
    Ok(out)
}

#[derive(Deserialize, JsonSchema)]
struct WriteInput {
    /// File path, relative to the workspace or absolute.
    path: String,
    /// The whole contents of the file.
    content: String,
}

/// `write`: creates a file, or replaces all of one, with its directories.
///
/// See [`edit`] for changing part of a file.
pub fn write() -> Tool {
    Tool::new(
        "write",
        "Write a whole file. Creates it and its directories, or replaces what it held.",
    )
    .guideline("Use `write` only for new files and complete rewrites.")
    .sequential()
    .run(|i: WriteInput, cx: ToolCx| async move {
        let env = cx.env().as_ref();
        let path = crate::resolve(env, &i.path);
        let shown = display(env, &path);
        let _guard = lock([path.clone()]).await;
        let existed = stat_file(env, &path, &shown).await?.is_some();
        env.write(&path, i.content.as_bytes()).await?;
        let did = if existed { "Replaced" } else { "Created" };
        Ok(format!("{did} {shown} ({} bytes).", i.content.len()))
    })
}
