//! Media attachments (`Content::Media`) for user prompts: images pasted in the TUI, `@path`
//! mentions, and `--attach` arguments in headless mode.
//!
//! URLs stay as `MediaSource::Url` so append-only session logs stay small; local images, PDFs,
//! and audio files are read (up to [`MAX_MEDIA_BYTES`]) and encoded as `MediaSource::Base64`.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};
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

/// The images pasted in this run, by the number their `[Image #1]` in the message has. A terminal pastes the path of
/// an image: of one dragged in, or of the file it saved the clipboard's image to. Each is read as it is pasted, since
/// that file may be gone by the time the message is sent.
#[derive(Clone, Debug, Default)]
pub(crate) struct Pasted(Arc<Mutex<Images>>);

#[derive(Debug, Default)]
struct Images {
    /// The highest number given, here or in a session opened.
    last: u32,
    held: BTreeMap<u32, Attachment>,
}

impl Images {
    fn add(&mut self, mut image: Attachment) -> String {
        self.last += 1;
        image.label = format!("Image #{}", self.last);
        let mark = format!("[{}]", image.label);
        self.held.insert(self.last, image);
        mark
    }
}

impl Pasted {
    /// What to put in the message for the pasted `text`: a mark for each image when it is only paths of images, and
    /// `None` for any other text.
    pub(crate) fn paste(&self, text: &str) -> Option<Result<String>> {
        let paths = image_paths(text)?;
        let read: Result<Vec<Attachment>> = paths
            .iter()
            .map(|path| resolve_attachment(&path.to_string_lossy(), Path::new("/")))
            .collect();
        Some(read.map(|images| {
            let mut held = self.0.lock().unwrap();
            let marks: Vec<String> = images.into_iter().map(|image| held.add(image)).collect();
            marks.join(" ")
        }))
    }

    /// The images `text` has marks of, each once.
    pub(crate) fn within(&self, text: &str) -> Vec<Attachment> {
        let held = self.0.lock().unwrap();
        let mut found: Vec<Attachment> = Vec::new();
        for (number, _) in marks(text) {
            if let Some(image) = held.held.get(&number)
                && !found.iter().any(|a| a.label == image.label)
            {
                found.push(image.clone());
            }
        }
        found
    }

    /// Takes over what `earlier` holds, pasted before this one was there.
    pub(crate) fn take_over(&self, earlier: &Pasted) {
        let earlier = std::mem::take(&mut *earlier.0.lock().unwrap());
        let mut held = self.0.lock().unwrap();
        held.last = held.last.max(earlier.last);
        held.held.extend(earlier.held);
    }

    /// Numbers the next images after those the session `entries` holds.
    pub(crate) fn count_from(&self, entries: &[Entry]) {
        let highest = entries
            .iter()
            .filter_map(|e| match &e.record {
                Record::Custom { kind, data } if kind == KIND => data["attachments"].as_array(),
                _ => None,
            })
            .flatten()
            .filter_map(|a| image_number(a["label"].as_str()?))
            .max()
            .unwrap_or(0);
        let mut held = self.0.lock().unwrap();
        held.last = held.last.max(highest);
    }

    /// The text of the message `id` in `entries`, to send again with its images: one whose number stands for another
    /// image by now gets a new one.
    pub(crate) fn recall(&self, entries: &[Entry], id: &str, text: &str) -> String {
        let mut text = text.to_owned();
        let Some(message) = on_branch(entries, Some(id)).pop() else {
            return text;
        };
        let mut held = self.0.lock().unwrap();
        for image in message.attachments {
            let Some(number) = image_number(&image.label) else {
                continue;
            };
            match held.held.get(&number) {
                Some(now) if *now == image => {}
                Some(_) => {
                    let old = format!("[{}]", image.label);
                    text = text.replace(&old, &held.add(image));
                }
                None => {
                    held.last = held.last.max(number);
                    held.held.insert(number, image);
                }
            }
        }
        text
    }
}

fn image_number(label: &str) -> Option<u32> {
    label.strip_prefix("Image #")?.parse().ok()
}

/// The numbers of the `[Image #1]` marks in `text`, with where each is.
fn marks(text: &str) -> impl Iterator<Item = (u32, Range<usize>)> + '_ {
    text.match_indices("[Image #").filter_map(|(at, _)| {
        let end = at + text[at..].find(']')?;
        Some((image_number(&text[at + 1..end])?, at..end + 1))
    })
}

/// How long the image mark that `text` ends with is, for deleting it as one.
pub(crate) fn mark_at_end(text: &str) -> Option<usize> {
    let (_, at) = marks(text).last()?;
    (at.end == text.len()).then_some(at.len())
}

/// The files `text` names when it is nothing but absolute paths of images, as terminals paste them: as they are,
/// quoted, or with backslashes before spaces.
fn image_paths(text: &str) -> Option<Vec<PathBuf>> {
    let text = text.trim();
    let image = |path: &str| {
        let path = Path::new(path);
        (path.is_absolute()
            && media_type_for_path(path.to_str()?)?.starts_with("image/")
            && path.is_file())
        .then(|| path.to_owned())
    };
    if let Some(path) = image(text) {
        return Some(vec![path]);
    }
    let words = shell_words(text)?;
    let paths: Option<Vec<PathBuf>> = words.iter().map(|word| image(word)).collect();
    paths.filter(|paths| !paths.is_empty())
}

