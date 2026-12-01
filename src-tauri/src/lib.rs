mod cli;
// Parts of these only the desktop uses (the command line, backups, Windows OCR).
#[cfg_attr(mobile, allow(dead_code))]
mod db;
#[cfg_attr(mobile, allow(dead_code))]
mod ocr;
mod prefs;
mod selection;
// Shares from other apps: only the phone app receives them.
#[cfg_attr(desktop, allow(dead_code))]
mod share;
#[cfg_attr(mobile, allow(dead_code))]
mod sync;

#[cfg(desktop)]
mod backup;
#[cfg(desktop)]
mod desktop;
#[cfg(desktop)]
mod import;
#[cfg(desktop)]
mod inbox;
#[cfg(desktop)]
mod updates;

use db::{Db, Entry, EntrySummary, TagCount};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{
    http::{Response, StatusCode},
    ipc::{InvokeBody, Request},
    AppHandle, Emitter, Manager, Runtime, State,
};

pub(crate) type CmdResult<T> = Result<T, String>;

pub(crate) fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}


// ---------- data location (installed vs portable) ----------

/// Portable mode: a `portable.txt` next to the exe keeps everything in `<exe folder>\data`.
fn portable_dir() -> Option<&'static PathBuf> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
        exe_dir.join("portable.txt").exists().then(|| exe_dir.join("data"))
    })
    .as_ref()
}

/// The data folder without a running app (for the `bt` command line): the same place Tauri's
/// app_data_dir() uses — %APPDATA%, ~/.local/share or ~/Library/Application Support.
pub(crate) fn standalone_data_dir() -> Option<PathBuf> {
    if let Some(d) = portable_dir() {
        return Some(d.clone());
    }
    const ID: &str = "com.braintracker.app";
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = if cfg!(windows) {
        env("APPDATA")?
    } else if cfg!(target_os = "macos") {
        env("HOME")?.join("Library/Application Support")
    } else {
        env("XDG_DATA_HOME").or_else(|| env("HOME").map(|h| h.join(".local/share")))?
    };
    Some(base.join(ID))
}

fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    match portable_dir() {
        Some(d) => Ok(d.clone()),
        None => app.path().app_data_dir().map_err(err),
    }
}

fn images_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = data_dir(app)?.join("images");
    std::fs::create_dir_all(&dir).map_err(err)?;
    Ok(dir)
}

/// Only plain file names we generated ourselves: no paths, no "..".
fn safe_image_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("..")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_names_are_safe_and_readable() {
        let n = |s: &str| attachment_file_name(s, "1-0-abc");
        assert_eq!(n("My Report (v2).PDF"), "1-0-abc-My_Report_v2.pdf");
        assert_eq!(n("C:\\Users\\me\\..\\setup.tar.gz"), "1-0-abc-setup_tar.gz");
        assert_eq!(n("../../etc/passwd"), "1-0-abc-passwd");
        assert_eq!(n(".env"), "1-0-abc-env");
        assert_eq!(n("Αρχείο.txt"), "1-0-abc-file.txt");
        assert_eq!(n(""), "1-0-abc-file");
        for s in ["a..b", "..", "x.y.z", "名前.docx", "a b c"] {
            assert!(safe_image_name(&n(s)), "{s} → {}", n(s));
        }
        assert!(is_image_name("1-0-abc.PNG") && !is_image_name("1-0-abc-report.pdf"));
        assert!(runs_code("1-0-abc-setup.EXE") && runs_code("x.ps1") && !runs_code("x.pdf"));
        assert_eq!(percent_decode("Report%20%CE%91.pdf"), "Report Α.pdf");
        assert_eq!(percent_decode("100%"), "100%");
    }
}

fn image_mime(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => "application/octet-stream",
    }
}

// ---------- entry commands ----------

#[tauri::command]
fn list_entries(
    db: State<Db>,
    query: Option<String>,
    tag: Option<String>,
) -> CmdResult<Vec<EntrySummary>> {
    let conn = db.0.lock().map_err(err)?;
    db::list_entries(&conn, query.as_deref(), tag.as_deref()).map_err(err)
}

