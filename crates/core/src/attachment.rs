//! Files that come with a message (docs/tasks/DOGFOOD.md §3): stored by the hub, handed to
//! drivers as paths and described in events; never their bytes in the store.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Bytes of one text attachment a driver puts in the prompt itself; longer ones are named
/// by path instead.
pub const INLINE_TEXT_LIMIT: u64 = 256 * 1024;

/// Transport-only Markdown. Removed at the execution boundary, never user input.
pub const SESSION_SNAPSHOT: &str = "application/x-crossagents-session-snapshot";

/// A kind of file, as drivers and clients treat them: images go as image blocks to drivers that
/// take them, PDFs as document blocks or path references, small text inline in the prompt, and
/// audio/video/documents by path reference so agents can read or process them with tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    Pdf,
    /// Text and JSON: small ones are inlined, longer ones named by path.
    Text,
    Audio,
    Video,
    /// Office documents, archives, and other allowed binary files passed by path.
    File,
}

impl AttachmentKind {
    /// The kind of an allowed `mime` (`api_types::attachment_mime_ok`); `None` for others.
    pub fn of_mime(mime: &str) -> Option<Self> {
        let bare = mime.split(';').next().unwrap_or(mime).trim().to_ascii_lowercase();
        match bare.as_str() {
            "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "image/svg+xml" => Some(Self::Image),
            "application/pdf" => Some(Self::Pdf),
            "application/json"
            | "application/ld+json"
            | "application/xml"
            | "application/javascript"
            | "application/x-javascript"
            | "application/typescript"
            | "application/yaml"
            | "application/x-yaml"
            | "application/toml"
            | "application/sql"
            | "application/x-sh"
            | "application/rtf" => Some(Self::Text),
            "audio/mpeg"
            | "audio/mp3"
            | "audio/wav"
            | "audio/x-wav"
            | "audio/wave"
            | "audio/mp4"
            | "audio/x-m4a"
            | "audio/m4a"
            | "audio/ogg"
            | "audio/opus"
            | "audio/webm"
            | "audio/flac"
            | "audio/x-flac"
            | "audio/aac" => Some(Self::Audio),
            "video/mp4"
            | "video/webm"
            | "video/quicktime"
            | "video/x-m4v"
            | "video/ogg"
            | "video/x-matroska" => Some(Self::Video),
            "application/zip"
            | "application/x-zip-compressed"
            | "application/gzip"
            | "application/x-gzip"
            | "application/x-tar"
            | "application/msword"
            | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            | "application/vnd.ms-excel"
            | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            | "application/vnd.ms-powerpoint"
            | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            | "application/epub+zip" => Some(Self::File),
            _ if bare.starts_with("text/") => Some(Self::Text),
            _ => None,
        }
    }

    /// How a person names it in a message ("image", "PDF", "text", "audio", "video", "file").
    pub fn noun(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Pdf => "PDF",
            Self::Text => "text",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::File => "file",
        }
    }
}

/// The extension a stored file is kept under, from its type: images, audio, video, PDF and JSON
/// by their `mime`, text and generic files by the suffix their name carries (`txt`/`bin` when
/// missing). Only the extension is taken from the name, never the name itself, so nothing a
/// person calls a file can decide where it is written.
///
/// It matters because some CLIs (with-cli, Codex) open a file handed to them by its
/// extension and drop one that has none: `unsupported image format: , only PNG/JPG/...`.
pub fn ext_for<'a>(mime: &str, name: &'a str) -> &'a str {
    let safe_name_ext = || {
        name.rsplit_once('.')
            .map(|(_, ext)| ext)
            .filter(|ext| {
                !ext.is_empty() && ext.len() <= 16 && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            })
    };
    let bare = mime.split(';').next().unwrap_or(mime).trim();
    match bare {
        SESSION_SNAPSHOT => "md",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "image/svg+xml" => "svg",
        "application/pdf" => "pdf",
        "application/json" | "application/ld+json" => "json",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" => "m4a",
        "audio/ogg" => "ogg",
        "audio/opus" => "opus",
        "audio/webm" => "weba",
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/aac" => "aac",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "video/x-m4v" => "m4v",
        "video/ogg" => "ogv",
        "video/x-matroska" => "mkv",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/x-tar" => "tar",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "application/rtf" => "rtf",
        "application/epub+zip" => "epub",
        _ if bare.starts_with("text/")
            || matches!(
                bare,
                "application/xml"
                    | "application/javascript"
                    | "application/x-javascript"
                    | "application/typescript"
                    | "application/yaml"
                    | "application/x-yaml"
                    | "application/toml"
                    | "application/sql"
                    | "application/x-sh"
            ) =>
        {
            safe_name_ext().unwrap_or("txt")
        }
        // Not offered for messages; named all the same rather than left bare.
        _ => "bin",
    }
}

