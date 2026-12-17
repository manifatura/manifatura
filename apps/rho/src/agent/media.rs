//! Media attachments (`Content::Media`) for user prompts: `@path` mentions in the TUI and
//! `--attach` arguments in headless mode.
//!
//! URLs stay as `MediaSource::Url` so append-only session logs stay small; local images, PDFs,
//! and audio files are read (up to [`MAX_MEDIA_BYTES`]) and encoded as `MediaSource::Base64`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use manifatura::{Content, HookCx, Hooks, MediaSource, Record, Role, SessionId, hook};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Custom record kind storing prompt attachments for replay across restarts.
pub(crate) const KIND: &str = "rho.media";

/// Maximum size for an inline base64 local file attachment (20 MiB).
pub(crate) const MAX_MEDIA_BYTES: usize = 20 * 1024 * 1024;

/// One resolved media attachment ready to attach to a user message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Attachment {
    /// Display label (filename or URL).
    pub(crate) label: String,
    /// MIME type, e.g. `image/png`, `application/pdf`, `audio/wav`.
    pub(crate) media_type: String,
    /// Inline base64 or remote URL.
    pub(crate) source: MediaSource,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredAttachments {
    text: String,
    attachments: Vec<Attachment>,
}

/// Maps a file or URL path extension to a supported MIME type.
pub(crate) fn media_type_for_path(path: &str) -> Option<&'static str> {
    let clean = path.split(['?', '#']).next().unwrap_or(path);
    let ext = Path::new(clean).extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "pdf" => Some("application/pdf"),
        "wav" => Some("audio/wav"),
        "mp3" => Some("audio/mpeg"),
        _ => None,
    }
}

/// Resolves a local path or `http(s)://` URL (optionally prefixed with `<mime>:`) into an
/// [`Attachment`].
pub(crate) fn resolve_attachment(spec: &str, cwd: &Path) -> Result<Attachment> {
    let spec = spec.trim();
    if spec.is_empty() {
        bail!("empty attachment path or URL");
    }
    // Explicit `<mime>:<url>` form (e.g. `image/png:https://example.com/img?id=1`).
    if let Some((prefix, rest)) = spec.split_once(':')
        && prefix.contains('/')
        && (rest.starts_with("http://") || rest.starts_with("https://"))
    {
        return Ok(Attachment {
            label: rest.to_owned(),
            media_type: prefix.to_owned(),
            source: MediaSource::Url(rest.to_owned()),
        });
    }
    if spec.starts_with("http://") || spec.starts_with("https://") {
        let Some(media_type) = media_type_for_path(spec) else {
            bail!(
                "could not infer media type for `{spec}`; prefix with `<mime>:` (for example `image/png:{spec}`)"
            );
        };
        return Ok(Attachment {
            label: spec.to_owned(),
            media_type: media_type.to_owned(),
            source: MediaSource::Url(spec.to_owned()),
        });
    }
    let path = {
        let p = Path::new(spec);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        }
    };
    let Some(media_type) = media_type_for_path(spec) else {
        bail!("unsupported media file extension for `{spec}`");
    };
    let meta = std::fs::metadata(&path)
        .with_context(|| format!("could not read attachment `{}`", path.display()))?;
    if meta.len() as usize > MAX_MEDIA_BYTES {
        bail!(
            "attachment `{spec}` is too large ({} bytes; max {} bytes)",
            meta.len(),
            MAX_MEDIA_BYTES
        );
    }
    let bytes = std::fs::read(&path)
        .with_context(|| format!("could not read attachment `{}`", path.display()))?;
    let label = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(spec)
        .to_owned();
    Ok(Attachment {
        label,
        media_type: media_type.to_owned(),
        source: MediaSource::Base64(encode_base64(&bytes)),
    })
}

/// Finds `@path` mentions in `text` whose extensions are supported media types and resolves them.
pub(crate) fn extract_mentions(text: &str, cwd: &Path) -> (Vec<Attachment>, Vec<String>) {
    let mut attachments = Vec::new();
    let mut problems = Vec::new();
    for raw in text.split_whitespace() {
        let Some(rest) = raw.strip_prefix('@') else {
            continue;
        };
        let token = rest.trim_end_matches([',', '.', ';', ':', ')', ']', '"', '\'']);
        if token.is_empty() || media_type_for_path(token).is_none() {
            continue;
        }
        // Skip non-existent paths silently only if they don't look like local files; if a user
        // explicitly mentions `@foo.png`, report a clear warning when unreadable.
        match resolve_attachment(token, cwd) {
            Ok(att) => {
                if !attachments
                    .iter()
                    .any(|a: &Attachment| a.label == att.label && a.media_type == att.media_type)
                {
                    attachments.push(att);
                }
            }
            Err(err) => problems.push(err.to_string()),
        }
    }
    (attachments, problems)
}