/// Entries matching any of the words, best first — what quick search shows when no entry
/// has all of them (e.g. when searching for a whole error message).
#[tauri::command]
fn search_any(db: State<Db>, query: String) -> CmdResult<Vec<EntrySummary>> {
    let conn = db.0.lock().map_err(err)?;
    db::search_any(&conn, &query).map_err(err)
}

/// For when a search finds nothing: the same search with misspelled words swapped for the
/// closest ones in the notes (None if that finds nothing either).
#[tauri::command]
fn search_fuzzy(db: State<Db>, query: String, tag: Option<String>) -> CmdResult<Option<db::FuzzyResult>> {
    let conn = db.0.lock().map_err(err)?;
    db::search_fuzzy(&conn, &query, tag.as_deref()).map_err(err)
}

#[tauri::command]
fn get_entry(db: State<Db>, id: i64) -> CmdResult<Option<Entry>> {
    let conn = db.0.lock().map_err(err)?;
    db::get_entry(&conn, id).map_err(err)
}

#[tauri::command]
fn create_entry(
    db: State<Db>,
    title: Option<String>,
    body: Option<String>,
    tags: Option<Vec<String>>,
) -> CmdResult<Entry> {
    let conn = db.0.lock().map_err(err)?;
    db::create_entry(
        &conn,
        title.as_deref().unwrap_or(""),
        body.as_deref().unwrap_or(""),
        &tags.unwrap_or_default(),
    )
    .map_err(err)
}

/// Saves an entry from the editor. `base_updated_at` is the version the window last loaded:
/// if the entry changed since (e.g. `bt edit`), nothing is written and the current entry
/// comes back as a conflict for the window to merge. `keep_previous` puts the version being
/// replaced in the edit history whatever the timing.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn update_entry(
    app: AppHandle,
    db: State<Db>,
    id: i64,
    title: String,
    body: String,
    tags: Vec<String>,
    base_updated_at: Option<i64>,
    keep_previous: Option<bool>,
) -> CmdResult<db::Save> {
    let saved = {
        let conn = db.0.lock().map_err(err)?;
        db::save_entry(&conn, id, &title, &body, &tags, base_updated_at, keep_previous.unwrap_or(false)).map_err(err)?
    };
    if matches!(saved, db::Save::Saved(_)) {
        let _ = app.emit("entry-updated", id); // popped-out copies refresh
    }
    Ok(saved)
}

#[tauri::command]
fn set_pinned(db: State<Db>, id: i64, pinned: bool) -> CmdResult<()> {
    let conn = db.0.lock().map_err(err)?;
    db::set_pinned(&conn, id, pinned).map_err(err)
}

/// Moves an entry to the trash (kept for 30 days).
#[tauri::command]
fn delete_entry(db: State<Db>, id: i64) -> CmdResult<()> {
    let conn = db.0.lock().map_err(err)?;
    db::trash_entry(&conn, id).map_err(err)
}

/// Deletes for good — used for blank entries you created and abandoned.
#[tauri::command]
fn discard_entry(db: State<Db>, id: i64) -> CmdResult<()> {
    let conn = db.0.lock().map_err(err)?;
    db::purge_entry(&conn, id).map_err(err)
}

#[tauri::command]
fn list_tags(db: State<Db>) -> CmdResult<Vec<TagCount>> {
    let conn = db.0.lock().map_err(err)?;
    db::list_tags(&conn).map_err(err)
}

/// Renames a tag on every note (renaming to an existing tag merges them). Returns how many
/// notes changed; windows reload, and the change syncs like any edit.
#[tauri::command]
fn rename_tag(app: AppHandle, db: State<Db>, from: String, to: String) -> CmdResult<usize> {
    let changed = {
        let conn = db.0.lock().map_err(err)?;
        db::rename_tag(&conn, &from, &to).map_err(err)?
    };
    let _ = app.emit("outside-change", ());
    Ok(changed)
}

/// Removes a tag from every note (the notes stay). Returns how many notes changed.
#[tauri::command]
fn delete_tag(app: AppHandle, db: State<Db>, tag: String) -> CmdResult<usize> {
    let changed = {
        let conn = db.0.lock().map_err(err)?;
        db::delete_tag(&conn, &tag).map_err(err)?
    };
    let _ = app.emit("outside-change", ());
    Ok(changed)
}

