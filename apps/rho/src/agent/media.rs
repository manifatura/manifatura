//! Media attachments (`Content::Media`) for user prompts: `@path` mentions in the TUI and
//! `--attach` arguments in headless mode.
//!
//! URLs stay as `MediaSource::Url` so append-only session logs stay small; local images, PDFs,
//! and audio files are read (up to [`MAX_MEDIA_BYTES`]) and encoded as `MediaSource::Base64`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use manifatura::{Content, Entry, HookCx, Hooks, MediaSource, Record, Role, SessionId, hook};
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

/// The attachments of each user message on a session's branch, oldest first.
#[derive(Debug)]
struct Attached {
    /// The session's last rewind when this was read: a later one changes the branch.
    last_branch: Option<String>,
    messages: Vec<StoredAttachments>,
}

/// Coordinates media attachments between the caller (`send` / headless `--attach`) and core's
/// `hook::Input` / `hook::Context` hooks, persisting them in `Record::Custom("rho.media", ...)`.
///
/// What an `Input` hook records lands just before its message, so the session itself says which
/// message each record belongs to: the same text may be sent again with other attachments.
#[derive(Clone, Debug, Default)]
pub(crate) struct MediaContext {
    /// Attachments queued for the next prompt per session.
    pending: Arc<Mutex<HashMap<SessionId, Vec<Attachment>>>>,
    /// Read from the session once per user message, since reading it parses the whole log.
    attached: Arc<Mutex<HashMap<SessionId, Arc<Attached>>>>,
}

impl MediaContext {
    /// Sets the attachments of the next prompt sent on `session`. Call it for each prompt, also
    /// without attachments, so those of a prompt a hook blocked don't go with the next one.
    pub(crate) fn queue(&self, session: &SessionId, attachments: Vec<Attachment>) {
        self.pending
            .lock()
            .unwrap()
            .insert(session.clone(), attachments);
    }

    /// Builds the `Hooks` bundle that persists queued attachments and injects `Content::Media`
    /// blocks into their user messages before each model call.
    pub(crate) fn hooks(&self) -> Hooks {
        let on_input = self.clone();
        let on_ctx = self.clone();
        Hooks::new()
            .on(move |e: hook::Input, cx: HookCx| {
                let media = on_input.clone();
                async move {
                    media.attached.lock().unwrap().remove(cx.session_id());
                    if e.kind == hook::InputKind::Prompt
                        && let Some(attachments) =
                            media.pending.lock().unwrap().remove(cx.session_id())
                        && !attachments.is_empty()
                    {
                        let stored = StoredAttachments {
                            text: e.text.clone(),
                            attachments,
                        };
                        cx.custom(KIND, json!(stored));
                    }
                    Some(e)
                }
            })
            .on(move |mut e: hook::Context, cx: HookCx| {
                let media = on_ctx.clone();
                async move {
                    let Some(attached) = media.attached(&cx).await else {
                        return e;
                    };
                    // From the last: a compaction replaces the first messages by its summary.
                    let users = e.messages.iter_mut().rev().filter(|m| m.role == Role::User);
                    for (msg, stored) in users.zip(attached.messages.iter().rev()) {
                        if msg.text() != stored.text {
                            continue;
                        }
                        for att in &stored.attachments {
                            msg.content.push(Content::Media {
                                media_type: att.media_type.clone(),
                                source: att.source.clone(),
                            });
                        }
                    }
                    e
                }
            })
    }

    async fn attached(&self, cx: &HookCx) -> Option<Arc<Attached>> {
        let known = self.attached.lock().unwrap().get(cx.session_id()).cloned();
        if let Some(known) = known
            && known.last_branch.as_deref() == cx.last_branch()
        {
            return Some(known);
        }
        let entries = cx.entries().await.ok()?;
        let read = Arc::new(Attached {
            last_branch: cx.last_branch().map(str::to_owned),
            messages: on_branch(&entries, cx.leaf()),
        });
        self.attached
            .lock()
            .unwrap()
            .insert(cx.session_id().clone(), read.clone());
        Some(read)
    }
}