/// Which kinds of file an agent takes (docs/TODO.md §7). Other kinds are refused rather
/// than passed as a reference the agent cannot use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct AttachmentSupport {
    pub image: bool,
    pub pdf: bool,
    pub text: bool,
}

impl AttachmentSupport {
    pub const ALL: Self = Self {
        image: true,
        pdf: true,
        text: true,
    };
    /// Every driver can put text in the prompt; not all take images or documents.
    pub const TEXT_ONLY: Self = Self {
        image: false,
        pdf: false,
        text: true,
    };

    pub fn allows(self, kind: AttachmentKind) -> bool {
        match kind {
            AttachmentKind::Image => self.image,
            AttachmentKind::Pdf => self.pdf,
            // Audio, video and general files are handed as local file references when the driver
            // accepts text prompts, so agents can inspect, transcribe or process them via tools.
            AttachmentKind::Text
            | AttachmentKind::Audio
            | AttachmentKind::Video
            | AttachmentKind::File => self.text,
        }
    }

    /// The kinds it takes, in the order messages name them.
    pub fn kinds(self) -> Vec<AttachmentKind> {
        [
            (self.image, AttachmentKind::Image),
            (self.pdf, AttachmentKind::Pdf),
            (self.text, AttachmentKind::Text),
        ]
        .into_iter()
        .filter_map(|(takes, kind)| takes.then_some(kind))
        .collect()
    }
}

impl Default for AttachmentSupport {
    fn default() -> Self {
        Self::TEXT_ONLY
    }
}

/// A file sent with a message, as kept on disk by the hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Attachment {
    /// The content's sha256, lowercase hex.
    pub id: String,
    pub name: String,
    pub mime: String,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub size: u64,
    /// Where the hub keeps it.
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    pub path: PathBuf,
}

impl Attachment {
    pub fn is_image(&self) -> bool {
        self.kind() == Some(AttachmentKind::Image)
    }

    pub fn is_pdf(&self) -> bool {
        self.kind() == Some(AttachmentKind::Pdf)
    }

    pub fn is_audio(&self) -> bool {
        self.kind() == Some(AttachmentKind::Audio)
    }

    pub fn is_video(&self) -> bool {
        self.kind() == Some(AttachmentKind::Video)
    }

    /// Text a driver can put in the prompt as it is.
    pub fn is_text(&self) -> bool {
        self.kind() == Some(AttachmentKind::Text)
    }

    /// The kind drivers think in (docs/TODO.md §7).
    pub fn kind(&self) -> Option<AttachmentKind> {
        AttachmentKind::of_mime(&self.mime)
    }

    /// The file's contents as text, when it is text and small enough to inline.
    pub fn inline_text(&self) -> Option<String> {
        if !self.is_text() || self.size > INLINE_TEXT_LIMIT {
            return None;
        }
        let bytes = std::fs::read(&self.path).ok()?;
        String::from_utf8(bytes).ok()
    }

    /// One line naming the file for an agent that reads it itself.
    pub fn reference(&self) -> String {
        format!(
            "[attached file: {} ({}, {} bytes) at {}]",
            self.name,
            self.mime,
            self.size,
            self.path.display()
        )
    }

    /// The text wrapped as one file for the prompt.
    pub fn as_file_block(&self, text: &str) -> String {
        format!("<file name=\"{}\">\n{text}\n</file>", self.name)
    }
}

/// What one turn is asked: the message and its files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    pub attachments: Vec<Attachment>,
}

impl Prompt {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    /// The message with every attachment written in: small text files inline, the others
    /// as references to their paths. For drivers that take text only.
    pub fn with_references(&self) -> String {
        let mut out = self.text.clone();
        for a in &self.attachments {
            out.push_str("\n\n");
            match a.inline_text() {
                Some(text) => out.push_str(&a.as_file_block(&text)),
                None => out.push_str(&a.reference()),
            }
        }
        out
    }
}