// ---------- trash ----------

#[tauri::command]
fn list_trash(db: State<Db>) -> CmdResult<Vec<db::TrashItem>> {
    let conn = db.0.lock().map_err(err)?;
    db::list_trash(&conn).map_err(err)
}

#[tauri::command]
fn trash_count(db: State<Db>) -> CmdResult<i64> {
    let conn = db.0.lock().map_err(err)?;
    db::trash_count(&conn).map_err(err)
}

#[tauri::command]
fn restore_entry(db: State<Db>, id: i64) -> CmdResult<()> {
    let conn = db.0.lock().map_err(err)?;
    db::restore_entry(&conn, id).map_err(err)
}

#[tauri::command]
fn purge_entry(db: State<Db>, id: i64) -> CmdResult<()> {
    let conn = db.0.lock().map_err(err)?;
    db::purge_entry(&conn, id).map_err(err)
}

#[tauri::command]
fn empty_trash(db: State<Db>) -> CmdResult<usize> {
    let conn = db.0.lock().map_err(err)?;
    db::purge_trash(&conn, 0).map_err(err)
}

// ---------- history ----------

#[tauri::command]
fn list_versions(db: State<Db>, entry_id: i64) -> CmdResult<Vec<db::VersionSummary>> {
    let conn = db.0.lock().map_err(err)?;
    db::list_versions(&conn, entry_id).map_err(err)
}

#[tauri::command]
fn get_version(db: State<Db>, id: i64) -> CmdResult<Option<db::Version>> {
    let conn = db.0.lock().map_err(err)?;
    db::get_version(&conn, id).map_err(err)
}

#[tauri::command]
fn restore_version(app: AppHandle, db: State<Db>, entry_id: i64, version_id: i64) -> CmdResult<Option<Entry>> {
    let restored = {
        let conn = db.0.lock().map_err(err)?;
        db::restore_version(&conn, entry_id, version_id).map_err(err)?
    };
    let _ = app.emit("entry-updated", entry_id);
    Ok(restored)
}

// ---------- images ----------

static IMAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Saves image bytes into the images folder under a fresh unique name.
fn store_image(app: &AppHandle, bytes: &[u8], ext: &str) -> Result<String, String> {
    let ext = ext.to_ascii_lowercase();
    let ext = match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" => ext,
        _ => "png".into(),
    };
    let name = format!("{}.{ext}", unique_prefix());
    std::fs::write(images_dir(app)?.join(&name), bytes).map_err(err)?;
    ocr::queue(app, &name); // read its text in the background, for search
    Ok(name)
}

/// The start of a new file name in the images folder: "1733059200000-0-a1b2c3".
fn unique_prefix() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let n = IMAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    // A few random letters too: the phone and the PC both make names, and synced files
    // must never clash.
    format!("{ms}-{n}-{}", &sync::random_id()[..6])
}

/// Screenshot file types: everything else in the images folder is an attached file.
pub(crate) const IMAGE_EXTS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "bmp"];

pub(crate) fn is_image_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| IMAGE_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
}

// ---------- attached files ----------
//
// Attached files live in the images folder beside the screenshots, and notes link to them
// the same way (`[📎 report.pdf](img:<file>)`, where a screenshot is `![…](img:<file>)`), so
// sync, backups, export, import and cleaning up unused files all carry them along.

/// Largest file that can be attached (phone sync moves a file in one piece, up to 64 MB).
pub(crate) const MAX_ATTACHMENT: usize = 50 * 1024 * 1024;

/// Saves an attached file under a fresh unique name that keeps its own name readable.
pub(crate) fn store_attachment(app: &AppHandle, bytes: &[u8], original: &str) -> Result<String, String> {
    if bytes.len() > MAX_ATTACHMENT {
        return Err(format!("{original} is larger than 50 MB, too big to attach."));
    }
    let name = attachment_file_name(original, &unique_prefix());
    std::fs::write(images_dir(app)?.join(&name), bytes).map_err(err)?;
    Ok(name)
}