/// Formats compact display pills for the transcript, e.g. `[image/png screen.png]`.
pub(crate) fn format_pills(attachments: &[Attachment]) -> String {
    attachments
        .iter()
        .map(|a| format!("[{} {}]", a.media_type, a.label))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Coordinates media attachments between the caller (`send` / headless `--attach`) and core's
/// `hook::Input` / `hook::Context` hooks, persisting them in `Record::Custom("rho.media", ...)`.
#[derive(Clone, Debug, Default)]
pub(crate) struct MediaContext {
    /// Attachments queued for the next prompt per session.
    pending: Arc<Mutex<HashMap<SessionId, Vec<Attachment>>>>,
    /// Active attachments per session, paired with the user prompt text they belong to.
    attached: Arc<Mutex<HashMap<SessionId, Vec<StoredAttachments>>>>,
}

impl MediaContext {
    /// Queues `attachments` for the next user prompt sent on `session`.
    pub(crate) fn queue(&self, session: &SessionId, attachments: Vec<Attachment>) {
        if attachments.is_empty() {
            return;
        }
        self.pending
            .lock()
            .unwrap()
            .insert(session.clone(), attachments);
    }

    /// Builds the `Hooks` bundle that persists queued attachments and injects `Content::Media`
    /// blocks into matching user messages before each model call.
    pub(crate) fn hooks(&self) -> Hooks {
        let on_start = self.clone();
        let on_input = self.clone();
        let on_ctx = self.clone();
        Hooks::new()
            .on(move |e: hook::SessionStart, cx: HookCx| {
                let media = on_start.clone();
                async move {
                    if !e.resumed {
                        return;
                    }
                    if let Ok(entries) = cx.entries().await {
                        let mut list = Vec::new();
                        for entry in entries {
                            if let Record::Custom { kind, data } = entry.record
                                && kind == KIND
                                && let Ok(stored) =
                                    serde_json::from_value::<StoredAttachments>(data)
                            {
                                list.push(stored);
                            }
                        }
                        if !list.is_empty() {
                            media
                                .attached
                                .lock()
                                .unwrap()
                                .insert(cx.session_id().clone(), list);
                        }
                    }
                }
            })
            .on(move |e: hook::Input, cx: HookCx| {
                let media = on_input.clone();
                async move {
                    let pending = media.pending.lock().unwrap().remove(cx.session_id());
                    if let Some(attachments) = pending
                        && !attachments.is_empty()
                    {
                        let stored = StoredAttachments {
                            text: e.text.clone(),
                            attachments,
                        };
                        cx.custom(KIND, json!(stored));
                        media
                            .attached
                            .lock()
                            .unwrap()
                            .entry(cx.session_id().clone())
                            .or_default()
                            .push(stored);
                    }
                    Some(e)
                }
            })
            .on(move |mut e: hook::Context, cx: HookCx| {
                let media = on_ctx.clone();
                async move {
                    let list = media.attached.lock().unwrap().get(cx.session_id()).cloned();
                    if let Some(list) = list {
                        for msg in &mut e.messages {
                            if msg.role != Role::User {
                                continue;
                            }
                            if msg
                                .content
                                .iter()
                                .any(|c| matches!(c, Content::Media { .. }))
                            {
                                continue;
                            }
                            let text = msg.text();
                            if let Some(found) = list.iter().rev().find(|s| s.text == text) {
                                for att in &found.attachments {
                                    msg.content.push(Content::Media {
                                        media_type: att.media_type.clone(),
                                        source: att.source.clone(),
                                    });
                                }
                            }
                        }
                    }
                    e
                }
            })
    }
}

/// Standard RFC 4648 base64 encoder with `=` padding.
pub(crate) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::{Agent, MemoryStore, Runtime, testing::ScriptedProvider};

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn resolves_urls_and_local_files_and_extracts_mentions() {
        let dir = std::env::temp_dir().join(format!("rho-media-{}", manifatura::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("shot.png"), b"\x89PNG").unwrap();

        let url = resolve_attachment("https://example.com/spec.pdf?v=1", &dir).unwrap();
        assert_eq!(url.media_type, "application/pdf");
        assert_eq!(
            url.source,
            MediaSource::Url("https://example.com/spec.pdf?v=1".into())
        );

        let (atts, probs) = extract_mentions("look at @shot.png, please", &dir);
        assert!(probs.is_empty(), "{probs:?}");
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].media_type, "image/png");
        assert_eq!(
            atts[0].source,
            MediaSource::Base64(encode_base64(b"\x89PNG"))
        );
        assert_eq!(format_pills(&atts), "[image/png shot.png]");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn media_hooks_attach_content_media_to_model_requests() {
        let media = MediaContext::default();
        let p = ScriptedProvider::new().text("looks good");
        let rt = Runtime::builder()
            .provider(p.clone())
            .store(Arc::new(MemoryStore::new()))
            .model("m")
            .build();
        let agent = Agent::new("x").hooks(media.hooks());
        let id = SessionId::from("s-media");
        media.queue(
            &id,
            vec![Attachment {
                label: "shot.png".into(),
                media_type: "image/png".into(),
                source: MediaSource::Url("https://example.com/shot.png".into()),
            }],
        );
        let s = rt.session(&agent, id);
        s.prompt("describe @shot.png")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let reqs = p.requests();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].messages[0].content.iter().any(|c| matches!(
            c,
            Content::Media {
                media_type,
                source: MediaSource::Url(u)
            } if media_type == "image/png" && u == "https://example.com/shot.png"
        )));
    }
}