/// Whether `path` is a file under `dir` (after resolving `..` and links).
pub fn is_within(dir: &Path, path: &Path) -> bool {
    match (dir.canonicalize(), path.canonicalize()) {
        (Ok(dir), Ok(path)) => path.starts_with(dir),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(dir: &Path, name: &str, mime: &str, body: &[u8]) -> Attachment {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        Attachment {
            id: "x".into(),
            name: name.into(),
            mime: mime.into(),
            size: body.len() as u64,
            path,
        }
    }

    #[test]
    fn text_files_go_inline_and_others_by_path() {
        let dir = std::env::temp_dir().join(format!("ca-attach-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let prompt = Prompt {
            text: "look".into(),
            attachments: vec![
                file(&dir, "notes.md", "text/markdown", b"# hi"),
                file(&dir, "shot.png", "image/png", b"\x89PNG"),
            ],
        };
        let text = prompt.with_references();
        assert!(
            text.starts_with("look\n\n<file name=\"notes.md\">\n# hi\n</file>"),
            "{text}"
        );
        assert!(
            text.contains("[attached file: shot.png (image/png, 4 bytes) at "),
            "{text}"
        );
        assert!(prompt.attachments[1].is_image());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A stored file is named from its type: from the `mime` for images and documents, from
    /// the name's suffix for text, and only ever an extension, never the name itself.
    #[test]
    fn a_stored_file_gets_a_safe_extension() {
        assert_eq!(ext_for("image/png", "shot"), "png");
        assert_eq!(ext_for("image/jpeg", "x.png"), "jpg");
        assert_eq!(ext_for("image/gif", "x"), "gif");
        assert_eq!(ext_for("image/webp", "x"), "webp");
        assert_eq!(ext_for("application/pdf", "notes"), "pdf");
        assert_eq!(ext_for("application/json", "x"), "json");
        assert_eq!(ext_for(SESSION_SNAPSHOT,"snapshot"),"md");
        assert_eq!(ext_for("text/markdown", "notes.md"), "md");
        assert_eq!(ext_for("text/plain", "plain"), "txt");
        assert_eq!(ext_for("text/plain", "notes.txt"), "txt");
        // A name cannot decide where the file goes, nor what its extension looks like.
        assert_eq!(ext_for("text/plain", "../../etc/passwd"), "txt");
        assert_eq!(ext_for("text/plain", "trailing."), "txt");
        assert_eq!(ext_for("text/plain", "a.b c"), "txt");
        assert_eq!(ext_for("application/x-msdownload", "a.exe"), "bin");
    }

    #[test]
    fn kinds_and_what_an_agent_takes() {
        assert_eq!(
            AttachmentKind::of_mime("image/webp"),
            Some(AttachmentKind::Image)
        );
        assert_eq!(
            AttachmentKind::of_mime("application/pdf"),
            Some(AttachmentKind::Pdf)
        );
        assert_eq!(
            AttachmentKind::of_mime("text/markdown"),
            Some(AttachmentKind::Text)
        );
        assert_eq!(
            AttachmentKind::of_mime("application/json"),
            Some(AttachmentKind::Text)
        );
        assert_eq!(
            AttachmentKind::of_mime("audio/mpeg"),
            Some(AttachmentKind::Audio)
        );
        assert_eq!(
            AttachmentKind::of_mime("video/mp4"),
            Some(AttachmentKind::Video)
        );
        assert_eq!(
            AttachmentKind::of_mime("application/zip"),
            Some(AttachmentKind::File)
        );
        assert_eq!(
            AttachmentKind::of_mime("image/bmp"),
            Some(AttachmentKind::Image)
        );
        assert_eq!(AttachmentKind::of_mime("application/x-msdownload"), None);

        assert!(AttachmentSupport::ALL.allows(AttachmentKind::Pdf));
        assert!(AttachmentSupport::TEXT_ONLY.allows(AttachmentKind::Audio));
        assert!(AttachmentSupport::TEXT_ONLY.allows(AttachmentKind::Video));
        assert!(AttachmentSupport::TEXT_ONLY.allows(AttachmentKind::File));
        assert!(!AttachmentSupport::TEXT_ONLY.allows(AttachmentKind::Image));
        assert!(AttachmentSupport::TEXT_ONLY.allows(AttachmentKind::Text));
        assert_eq!(
            AttachmentSupport::TEXT_ONLY.kinds(),
            vec![AttachmentKind::Text]
        );
        assert_eq!(
            AttachmentSupport::ALL.kinds(),
            vec![
                AttachmentKind::Image,
                AttachmentKind::Pdf,
                AttachmentKind::Text
            ]
        );
    }
}