/// "My Report (v2).PDF" → "<unique>-My_Report_v2.pdf": only letters, digits, `-` and `_`
/// (so it's always a safe_image_name), the original name shortened, the type kept.
fn attachment_file_name(original: &str, unique: &str) -> String {
    let base = original.rsplit(['/', '\\']).next().unwrap_or("");
    let (stem, ext) = match base.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, e),
        _ => (base, ""),
    };
    let clean = |s: &str, max: usize| -> String {
        let mapped: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
        let mut out = String::new();
        for c in mapped.chars() {
            if !(c == '_' && out.ends_with('_')) {
                out.push(c);
            }
        }
        out.trim_matches('_').chars().take(max).collect()
    };
    let stem = Some(clean(stem, 40)).filter(|s| !s.is_empty()).unwrap_or_else(|| "file".into());
    match clean(ext, 10).to_ascii_lowercase() {
        e if e.is_empty() => format!("{unique}-{stem}"),
        e => format!("{unique}-{stem}.{e}"),
    }
}

/// `%XX` escapes (from encodeURIComponent) back to text.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Receives a file's bytes (header `x-name` = its name, percent-encoded) and attaches it;
/// returns the stored file name.
#[tauri::command]
fn save_attachment(app: AppHandle, request: Request<'_>) -> CmdResult<String> {
    let bytes = body_bytes(&request)?;
    let name = request.headers().get("x-name").and_then(|v| v.to_str().ok()).map(percent_decode).unwrap_or_default();
    store_attachment(&app, &bytes, &name)
}

/// Programs and scripts: an attached one is shown in its folder rather than opened, so
/// clicking a file that came with a note (imported, synced) can never run it.
fn runs_code(name: &str) -> bool {
    const KINDS: &[&str] = &[
        "exe", "com", "bat", "cmd", "ps1", "psm1", "psd1", "ps1xml", "vbs", "vbe", "js", "jse", "wsf", "wsh", "ws",
        "msi", "msp", "mst", "scr", "pif", "lnk", "url", "reg", "hta", "cpl", "jar", "msc", "inf", "scf", "sct",
        "dll", "sys", "application", "appref-ms", "gadget", "library-ms", "settingcontent-ms", "py", "pyw", "sh",
        "apk", "appx", "msix", "xll", "appimage", "run", "desktop", "deb", "rpm",
    ];
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    KINDS.contains(&ext.as_str())
}

/// Opens an attached file in the app that usually opens that kind of file (programs and
/// scripts are shown in their folder instead, see runs_code).
#[tauri::command]
fn open_attachment(app: AppHandle, name: String) -> CmdResult<()> {
    use tauri_plugin_opener::OpenerExt;
    if !safe_image_name(&name) {
        return Err("That isn’t an attached file.".into());
    }
    let path = images_dir(&app)?.join(&name);
    if !path.is_file() {
        return Err("This file isn’t on this device yet: it comes over with the next sync.".into());
    }
    #[cfg(desktop)]
    if runs_code(&name) {
        app.opener().reveal_item_in_dir(&path).map_err(err)
    } else {
        open_outside(&app, &path.to_string_lossy(), false)
    }
    // On a phone, MainActivity.kt hands the file to an app that can show it.
    #[cfg(mobile)]
    if runs_code(&name) {
        Err("Program files can’t be opened from a note on the phone.".into())
    } else {
        app.opener().open_url(format!("btopen:{name}"), None::<&str>).map_err(err)
    }
}

/// Opens a web or email link from a note (or the update banner) in the usual app for it.
#[tauri::command]
fn open_link(app: AppHandle, url: String) -> CmdResult<()> {
    let lower = url.to_ascii_lowercase();
    if !["http://", "https://", "mailto:"].iter().any(|s| lower.starts_with(s)) {
        return Err("Only web and email links can be opened.".into());
    }
    open_outside(&app, &url, true)
}

/// Opens a file or web address in the app that usually opens it. From the AppImage, xdg-open
/// runs with the system's own environment (see updates::leave_appimage).
fn open_outside(app: &AppHandle, target: &str, is_url: bool) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if std::env::var_os("APPIMAGE").is_some() {
        use std::process::{Command, Stdio};
        let mut cmd = Command::new("xdg-open");
        cmd.arg(target).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        updates::leave_appimage(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("Couldn’t open it: {e}"))?;
        std::thread::spawn(move || child.wait());
        return Ok(());
    }
    use tauri_plugin_opener::OpenerExt;
    if is_url {
        app.opener().open_url(target, None::<&str>)
    } else {
        app.opener().open_path(target, None::<&str>)
    }
    .map_err(err)
}