/// Each user message from the first to `leaf`, with the attachments recorded just before it.
fn on_branch(entries: &[Entry], leaf: Option<&str>) -> Vec<StoredAttachments> {
    let by_id: HashMap<&str, &Entry> = entries.iter().map(|e| (e.id.as_str(), e)).collect();
    let mut messages: Vec<StoredAttachments> = Vec::new();
    // Whether the records reached now are those between the last message found and the one
    // before it.
    let mut before_user = false;
    let mut at = leaf;
    while let Some(entry) = at.and_then(|id| by_id.get(id)) {
        match &entry.record {
            Record::Message { message } if message.role == Role::User => {
                messages.push(StoredAttachments {
                    text: message.text(),
                    attachments: Vec::new(),
                });
                before_user = true;
            }
            // Notes the `Input` hooks added land between the two.
            Record::Message { message } if message.role != Role::System => before_user = false,
            Record::Custom { kind, data } if kind == KIND && before_user => {
                if let Some(message) = messages.last_mut()
                    && let Ok(stored) = serde_json::from_value::<StoredAttachments>(data.clone())
                    && stored.text == message.text
                {
                    message.attachments = stored.attachments;
                }
                before_user = false;
            }
            _ => {}
        }
        at = entry.parent_id.as_deref();
    }
    messages.reverse();
    messages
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

    fn runtime(p: &ScriptedProvider, store: &Arc<MemoryStore>) -> Runtime {
        Runtime::builder()
            .provider(p.clone())
            .store(store.clone())
            .model("m")
            .build()
    }

    fn shot(name: &str) -> Vec<Attachment> {
        vec![Attachment {
            label: "shot.png".into(),
            media_type: "image/png".into(),
            source: MediaSource::Url(name.into()),
        }]
    }

    /// Sends `text`, with an image unless `image` is empty.
    async fn send(media: &MediaContext, s: &manifatura::Session, text: &str, image: &str) {
        let attachments = if image.is_empty() {
            Vec::new()
        } else {
            shot(image)
        };
        media.queue(s.id(), attachments);
        s.prompt(text).await.unwrap().wait().await.unwrap();
    }

    /// The images of each user message in the last request.
    fn images(p: &ScriptedProvider) -> Vec<String> {
        let requests = p.requests();
        let messages = &requests.last().unwrap().messages;
        messages
            .iter()
            .filter(|m| m.role == Role::User)
            .map(|m| {
                let urls: Vec<&str> = m
                    .content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Media {
                            source: MediaSource::Url(u),
                            ..
                        } => Some(u.as_str()),
                        _ => None,
                    })
                    .collect();
                urls.join(",")
            })
            .collect()
    }

    #[tokio::test]
    async fn the_same_text_sent_again_keeps_each_messages_own_attachments() {
        let store = Arc::new(MemoryStore::new());
        let p = ScriptedProvider::new()
            .text("1")
            .text("2")
            .text("3")
            .text("4")
            .text("5");
        let media = MediaContext::default();
        let id = SessionId::from("s");
        let rt = runtime(&p, &store);
        let s = rt.session(&Agent::new("x").hooks(media.hooks()), id.clone());
        send(&media, &s, "look", "").await;
        send(&media, &s, "look", "a").await;
        send(&media, &s, "look", "b").await;
        send(&media, &s, "look", "").await;
        assert_eq!(images(&p), ["", "a", "b", ""]);
        // Each request only adds to the one before.
        for pair in p.requests().windows(2) {
            assert!(pair[1].messages.starts_with(&pair[0].messages));
        }
        drop((s, rt));

        let media = MediaContext::default();
        let rt = runtime(&p, &store);
        let s = rt.session(&Agent::new("x").hooks(media.hooks()), id);
        send(&media, &s, "look", "c").await;
        assert_eq!(images(&p), ["", "a", "b", "", "c"]);
    }

    #[tokio::test]
    async fn attachments_follow_a_rewind_and_a_compaction() {
        let store = Arc::new(MemoryStore::new());
        let p = ScriptedProvider::new()
            .text("1")
            .text("2")
            .text("3")
            .text("4")
            .text("5");
        let media = MediaContext::default();
        let rt = runtime(&p, &store);
        let s = rt.session(&Agent::new("x").hooks(media.hooks()), SessionId::from("s"));
        send(&media, &s, "look", "a").await;
        let first = s.inspect().await.unwrap().leaf;
        send(&media, &s, "look", "b").await;
        s.branch(first).await.unwrap();
        send(&media, &s, "look", "c").await;
        assert_eq!(images(&p), ["a", "c"]);

        // The summary stands in for all but the latest messages.
        struct Short;
        #[manifatura::async_trait]
        impl manifatura::Compactor for Short {
            fn keep_recent_tokens(&self, _: u64) -> u64 {
                0
            }
            async fn summarize(
                &self,
                _: &manifatura::CompactPlan,
                _: &manifatura::CompactCx,
            ) -> Result<String, manifatura::CompactionError> {
                Ok("summary".into())
            }
        }
        send(&media, &s, "look", "").await;
        s.compact(Arc::new(Short), None).await.unwrap();
        send(&media, &s, "look", "d").await;
        let after = images(&p);
        assert_eq!(after.first().unwrap(), "");
        assert_eq!(after.last().unwrap(), "d");
        assert!(
            !after.iter().any(|i| i == "a" || i == "b" || i == "c"),
            "{after:?}"
        );
    }

    #[tokio::test]
    async fn a_blocked_prompts_attachments_do_not_go_with_the_next() {
        let store = Arc::new(MemoryStore::new());
        let p = ScriptedProvider::new().text("1");
        let media = MediaContext::default();
        let block = Hooks::new()
            .on(|e: hook::Input, _: HookCx| async move { (e.text != "blocked").then_some(e) });
        let rt = runtime(&p, &store);
        let agent = Agent::new("x").hooks(block).hooks(media.hooks());
        let s = rt.session(&agent, SessionId::from("s"));
        media.queue(s.id(), shot("a"));
        let _ = s.prompt("blocked").await.unwrap().wait().await;
        send(&media, &s, "look", "").await;
        assert_eq!(images(&p), [""]);
    }
}
