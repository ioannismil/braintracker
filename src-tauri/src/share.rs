//! Notes shared to the phone app from other apps (Android's Share menu).
//!
//! MainActivity.kt receives the share and copies it into the cache, one folder per share:
//! the shared files (named 0, 1, 2…) and then `share.json`, written last, which says what
//! they are:
//!
//! ```json
//! { "subject": "Page title", "text": "https://…", "files": [{ "path": "0", "name": "report.pdf", "type": "application/pdf" }] }
//! ```
//!
//! The app picks them up when it comes to the front (take_all): each becomes a new note, with
//! its files stored like screenshots and attachments, and the folder is removed.

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Deserialize, Default)]
#[serde(default)]
struct Shared {
    subject: String,
    text: String,
    files: Vec<SharedFile>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct SharedFile {
    path: String,
    /// The file's name in the app that shared it.
    pub name: String,
    #[serde(rename = "type")]
    mime: String,
}

impl SharedFile {
    /// The screenshot file type to store it as, or None for any other file (an attachment).
    pub fn image_ext(&self) -> Option<&'static str> {
        let from_name = self.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
        let from_type = self.mime.strip_prefix("image/").map(|t| t.to_ascii_lowercase());
        let ext = crate::IMAGE_EXTS
            .iter()
            .find(|e| from_type.as_deref() == Some(**e) || from_name.as_deref() == Some(**e))?;
        Some(if *ext == "jpeg" { "jpg" } else { ext })
    }
}

/// A new note made from a share.
#[derive(Serialize, Debug, PartialEq)]
pub struct SharedNote {
    pub title: String,
    pub body: String,
}

/// Turns every finished share in `inbox` into a note, oldest first, and removes them.
/// `store(bytes, file)` keeps a shared file and returns its stored name (None if it couldn't).
pub fn take_all(inbox: &Path, mut store: impl FnMut(&[u8], &SharedFile) -> Option<String>) -> Vec<SharedNote> {
    let Ok(dirs) = std::fs::read_dir(inbox) else { return Vec::new() };
    let mut dirs: Vec<_> = dirs.flatten().map(|d| d.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    let mut notes = Vec::new();
    for dir in dirs {
        let Ok(json) = std::fs::read_to_string(dir.join("share.json")) else {
            // Still being written, or left behind half-written long ago.
            let old = std::fs::metadata(&dir)
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|e| e.as_secs() > 3600));
            if old {
                let _ = std::fs::remove_dir_all(&dir);
            }
            continue;
        };
        let shared: Shared = serde_json::from_str(&json).unwrap_or_default();
        let mut stored = Vec::new();
        for f in &shared.files {
            // Only the plain names MainActivity gives the files: never a path elsewhere.
            if f.path.is_empty() || !f.path.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            if let Some(name) = std::fs::read(dir.join(&f.path)).ok().and_then(|bytes| store(&bytes, f)) {
                stored.push((f, name));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        if let Some(note) = to_note(&shared, &stored) {
            notes.push(note);
        }
    }
    notes
}

/// The note for one share: a browser's page title becomes the title and the link the notes;
/// a short line of text on its own becomes the title; files are shown below the text.
fn to_note(s: &Shared, files: &[(&SharedFile, String)]) -> Option<SharedNote> {
    let (subject, text) = (s.subject.trim(), s.text.trim());
    if subject.is_empty() && text.is_empty() && files.is_empty() {
        return None;
    }
    let one_line = !text.is_empty() && !text.contains('\n') && text.chars().count() <= 80 && !text.contains("://");
    let (title, mut body) = if !subject.is_empty() {
        (subject.to_string(), text.to_string())
    } else if one_line && files.is_empty() {
        (text.to_string(), String::new())
    } else {
        (String::new(), text.to_string())
    };
    for (f, stored) in files {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        let label: String = f.name.chars().filter(|c| !matches!(c, '[' | ']' | '\n' | '\r')).collect();
        let label = if label.trim().is_empty() { "file".to_string() } else { label.trim().to_string() };
        if f.image_ext().is_some() {
            body.push_str(&format!("![{label}](img:{stored})"));
        } else {
            body.push_str(&format!("[📎 {label}](img:{stored})"));
        }
    }
    Some(SharedNote { title: title.chars().take(200).collect(), body })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(inbox: &Path, n: &str, json: &str, files: &[(&str, &[u8])]) {
        let dir = inbox.join(n);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in files {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        if !json.is_empty() {
            std::fs::write(dir.join("share.json"), json).unwrap();
        }
    }

    #[test]
    fn shares_become_notes() {
        let inbox = std::env::temp_dir().join(format!("bt-share-test-{}", crate::sync::random_id()));
        // A link from a browser, a line of text, a photo with a caption, a document, and one
        // still being written.
        share(&inbox, "1", r#"{"subject":"Fixing DNS","text":"https://example.com/dns"}"#, &[]);
        share(&inbox, "2", r#"{"text":"restart the router first"}"#, &[]);
        share(&inbox, "3", r#"{"text":"the error","files":[{"path":"0","name":"Screenshot.jpg","type":"image/jpeg"}]}"#, &[("0", b"jpg")]);
        share(&inbox, "4", r#"{"files":[{"path":"0","name":"Report [final].pdf","type":"application/pdf"},{"path":"../x","name":"evil","type":""}]}"#, &[("0", b"pdf")]);
        share(&inbox, "5", "", &[("0", b"half")]);

        let mut seen = Vec::new();
        let notes = take_all(&inbox, |bytes, f| {
            seen.push((f.name.clone(), bytes.to_vec()));
            Some(format!("stored-{}", seen.len()))
        });
        assert_eq!(
            notes,
            [
                SharedNote { title: "Fixing DNS".into(), body: "https://example.com/dns".into() },
                SharedNote { title: "restart the router first".into(), body: "".into() },
                SharedNote { title: "".into(), body: "the error\n\n![Screenshot.jpg](img:stored-1)".into() },
                SharedNote { title: "".into(), body: "[📎 Report final.pdf](img:stored-2)".into() },
            ]
        );
        assert_eq!(seen.len(), 2, "the path outside the share's folder is never read");
        // Taken shares are gone; the unfinished one waits.
        assert!(!inbox.join("1").exists());
        assert!(inbox.join("5").exists());
        assert!(take_all(&inbox, |_, _| None).is_empty());
        let _ = std::fs::remove_dir_all(&inbox);
    }

    #[test]
    fn image_types() {
        let f = |name: &str, mime: &str| SharedFile { path: "0".into(), name: name.into(), mime: mime.into() }.image_ext();
        assert_eq!(f("a.jpg", "image/jpeg"), Some("jpg"));
        assert_eq!(f("photo", "image/jpeg"), Some("jpg"));
        assert_eq!(f("a.PNG", ""), Some("png"));
        assert_eq!(f("a.heic", "image/heic"), None, "kept as an attachment");
        assert_eq!(f("a.pdf", "application/pdf"), None);
    }
}