/// Notes shared to the phone app from other apps (Android's Share menu), files stored.
#[cfg(mobile)]
#[tauri::command]
fn take_shared(app: AppHandle) -> CmdResult<Vec<share::SharedNote>> {
    let inbox = app.path().app_cache_dir().map_err(err)?.join("shared");
    Ok(share::take_all(&inbox, |bytes, file| match file.image_ext() {
        Some(ext) => store_image(&app, bytes, ext).ok(),
        None => store_attachment(&app, bytes, &file.name).ok(),
    }))
}

/// A file's bytes sent from the page with `invoke(cmd, uint8Array)`. On Windows they arrive as
/// they are; Android's webview hands them over as JSON instead: a Uint8Array becomes
/// `{"0":137,"1":80,…}` (or a plain array of numbers), which is turned back into bytes here.
fn body_bytes<'a>(request: &'a Request<'_>) -> Result<std::borrow::Cow<'a, [u8]>, String> {
    use serde_json::Value;
    let byte = |v: &Value| v.as_u64().filter(|n| *n <= 255).map(|n| n as u8);
    match request.body() {
        InvokeBody::Raw(bytes) => Some(std::borrow::Cow::Borrowed(bytes.as_slice())),
        InvokeBody::Json(Value::Array(items)) => items.iter().map(byte).collect::<Option<Vec<u8>>>().map(Into::into),
        InvokeBody::Json(Value::Object(map)) => {
            let mut out = vec![0u8; map.len()];
            let filled = map.iter().all(|(k, v)| match (k.parse::<usize>().ok().filter(|i| *i < out.len()), byte(v)) {
                (Some(i), Some(b)) => {
                    out[i] = b;
                    true
                }
                _ => false,
            });
            filled.then(|| out.into())
        }
        _ => None,
    }
    .ok_or_else(|| "expected the file's bytes".to_string())
}

/// Receives raw image bytes (header `x-ext` = file extension) and returns the stored file name.
#[tauri::command]
fn save_image(app: AppHandle, request: Request<'_>) -> CmdResult<String> {
    let bytes = body_bytes(&request)?;
    let ext = request
        .headers()
        .get("x-ext")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("png")
        .to_string();
    store_image(&app, &bytes, &ext)
}

/// Stores the image on the clipboard and returns its file name, or None if there's no image.
/// On Linux, WebKitGTK hands a pasted screenshot to the page empty or not at all, so the page
/// asks for it here instead.
#[tauri::command]
fn debug_log(msg: String) {
    eprintln!("[debug] {msg}");
}