/// `text` split at spaces as a shell does; `None` when a quote stays open.
fn shell_words(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None | Some('"'), '\\') => word.get_or_insert_default().push(chars.next()?),
            (None, c) if c.is_whitespace() => words.extend(word.take()),
            (_, c) => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    quote.is_none().then_some(words)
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
    /// A message that has the mark of one of these takes it along.
    pub(crate) pasted: Pasted,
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
                    let mut attachments = match e.kind {
                        hook::InputKind::Prompt => media
                            .pending
                            .lock()
                            .unwrap()
                            .remove(cx.session_id())
                            .unwrap_or_default(),
                        hook::InputKind::Steer => Vec::new(),
                        _ => return Some(e),
                    };
                    attachments.extend(media.pasted.within(&e.text));
                    if !attachments.is_empty() {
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

    #[test]
    fn pasted_paths_of_images_become_marks_and_other_text_stays() {
        let dir = std::env::temp_dir().join(format!("rho-paste-{}", manifatura::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.png"), dir.join("my shot.jpg"));
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        std::fs::write(dir.join("notes.txt"), b"n").unwrap();
        let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
        let pasted = Pasted::default();
        let paste = |text: &str| pasted.paste(text).map(Result::unwrap);

        assert_eq!(paste(&format!("{a}\n")).unwrap(), "[Image #1]");
        assert_eq!(paste(b).unwrap(), "[Image #2]");
        let escaped = b.replace(' ', "\\ ");
        assert_eq!(
            paste(&format!("{a} {escaped}")).unwrap(),
            "[Image #3] [Image #4]"
        );
        assert_eq!(paste(&format!("'{b}'")).unwrap(), "[Image #5]");
        for text in [
            "",
            "a.png",
            "it's",
            &format!("look at {a}"),
            &format!("{a}.gone.png"),
            dir.join("notes.txt").to_str().unwrap(),
        ] {
            assert_eq!(paste(text), None, "{text}");
        }

        // Read as pasted: the file may go.
        std::fs::remove_dir_all(&dir).unwrap();
        let found =
            pasted.within("[Image #2] and [Image #1], [Image #2] not [Image #99] [Image #x]");
        let labels: Vec<&str> = found.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(labels, ["Image #2", "Image #1"]);
        assert_eq!(found[0].source, MediaSource::Base64(encode_base64(b"b")));

        assert_eq!(mark_at_end("see [Image #12]"), Some(11));
        assert_eq!(mark_at_end("see [Image #12] "), None);
        assert_eq!(mark_at_end("[Image #1] see [x]"), None);
    }

    #[tokio::test]
    async fn an_image_goes_with_a_message_sent_while_the_model_works() {
        let p = ScriptedProvider::new().text("1").text("2");
        let media = MediaContext::default();
        media.pasted.0.lock().unwrap().add(shot("a").remove(0));
        let running: Arc<std::sync::OnceLock<manifatura::Session>> = Arc::default();
        let once = std::sync::Once::new();
        let steer = running.clone();
        let steers = Hooks::new().on(move |e: hook::Context, _: HookCx| {
            once.call_once(|| {
                let session = steer.get().unwrap();
                assert!(session.steer("and [Image #1]").is_some());
            });
            async move { e }
        });
        let rt = runtime(&p, &Arc::new(MemoryStore::new()));
        let agent = Agent::new("x").hooks(steers).hooks(media.hooks());
        let s = rt.session(&agent, SessionId::from("s"));
        assert!(running.set(s.clone()).is_ok());
        send(&media, &s, "look", "").await;
        assert_eq!(images(&p), ["", "a"]);
    }

    #[tokio::test]
    async fn a_recalled_message_keeps_its_images_and_their_numbers_never_mix() {
        let store = Arc::new(MemoryStore::new());
        let p = ScriptedProvider::new().text("1").text("2");
        let image = |name: &str| shot(name).remove(0);
        let media = MediaContext::default();
        media.pasted.0.lock().unwrap().add(image("a"));
        let rt = runtime(&p, &store);
        let s = rt.session(&Agent::new("x").hooks(media.hooks()), SessionId::from("s"));
        send(&media, &s, "look [Image #1]", "").await;
        send(&media, &s, "and now", "").await;
        assert_eq!(images(&p), ["a", ""]);

        let entries = s.entries().await.unwrap();
        let id = entries
            .iter()
            .find(
                |e| matches!(&e.record, Record::Message { message } if message.role == Role::User),
            )
            .unwrap()
            .id
            .clone();
        let source = |pasted: &Pasted, text: &str| pasted.within(text)[0].source.clone();
        // Another run has none of it yet: the number stays, and the next image comes after it.
        let later = Pasted::default();
        later.count_from(&entries);
        assert_eq!(
            later.recall(&entries, &id, "look [Image #1]"),
            "look [Image #1]"
        );
        assert_eq!(source(&later, "[Image #1]"), MediaSource::Url("a".into()));
        assert_eq!(later.0.lock().unwrap().add(image("b")), "[Image #2]");
        // One where the number is another image's by now.
        let other = Pasted::default();
        other.0.lock().unwrap().add(image("c"));
        let text = other.recall(&entries, &id, "look [Image #1]");
        assert_eq!(text, "look [Image #2]");
        assert_eq!(source(&other, &text), MediaSource::Url("a".into()));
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