#[tauri::command]
async fn paste_clipboard_image(app: AppHandle) -> CmdResult<Option<String>> {
    eprintln!("[debug] paste_clipboard_image called");
    #[cfg(target_os = "linux")]
    {
        use gtk::prelude::*;
        let (tx, rx) = std::sync::mpsc::channel();
        // GTK's clipboard belongs to the main thread; the image arrives in a callback.
        app.run_on_main_thread(move || {
            let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
            let targets = clipboard.wait_for_targets().unwrap_or_default();
            eprintln!("[debug] targets: {:?}", targets.iter().map(|t| t.name().to_string()).collect::<Vec<_>>());
            // A PNG as it is (screenshots are put on the clipboard as PNG); any other image
            // format through GTK, which turns it into a PNG.
            clipboard.request_contents(&gtk::gdk::Atom::intern("image/png"), move |clipboard, data| {
                let png = data.data();
                eprintln!("[debug] image/png: {} bytes", png.len());
                if !png.is_empty() {
                    let _ = tx.send(Some(png));
                    return;
                }
                clipboard.request_image(move |_, image| {
                    eprintln!("[debug] request_image: {}", image.is_some());
                    let _ = tx.send(image.and_then(|p| p.save_to_bufferv("png", &[]).ok()));
                });
            });
        })
        .map_err(err)?;
        match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Some(png)) => store_image(&app, &png, "png").map(Some),
            Ok(None) => {
                eprintln!("[debug] no image on the clipboard");
                Ok(None)
            }
            Err(_) => Err("Couldn’t read the pasted image.".into()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = app;
        Ok(None)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UnusedImages {
    count: usize,
    bytes: u64,
}

/// Screenshots in the images folder that no entry, trashed entry or old version uses.
fn unused_image_files(app: &AppHandle) -> Result<Vec<(PathBuf, u64)>, String> {
    let used = {
        let db = app.state::<Db>();
        let conn = db.0.lock().map_err(err)?;
        db::referenced_images(&conn).map_err(err)?
    };
    let mut out = Vec::new();
    for e in std::fs::read_dir(images_dir(app)?).map_err(err)?.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if path.is_file() && safe_image_name(&name) && !used.contains(&name) {
            out.push((path, e.metadata().map(|m| m.len()).unwrap_or(0)));
        }
    }
    Ok(out)
}

#[tauri::command]
fn find_unused_images(app: AppHandle) -> CmdResult<UnusedImages> {
    let files = unused_image_files(&app)?;
    Ok(UnusedImages { count: files.len(), bytes: files.iter().map(|f| f.1).sum() })
}

#[tauri::command]
fn delete_unused_images(app: AppHandle) -> CmdResult<UnusedImages> {
    let files = unused_image_files(&app)?;
    let mut done = UnusedImages { count: 0, bytes: 0 };
    let mut removed = Vec::new();
    for (path, size) in files {
        if std::fs::remove_file(&path).is_ok() {
            done.count += 1;
            done.bytes += size;
            removed.extend(path.file_name().map(|n| n.to_string_lossy().into_owned()));
        }
    }
    if let Ok(conn) = app.state::<Db>().0.lock() {
        let _ = db::forget_image_text(&conn, &removed);
    }
    Ok(done)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AppInfo {
    data_dir: String,
    portable: bool,
    version: String,
}

#[tauri::command]
fn app_info(app: AppHandle) -> CmdResult<AppInfo> {
    Ok(AppInfo {
        data_dir: data_dir(&app)?.display().to_string(),
        portable: portable_dir().is_some(),
        version: app.package_info().version.to_string(),
    })
}

// ---------- offline mode, command placeholders ----------

#[tauri::command]
fn get_offline(app: AppHandle) -> bool {
    prefs::is_offline(&app)
}

#[tauri::command]
fn set_offline(app: AppHandle, enabled: bool) -> CmdResult<bool> {
    prefs::set_offline(&app, enabled)?;
    #[cfg(desktop)]
    sync::server::refresh(&app); // offline mode stops phone sync too
    let _ = app.emit("offline-changed", enabled);
    Ok(enabled)
}

#[tauri::command]
fn get_placeholders(app: AppHandle) -> prefs::PlaceholderConfig {
    prefs::placeholders(&app)
}

#[tauri::command]
fn set_placeholders(app: AppHandle, config: prefs::PlaceholderConfig) -> CmdResult<prefs::PlaceholderConfig> {
    prefs::set_placeholders(&app, config)
}

#[tauri::command]
fn remember_placeholders(app: AppHandle, values: std::collections::HashMap<String, String>) -> CmdResult<()> {
    prefs::remember(&app, values)
}

#[cfg(desktop)]
/// Opens (and if needed creates or upgrades) the database in the data folder: the same
/// folder app_data_dir() gives, or `data` beside the exe in portable mode.
fn open_database() -> Result<rusqlite::Connection, String> {
    let dir = standalone_data_dir().ok_or("can’t find the data folder")?;
    std::fs::create_dir_all(&dir).map_err(err)?;
    db::open(&dir.join("braintracker.db")).map_err(err)
}

/// Entry point of the `bt` console program (src/bin/bt.rs).
pub fn console_main() -> i32 {
    cli::console_main()
}

/// Serves pasted images to the webview at http://btimg.localhost/<name>.
fn serve_image<R: Runtime>(ctx: tauri::UriSchemeContext<'_, R>, request: tauri::http::Request<Vec<u8>>) -> Response<Vec<u8>> {
    let name = request.uri().path().trim_start_matches('/').to_string();
    let not_found = || Response::builder().status(StatusCode::NOT_FOUND).body(Vec::new()).unwrap();
    if !safe_image_name(&name) {
        return not_found();
    }
    let dir = match portable_dir() {
        Some(d) => d.clone(),
        None => match ctx.app_handle().path().app_data_dir() {
            Ok(d) => d,
            Err(_) => return not_found(),
        },
    };
    match std::fs::read(dir.join("images").join(&name)) {
        Ok(bytes) => Response::builder()
            .header("Content-Type", image_mime(&name))
            .header("Cache-Control", "max-age=31536000, immutable")
            .body(bytes)
            .unwrap(),
        Err(_) => not_found(),
    }
}

#[cfg(desktop)]
pub fn run() {
    // Commands like `braintracker search docker` run in the terminal and exit; only a plain
    // launch or `--open` starts the app.
    let args: Vec<String> = std::env::args().collect();
    let gui_action = match cli::parse(&args) {
        cli::Parsed::Info(text) => return cli::print_out(&text),
        cli::Parsed::Error(e) => {
            cli::print_err(&e);
            std::process::exit(2);
        }
        cli::Parsed::Headless(cmd, json) => std::process::exit(cli::execute(cmd, json)),
        cli::Parsed::Gui(action) => action,
    };

    // Portable mode also keeps WebView2's cache beside the exe instead of in %LOCALAPPDATA%
    // (unless something driving the app, e.g. an automated test, already chose a folder).
    let chosen = std::env::var_os("WEBVIEW2_USER_DATA_FOLDER").is_some()
        || std::env::var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").is_ok_and(|a| a.contains("--user-data-dir"));
    if let Some(dir) = portable_dir().filter(|_| !chosen) {
        let webview = dir.join("webview");
        let _ = std::fs::create_dir_all(&webview);
        std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", webview);
    }

    // On Linux, WebKitGTK's GPU-buffer renderer leaves the window blank with some graphics
    // drivers and in virtual machines (and WSL). Rendering without it works everywhere, and
    // a note-taking window doesn't need it. Set the variable to 0 to use it anyway.
    #[cfg(target_os = "linux")]
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }

    let db = match open_database() {
        Ok(conn) => Db::new(conn),
        Err(e) => {
            cli::print_err(&format!("can’t open your notes: {e}"));
            std::process::exit(1);
        }
    };
    desktop::run(gui_action, db);
}

/// The phone app: the same notes, a layout for touch (src/mobile/), and sync with the PC over
/// Wi-Fi instead of the desktop's tray, shortcuts and popups.
#[cfg(mobile)]
#[tauri::mobile_entry_point]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_barcode_scanner::init())
        .register_uri_scheme_protocol("btimg", serve_image)
        .setup(|app| {
            // On a phone the data folder is only known once the app is running.
            let dir = data_dir(app.handle())?;
            std::fs::create_dir_all(&dir)?;
            let conn = db::open(&dir.join("braintracker.db"))?;
            let _ = db::purge_expired_trash(&conn);
            app.manage(Db::new(conn));
            sync::client::start(app.handle().clone());
            let _ = app.emit("db-ready", ());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            db_ready,
            list_entries,
            search_any,
            search_fuzzy,
            get_entry,
            create_entry,
            update_entry,
            set_pinned,
            delete_entry,
            discard_entry,
            list_tags,
            rename_tag,
            delete_tag,
            save_attachment,
            open_attachment,
            open_link,
            take_shared,
            list_trash,
            trash_count,
            restore_entry,
            purge_entry,
            empty_trash,
            list_versions,
            get_version,
            restore_version,
            find_unused_images,
            delete_unused_images,
            save_image,
            app_info,
            get_offline,
            set_offline,
            get_placeholders,
            set_placeholders,
            remember_placeholders,
            sync::commands::sync_status,
            sync::commands::pair_with,
            sync::commands::sync_now,
            sync::commands::unpair
        ])
        .run(tauri::generate_context!())
        .expect("error while running BrainTracker");
}

/// Whether the notes are open yet (on a phone they open a moment after the window).
#[cfg(mobile)]
#[tauri::command]
fn db_ready(app: AppHandle) -> bool {
    app.try_state::<Db>().is_some()
}
