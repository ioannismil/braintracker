//! SQLite storage: entries with FTS5 full-text search, search filters, trash and edit history.

use rusqlite::{params, params_from_iter, types::Value, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// The app's connection. Shared (Arc) so the sync server thread can use it too.
pub struct Db(pub Arc<Mutex<Connection>>);

impl Db {
    pub fn new(conn: Connection) -> Self {
        Db(Arc::new(Mutex::new(conn)))
    }
}

/// Markers wrapped around search hits in snippets (rendered as highlights by the UI).
#[cfg(test)]
const HIT_START: &str = "\u{1}";

/// Entries stay in the trash this long before they're deleted for good.
pub const TRASH_DAYS: i64 = 30;
/// A new history version is saved at most this often while you keep editing.
const VERSION_GAP_MS: i64 = 10 * 60 * 1000;
/// Versions kept per entry.
const VERSIONS_KEPT: i64 = 50;
const DAY_MS: i64 = 86_400_000;

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;

CREATE TABLE IF NOT EXISTS entries (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    title       TEXT    NOT NULL DEFAULT '',
    body        TEXT    NOT NULL DEFAULT '',
    tags        TEXT    NOT NULL DEFAULT '',   -- stored as ",tag-a,tag-b,"
    pinned      INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,              -- unix ms
    updated_at  INTEGER NOT NULL
    -- deleted_at INTEGER (added by migrate(): NULL = live, otherwise when it was trashed)
);

-- Text read from screenshots by OCR (ocr.rs), keyed by the file name in the images folder.
CREATE TABLE IF NOT EXISTS image_text (
    name     TEXT PRIMARY KEY,
    text     TEXT    NOT NULL DEFAULT '',   -- '' = read, but no text found
    read_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS entry_versions (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    entry_id  INTEGER NOT NULL,
    title     TEXT    NOT NULL,
    body      TEXT    NOT NULL,
    tags      TEXT    NOT NULL,
    saved_at  INTEGER NOT NULL,   -- when this content was last edited
    taken_at  INTEGER NOT NULL    -- when the snapshot was taken
);
CREATE INDEX IF NOT EXISTS entry_versions_entry ON entry_versions(entry_id, id);

CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#;

/// The search index (created by ensure_search_index). It keeps its own copy of the text so
/// it can also hold the text of each entry's screenshots, which isn't in the entry itself.
/// The triggers keep the names older versions used: an older copy of the app (or `bt`) that
/// opens this database then sees them as already there and leaves them alone, rather than
/// adding its own, which don't work with this index.
const SEARCH_SCHEMA: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS entries_fts USING fts5(
    title, body, tags, screenshots,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS entries_ai AFTER INSERT ON entries BEGIN
    INSERT INTO entries_fts(rowid, title, body, tags, screenshots)
    VALUES (new.id, new.title, new.body, new.tags, {SHOTS_NEW});
END;
CREATE TRIGGER IF NOT EXISTS entries_ad AFTER DELETE ON entries BEGIN
    DELETE FROM entries_fts WHERE rowid = old.id;
END;
CREATE TRIGGER IF NOT EXISTS entries_au AFTER UPDATE OF title, body, tags ON entries BEGIN
    DELETE FROM entries_fts WHERE rowid = old.id;
    INSERT INTO entries_fts(rowid, title, body, tags, screenshots)
    VALUES (new.id, new.title, new.body, new.tags, {SHOTS_NEW});
END;
"#;

/// SQL for the text of every screenshot an entry body (`{BODY}`) shows.
const SHOTS_OF: &str = "(SELECT coalesce(group_concat(t.text, ' '), '') FROM image_text t
     WHERE t.text != '' AND instr({BODY}, '](img:' || t.name || ')') > 0)";

fn shots_of(body_sql: &str) -> String {
    SHOTS_OF.replace("{BODY}", body_sql)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: i64,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub created_at: i64,
    pub updated_at: i64,
    /// In the trash (e.g. deleted with `bt delete` while it was open in a window).
    pub trashed: bool,
}

/// The result of a save that checks nobody else changed the entry meanwhile.
#[derive(Serialize)]
#[serde(tag = "status", content = "entry", rename_all = "camelCase")]
pub enum Save {
    Saved(Entry),
    /// Changed elsewhere (e.g. `bt edit`) since the window loaded it: nothing was written,
    /// and this is the entry as it is now.
    Conflict(Entry),
    Missing,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntrySummary {
    pub id: i64,
    pub title: String,
    pub snippet: String,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashItem {
    pub id: i64,
    pub title: String,
    pub snippet: String,
    pub tags: Vec<String>,
    pub deleted_at: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionSummary {
    pub id: i64,
    pub title: String,
    pub snippet: String,
    pub chars: i64,
    pub saved_at: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Version {
    pub id: i64,
    pub entry_id: i64,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub saved_at: i64,
}

#[derive(Serialize)]
pub struct TagCount {
    pub tag: String,
    pub count: i64,
}

pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    // The app and the `bt` command line can both have the database open: wait for each other.
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    init(&conn)?;
    Ok(conn)
}

fn init(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)?;
    migrate(conn)?;
    ensure_search_index(conn)
}

/// Creates the search index, or rebuilds it from the entries if it's from an older version
/// (which indexed straight from `entries` and had no screenshot text).
fn ensure_search_index(conn: &Connection) -> rusqlite::Result<()> {
    let current: i64 = conn.query_row(
        "SELECT count(*) FROM pragma_table_info('entries_fts') WHERE name = 'screenshots'",
        [],
        |r| r.get(0),
    )?;
    let schema = SEARCH_SCHEMA.replace("{SHOTS_NEW}", &shots_of("new.body"));
    if current > 0 {
        return conn.execute_batch(&schema); // also re-creates a missing trigger
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS entries_ai;
         DROP TRIGGER IF EXISTS entries_ad;
         DROP TRIGGER IF EXISTS entries_au;
         DROP TABLE IF EXISTS entries_fts;",
    )?;
    tx.execute_batch(&schema)?;
    tx.execute(
        &format!(
            "INSERT INTO entries_fts(rowid, title, body, tags, screenshots)
             SELECT e.id, e.title, e.body, e.tags, {} FROM entries e",
            shots_of("e.body")
        ),
        [],
    )?;
    tx.commit()
}

/// Upgrades databases created by older versions in place.
fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let has_deleted: i64 = conn.query_row(
        "SELECT count(*) FROM pragma_table_info('entries') WHERE name = 'deleted_at'",
        [],
        |r| r.get(0),
    )?;
    if has_deleted == 0 {
        conn.execute_batch("ALTER TABLE entries ADD COLUMN deleted_at INTEGER")?;
    }
    migrate_sync(conn)
}

/// The current time in unix ms, in SQL.
const NOW_SQL: &str = "CAST(unixepoch('subsec') * 1000 AS INTEGER)";

/// Columns, tables and triggers phone sync needs (see sync/mod.rs):
/// - `uid`: the entry's id on every device (row ids differ between devices);
/// - `modified_at`: when anything about it last changed (text, tags, pin, trash). When both
///   devices changed it, the later one wins;
/// - `rev`: this device's change number for it, from `sync_clock`. `rev_from` is the device
///   sync copied it from (NULL = changed here), so it isn't sent back there;
/// - `sync_tombstones`: entries deleted for good, so the other device deletes them too.
///
/// The triggers keep these up to date for every write — the app's, `bt`'s, or an older copy
/// of either — except sync's own, which sets `rev` itself (the triggers skip a write that
/// changes `rev`).
fn migrate_sync(conn: &Connection) -> rusqlite::Result<()> {
    let has_uid: i64 =
        conn.query_row("SELECT count(*) FROM pragma_table_info('entries') WHERE name = 'uid'", [], |r| r.get(0))?;
    if has_uid == 0 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "ALTER TABLE entries ADD COLUMN uid TEXT;
             ALTER TABLE entries ADD COLUMN modified_at INTEGER;
             ALTER TABLE entries ADD COLUMN rev INTEGER;
             ALTER TABLE entries ADD COLUMN rev_from TEXT;
             UPDATE entries SET uid = lower(hex(randomblob(16))),
                                modified_at = max(updated_at, coalesce(deleted_at, 0)),
                                rev = id;",
        )?;
        tx.commit()?;
    }
    conn.execute_batch(&format!(
        "CREATE UNIQUE INDEX IF NOT EXISTS entries_uid ON entries(uid);
         CREATE INDEX IF NOT EXISTS entries_rev ON entries(rev);
         CREATE TABLE IF NOT EXISTS sync_clock (id INTEGER PRIMARY KEY CHECK (id = 1), rev INTEGER NOT NULL);
         INSERT OR IGNORE INTO sync_clock (id, rev) SELECT 1, coalesce(max(rev), 0) FROM entries;
         CREATE TABLE IF NOT EXISTS sync_tombstones (
             uid        TEXT PRIMARY KEY,
             deleted_at INTEGER NOT NULL,
             rev        INTEGER NOT NULL,
             rev_from   TEXT
         );
         CREATE INDEX IF NOT EXISTS sync_tombstones_rev ON sync_tombstones(rev);

         CREATE TRIGGER IF NOT EXISTS sync_entries_ai AFTER INSERT ON entries WHEN new.rev IS NULL BEGIN
             UPDATE sync_clock SET rev = rev + 1 WHERE id = 1;
             UPDATE entries SET uid = coalesce(new.uid, lower(hex(randomblob(16)))),
                                modified_at = coalesce(new.modified_at, max(new.updated_at, {NOW})),
                                rev = (SELECT rev FROM sync_clock WHERE id = 1), rev_from = NULL
             WHERE id = new.id;
         END;
         CREATE TRIGGER IF NOT EXISTS sync_entries_au AFTER UPDATE OF title, body, tags, pinned, deleted_at ON entries
         WHEN new.rev IS old.rev BEGIN
             UPDATE sync_clock SET rev = rev + 1 WHERE id = 1;
             UPDATE entries SET modified_at = max({NOW}, coalesce(old.modified_at, 0) + 1),
                                rev = (SELECT rev FROM sync_clock WHERE id = 1), rev_from = NULL
             WHERE id = new.id;
         END;
         CREATE TRIGGER IF NOT EXISTS sync_entries_ad AFTER DELETE ON entries WHEN old.uid IS NOT NULL BEGIN
             UPDATE sync_clock SET rev = rev + 1 WHERE id = 1;
             INSERT INTO sync_tombstones (uid, deleted_at, rev, rev_from)
             VALUES (old.uid, max({NOW}, coalesce(old.modified_at, 0) + 1), (SELECT rev FROM sync_clock WHERE id = 1), NULL)
             ON CONFLICT(uid) DO UPDATE SET deleted_at = excluded.deleted_at, rev = excluded.rev, rev_from = NULL;
         END;",
        NOW = NOW_SQL
    ))
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn normalize_tag(t: &str) -> String {
    t.trim()
        .trim_start_matches('#')
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .replace(',', "")
}

/// "Docker, How To" (as typed on the command line) -> ["docker", "how-to"]
pub fn parse_tags_arg(text: &str) -> Vec<String> {
    text.split(',').map(normalize_tag).filter(|t| !t.is_empty()).collect()
}

/// "Rust, How To ,rust" -> ",rust,how-to,"
fn encode_tags(tags: &[String]) -> String {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let norm = normalize_tag(t);
        if !norm.is_empty() && !out.contains(&norm) {
            out.push(norm);
        }
    }
    if out.is_empty() {
        String::new()
    } else {
        format!(",{},", out.join(","))
    }
}

fn decode_tags(raw: &str) -> Vec<String> {
    raw.split(',').filter(|s| !s.is_empty()).map(String::from).collect()
}

/// Turns free text into a safe FTS5 query: every word must match, as a prefix.
/// With `any`, one matching word is enough (words shorter than 3 letters are left out, as
/// they'd match nearly everything).
fn fts_query(input: &str, any: bool) -> Option<String> {
    let terms: Vec<String> = input
        .split_whitespace()
        .map(|w| w.replace('"', ""))
        .filter(|w| !w.is_empty())
        .filter(|w| !any || w.chars().filter(|c| c.is_alphanumeric()).count() >= 3)
        .map(|w| format!("\"{w}\"*"))
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(if any { " OR " } else { " " }))
    }
}

pub fn preview(body: &str) -> String {
    let flat = shown_refs(body).split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(160).collect()
}

/// Screenshots and attached files as a preview shows them: `![…](img:…)` → 🖼, and an
/// attachment `[📎 report.pdf](img:…)` → its label, "📎 report.pdf".
fn shown_refs(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(pos) = rest.find("](img:") {
        let before = &rest[..pos];
        let after = &rest[pos + "](img:".len()..];
        let end = after.find(')').map_or(after.len(), |e| e + 1);
        match before.rfind('[') {
            Some(open) if before[..open].ends_with('!') => {
                out.push_str(&before[..open - 1]);
                out.push_str(" 🖼 ");
            }
            Some(open) => {
                out.push_str(&before[..open]);
                out.push_str(&before[open + 1..]);
            }
            None => out.push_str(before),
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn row_to_entry(r: &Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: r.get(0)?,
        title: r.get(1)?,
        body: r.get(2)?,
        tags: decode_tags(&r.get::<_, String>(3)?),
        pinned: r.get::<_, i64>(4)? != 0,
        created_at: r.get(5)?,
        updated_at: r.get(6)?,
        trashed: false,
    })
}

// ---------- search filters ----------

/// A search box query split into free text and `key:value` filters.
#[derive(Default, Debug, PartialEq)]
pub struct Filters {
    pub text: String,
    pub tags: Vec<String>,
    pub after: Vec<(String, &'static str)>,
    pub before: Vec<(String, &'static str)>,
    pub on: Vec<(String, &'static str)>,
    pub has: Vec<String>,
    pub pinned: bool,
}

/// "2026" / "2026-10" / "2026-10-05" → (start date, SQLite modifier for the period's length)
fn parse_period(v: &str) -> Option<(String, &'static str)> {
    let p: Vec<&str> = v.split('-').collect();
    let num = |s: &str, len: usize| s.len() == len && s.chars().all(|c| c.is_ascii_digit());
    match p.as_slice() {
        [y] if num(y, 4) => Some((format!("{y}-01-01"), "+1 year")),
        [y, m] if num(y, 4) && (num(m, 2) || num(m, 1)) => Some((format!("{y}-{:0>2}-01", m), "+1 month")),
        [y, m, d] if num(y, 4) && (num(m, 2) || num(m, 1)) && (num(d, 2) || num(d, 1)) => {
            Some((format!("{y}-{:0>2}-{:0>2}", m, d), "+1 day"))
        }
        _ => None,
    }
}

pub fn parse_query(q: &str) -> Filters {
    let mut f = Filters::default();
    let mut text: Vec<&str> = Vec::new();
    for token in q.split_whitespace() {
        let Some((k, v)) = token.split_once(':') else {
            text.push(token);
            continue;
        };
        let v = v.trim();
        let handled = !v.is_empty()
            && match k.to_ascii_lowercase().as_str() {
                "tag" | "t" => {
                    f.tags.push(normalize_tag(v));
                    true
                }
                "after" | "since" | "from" => parse_period(v).map(|p| f.after.push(p)).is_some(),
                "before" | "until" => parse_period(v).map(|p| f.before.push(p)).is_some(),
                "on" | "in" | "date" => parse_period(v).map(|p| f.on.push(p)).is_some(),
                "has" => matches!(v.to_ascii_lowercase().as_str(), "image" | "img" | "code" | "link" | "file" | "attachment")
                    .then(|| f.has.push(v.to_ascii_lowercase()))
                    .is_some(),
                "is" => v.eq_ignore_ascii_case("pinned").then(|| f.pinned = true).is_some(),
                _ => false,
            };
        if !handled {
            text.push(token); // e.g. "http://…" or an unknown key stays plain text
        }
    }
    f.text = text.join(" ");
    f
}

const EPOCH_MS: &str = "CAST(strftime('%s', ?, 'utc') AS INTEGER) * 1000";
const EPOCH_END_MS: &str = "CAST(strftime('%s', ?, ?, 'utc') AS INTEGER) * 1000";

fn filter_sql(f: &Filters, sidebar_tag: Option<&str>) -> (String, Vec<Value>) {
    let mut conds = vec!["e.deleted_at IS NULL".to_string()];
    let mut args: Vec<Value> = Vec::new();

    for t in sidebar_tag.into_iter().map(String::from).chain(f.tags.iter().cloned()) {
        conds.push("e.tags LIKE ?".into());
        args.push(Value::Text(format!("%,{t},%")));
    }
    for (start, _) in &f.after {
        conds.push(format!("e.created_at >= {EPOCH_MS}"));
        args.push(Value::Text(start.clone()));
    }
    for (start, _) in &f.before {
        conds.push(format!("e.created_at < {EPOCH_MS}"));
        args.push(Value::Text(start.clone()));
    }
    for (start, len) in &f.on {
        conds.push(format!("(e.created_at >= {EPOCH_MS} AND e.created_at < {EPOCH_END_MS})"));
        args.push(Value::Text(start.clone()));
        args.push(Value::Text(start.clone()));
        args.push(Value::Text((*len).to_string()));
    }
    for h in &f.has {
        conds.push(
            match h.as_str() {
                "image" | "img" => "e.body LIKE '%![%](img:%'",
                "file" | "attachment" => "e.body LIKE '%[📎%](img:%'",
                "code" => "e.body LIKE '%`%'",
                _ => "(e.body LIKE '%http://%' OR e.body LIKE '%https://%')",
            }
            .into(),
        );
    }
    if f.pinned {
        conds.push("e.pinned = 1".into());
    }
    (conds.join(" AND "), args)
}

pub fn list_entries(
    conn: &Connection,
    query: Option<&str>,
    tag: Option<&str>,
) -> rusqlite::Result<Vec<EntrySummary>> {
    search(conn, query, tag, false)
}

/// The first `limit` entries of the whole list (pinned, then newest), without reading the rest:
/// quick search shows a few each time it opens.
pub fn list_recent(conn: &Connection, limit: i64) -> rusqlite::Result<Vec<EntrySummary>> {
    // Picks the ids first, so only the notes shown have their text read.
    let mut stmt = conn.prepare(
        "SELECT id, title, body, tags, pinned, created_at, updated_at FROM entries
         WHERE id IN (SELECT id FROM entries WHERE deleted_at IS NULL
                      ORDER BY pinned DESC, updated_at DESC LIMIT ?1)
         ORDER BY pinned DESC, updated_at DESC",
    )?;
    let rows = stmt.query_map(params![limit], |r| {
        let e = row_to_entry(r)?;
        Ok(EntrySummary {
            id: e.id,
            title: e.title,
            snippet: preview(&e.body),
            tags: e.tags,
            pinned: e.pinned,
            created_at: e.created_at,
            updated_at: e.updated_at,
        })
    })?;
    rows.collect()
}

/// Entries matching any of the words (filters still apply), best matches first — for when
/// no entry has all of them, e.g. a whole error message searched for.
pub fn search_any(conn: &Connection, query: &str) -> rusqlite::Result<Vec<EntrySummary>> {
    if fts_query(&parse_query(query).text, true).is_none() {
        return Ok(Vec::new());
    }
    let mut hits = search(conn, Some(query), None, true)?;
    hits.truncate(20);
    Ok(hits)
}

/// What a typo-tolerant search found, and the words it looked for instead of the typed ones.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FuzzyResult {
    pub entries: Vec<EntrySummary>,
    /// The search as it was understood, e.g. "nginx certificate" for "ngnix sertificate".
    pub corrected: String,
}

/// Closest spellings tried per misspelled word.
const FUZZY_CANDIDATES: usize = 3;

/// For when a search finds nothing: words no note contains are swapped for the closest words
/// that are in the notes (one typo allowed in short words, two in longer ones), and the search
/// runs again. None if every word is already in the notes, a word has no close match, or the
/// corrected search finds nothing either. Filters (`tag:`, `after:`…) apply as typed.
pub fn search_fuzzy(conn: &Connection, query: &str, tag: Option<&str>) -> rusqlite::Result<Option<FuzzyResult>> {
    let filters = parse_query(query);
    let words: Vec<String> = filters
        .text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    if words.is_empty() {
        return Ok(None);
    }
    let vocab = vocabulary(conn)?;

    let mut parts = Vec::new();
    let mut shown = Vec::new();
    let mut fixed_any = false;
    for w in &words {
        if vocab.iter().any(|(t, _)| t.starts_with(w.as_str())) {
            parts.push(format!("\"{w}\"*"));
            shown.push(w.clone());
            continue;
        }
        let close = closest_terms(w, &vocab);
        if close.is_empty() {
            return Ok(None);
        }
        fixed_any = true;
        shown.push(close[0].clone());
        let alts: Vec<String> = close.iter().map(|t| format!("\"{t}\"*")).collect();
        parts.push(format!("({})", alts.join(" OR ")));
    }
    if !fixed_any {
        return Ok(None);
    }
    let entries = run_search(conn, &filters, tag, Some(parts.join(" AND ")))?;
    Ok((!entries.is_empty()).then(|| FuzzyResult { entries, corrected: shown.join(" ") }))
}

/// Every word in the search index, with how many notes contain it.
fn vocabulary(conn: &Connection) -> rusqlite::Result<Vec<(String, i64)>> {
    // In the connection's temporary schema: nothing is added to the database file.
    conn.execute_batch("CREATE VIRTUAL TABLE IF NOT EXISTS temp.bt_vocab USING fts5vocab(main, entries_fts, row);")?;
    let mut stmt = conn.prepare("SELECT term, doc FROM temp.bt_vocab")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// The words in `vocab` within a typo or two of `word` (or whose start is), closest and most
/// used first. Words shorter than 4 letters aren't corrected: nearly everything is close to them.
fn closest_terms(word: &str, vocab: &[(String, i64)]) -> Vec<String> {
    let w: Vec<char> = word.chars().collect();
    if w.len() < 4 {
        return Vec::new();
    }
    let max = if w.len() <= 5 { 1 } else { 2 };
    let mut found: Vec<(usize, i64, &str)> = vocab
        .iter()
        .filter_map(|(t, docs)| {
            let t_chars: Vec<char> = t.chars().collect();
            let whole = typos(&w, &t_chars, max);
            // A word still being typed: compare with the start of longer words too.
            let start = (t_chars.len() > w.len()).then(|| typos(&w, &t_chars[..w.len()], max)).flatten();
            let d = match (whole, start) {
                (Some(a), Some(b)) => a.min(b),
                (a, b) => a.or(b)?,
            };
            Some((d, *docs, t.as_str()))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(b.2)));
    found.into_iter().take(FUZZY_CANDIDATES).map(|(_, _, t)| t.to_string()).collect()
}

/// Typos between two words (a wrong, missing, extra or swapped letter each count as one), or
/// None if there are more than `max`.
fn typos(a: &[char], b: &[char], max: usize) -> Option<usize> {
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let (n, m) = (a.len(), b.len());
    let mut d = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=n {
        let mut row_min = usize::MAX;
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = v;
            row_min = row_min.min(v);
        }
        if row_min > max {
            return None;
        }
    }
    (d[n][m] <= max).then_some(d[n][m])
}

fn search(conn: &Connection, query: Option<&str>, tag: Option<&str>, any: bool) -> rusqlite::Result<Vec<EntrySummary>> {
    let filters = parse_query(query.unwrap_or(""));
    let fts = fts_query(&filters.text, any);
    run_search(conn, &filters, tag, fts)
}

/// Runs a search: with an FTS5 query, best matches first; without one, newest first.
fn run_search(conn: &Connection, filters: &Filters, tag: Option<&str>, fts: Option<String>) -> rusqlite::Result<Vec<EntrySummary>> {
    let (conds, mut args) = filter_sql(filters, tag.filter(|t| !t.is_empty()));

    let summary = |r: &Row, snippet: String| -> rusqlite::Result<EntrySummary> {
        Ok(EntrySummary {
            id: r.get(0)?,
            title: r.get(1)?,
            snippet,
            tags: decode_tags(&r.get::<_, String>(3)?),
            pinned: r.get::<_, i64>(4)? != 0,
            created_at: r.get(5)?,
            updated_at: r.get(6)?,
        })
    };

    if let Some(q) = fts {
        let sql = format!(
            "SELECT e.id, e.title, snippet(entries_fts, -1, char(1), char(2), '…', 16),
                    e.tags, e.pinned, e.created_at, e.updated_at
             FROM entries_fts JOIN entries e ON e.id = entries_fts.rowid
             WHERE entries_fts MATCH ? AND {conds}
             ORDER BY bm25(entries_fts, 10.0, 1.0, 5.0, 1.0)
             LIMIT 300"
        );
        args.insert(0, Value::Text(q));
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), |r| {
            let s: String = r.get(2)?;
            summary(r, s)
        })?;
        return rows.collect();
    }

    let sql = format!(
        "SELECT e.id, e.title, e.body, e.tags, e.pinned, e.created_at, e.updated_at
         FROM entries e WHERE {conds}
         ORDER BY e.pinned DESC, e.updated_at DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args.iter()), |r| {
        let b: String = r.get(2)?;
        summary(r, preview(&b))
    })?;
    rows.collect()
}

// ---------- entries ----------

pub fn get_entry(conn: &Connection, id: i64) -> rusqlite::Result<Option<Entry>> {
    conn.query_row(
        "SELECT id, title, body, tags, pinned, created_at, updated_at, deleted_at IS NOT NULL
         FROM entries WHERE id = ?1",
        params![id],
        |r| Ok(Entry { trashed: r.get(7)?, ..row_to_entry(r)? }),
    )
    .optional()
}

pub fn create_entry(
    conn: &Connection,
    title: &str,
    body: &str,
    tags: &[String],
) -> rusqlite::Result<Entry> {
    let now = now_ms();
    import_entry(conn, title, body, tags, now, now)
}

/// Like create_entry, but with explicit timestamps (used by import).
pub fn import_entry(
    conn: &Connection,
    title: &str,
    body: &str,
    tags: &[String],
    created_at: i64,
    updated_at: i64,
) -> rusqlite::Result<Entry> {
    conn.execute(
        "INSERT INTO entries (title, body, tags, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![title.trim(), body, encode_tags(tags), created_at, updated_at],
    )?;
    let id = conn.last_insert_rowid();
    Ok(get_entry(conn, id)?.expect("just inserted"))
}

/// True if a live entry with this title and creation time already exists (import de-duplication).
pub fn entry_exists(conn: &Connection, title: &str, created_at: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM entries WHERE title = ?1 AND created_at = ?2 AND deleted_at IS NULL)",
        params![title.trim(), created_at],
        |r| r.get(0),
    )
}

/// "2026-11-17 14:32" (local time) → unix ms
pub fn local_to_ms(conn: &Connection, local: &str) -> Option<i64> {
    conn.query_row(
        "SELECT CAST(strftime('%s', ?1, 'utc') AS INTEGER) * 1000",
        params![local.trim()],
        |r| r.get::<_, Option<i64>>(0),
    )
    .ok()
    .flatten()
}

/// An unconditional save (tests only; the app and `bt` use save_entry's check).
#[cfg(test)]
pub fn update_entry(
    conn: &Connection,
    id: i64,
    title: &str,
    body: &str,
    tags: &[String],
) -> rusqlite::Result<Option<Entry>> {
    Ok(match save_entry(conn, id, title, body, tags, None, false)? {
        Save::Saved(e) | Save::Conflict(e) => Some(e),
        Save::Missing => None,
    })
}

/// Saves an entry, but only if it hasn't changed since `expected_updated_at` (when given):
/// another program (the `bt` command line) may have edited it meanwhile, and saving over
/// that would lose its change. The check and the write happen in one transaction that other
/// connections can't write in between. `keep_previous` always saves the current state in the
/// edit history first, so the version being replaced can be brought back.
pub fn save_entry(
    conn: &Connection,
    id: i64,
    title: &str,
    body: &str,
    tags: &[String],
    expected_updated_at: Option<i64>,
    keep_previous: bool,
) -> rusqlite::Result<Save> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let result = save_in(&tx, id, title, body, tags, expected_updated_at, keep_previous)?;
    tx.commit()?;
    Ok(result)
}

fn save_in(
    conn: &Connection,
    id: i64,
    title: &str,
    body: &str,
    tags: &[String],
    expected_updated_at: Option<i64>,
    keep_previous: bool,
) -> rusqlite::Result<Save> {
    let current = match get_entry(conn, id)? {
        Some(e) => e,
        None => return Ok(Save::Missing),
    };
    if expected_updated_at.is_some_and(|t| t != current.updated_at) {
        return Ok(Save::Conflict(current));
    }
    let new_tags = encode_tags(tags);
    let (old_title, old_body, old_tags, old_updated) =
        (current.title.clone(), current.body.clone(), encode_tags(&current.tags), current.updated_at);
    if old_title == title && old_body == body && old_tags == new_tags {
        return Ok(Save::Saved(current)); // nothing changed — don't bump "edited"
    }

    // Edit history: keep the state from before this burst of editing.
    // Always later than the last edit, so every change is told apart by its time.
    let now = now_ms().max(old_updated + 1);
    let last_taken: Option<i64> = conn.query_row(
        "SELECT max(taken_at) FROM entry_versions WHERE entry_id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    let blank = old_title.trim().is_empty() && old_body.trim().is_empty();
    if !blank && (keep_previous || last_taken.is_none_or(|t| now - t >= VERSION_GAP_MS)) {
        snapshot(conn, id, &old_title, &old_body, &old_tags, old_updated, now)?;
    }

    conn.execute(
        "UPDATE entries SET title = ?2, body = ?3, tags = ?4, updated_at = ?5 WHERE id = ?1",
        params![id, title, body, new_tags, now],
    )?;
    Ok(get_entry(conn, id)?.map_or(Save::Missing, Save::Saved))
}

/// Changes on every commit by *another* connection to the database (e.g. `bt`), so the app
/// can tell when to reload.
pub fn data_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA data_version", [], |r| r.get(0))
}

fn snapshot(
    conn: &Connection,
    id: i64,
    title: &str,
    body: &str,
    tags: &str,
    saved_at: i64,
    taken_at: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO entry_versions (entry_id, title, body, tags, saved_at, taken_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, title, body, tags, saved_at, taken_at],
    )?;
    conn.execute(
        "DELETE FROM entry_versions WHERE entry_id = ?1 AND id NOT IN
           (SELECT id FROM entry_versions WHERE entry_id = ?1 ORDER BY id DESC LIMIT ?2)",
        params![id, VERSIONS_KEPT],
    )?;
    Ok(())
}

pub fn set_pinned(conn: &Connection, id: i64, pinned: bool) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE entries SET pinned = ?2 WHERE id = ?1",
        params![id, pinned as i64],
    )?;
    Ok(())
}

// ---------- trash ----------

pub fn trash_entry(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("UPDATE entries SET deleted_at = ?2 WHERE id = ?1", params![id, now_ms()])?;
    Ok(())
}

pub fn restore_entry(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("UPDATE entries SET deleted_at = NULL WHERE id = ?1", params![id])?;
    Ok(())
}

/// Deletes an entry and its history for good.
pub fn purge_entry(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM entry_versions WHERE entry_id = ?1", params![id])?;
    conn.execute("DELETE FROM entries WHERE id = ?1", params![id])?;
    Ok(())
}

pub fn list_trash(conn: &Connection) -> rusqlite::Result<Vec<TrashItem>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, body, tags, deleted_at FROM entries
         WHERE deleted_at IS NOT NULL ORDER BY deleted_at DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(TrashItem {
            id: r.get(0)?,
            title: r.get(1)?,
            snippet: preview(&r.get::<_, String>(2)?),
            tags: decode_tags(&r.get::<_, String>(3)?),
            deleted_at: r.get(4)?,
        })
    })?;
    rows.collect()
}

pub fn trash_count(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT count(*) FROM entries WHERE deleted_at IS NOT NULL", [], |r| r.get(0))
}

/// Purges trashed entries older than `older_than_ms` ago (0 = everything in the trash).
pub fn purge_trash(conn: &Connection, older_than_ms: i64) -> rusqlite::Result<usize> {
    let cutoff = now_ms() - older_than_ms;
    conn.execute(
        "DELETE FROM entry_versions WHERE entry_id IN
           (SELECT id FROM entries WHERE deleted_at IS NOT NULL AND deleted_at <= ?1)",
        params![cutoff],
    )?;
    conn.execute(
        "DELETE FROM entries WHERE deleted_at IS NOT NULL AND deleted_at <= ?1",
        params![cutoff],
    )
}

pub fn purge_expired_trash(conn: &Connection) -> rusqlite::Result<usize> {
    purge_trash(conn, TRASH_DAYS * DAY_MS)
}

// ---------- history ----------

pub fn list_versions(conn: &Connection, entry_id: i64) -> rusqlite::Result<Vec<VersionSummary>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, body, saved_at FROM entry_versions WHERE entry_id = ?1 ORDER BY id DESC",
    )?;
    let rows = stmt.query_map(params![entry_id], |r| {
        let body: String = r.get(2)?;
        Ok(VersionSummary {
            id: r.get(0)?,
            title: r.get(1)?,
            chars: body.chars().count() as i64,
            snippet: preview(&body),
            saved_at: r.get(3)?,
        })
    })?;
    rows.collect()
}

pub fn get_version(conn: &Connection, id: i64) -> rusqlite::Result<Option<Version>> {
    conn.query_row(
        "SELECT id, entry_id, title, body, tags, saved_at FROM entry_versions WHERE id = ?1",
        params![id],
        |r| {
            Ok(Version {
                id: r.get(0)?,
                entry_id: r.get(1)?,
                title: r.get(2)?,
                body: r.get(3)?,
                tags: decode_tags(&r.get::<_, String>(4)?),
                saved_at: r.get(5)?,
            })
        },
    )
    .optional()
}

/// Puts an old version back. The current content is saved as a version first, so it's undoable.
pub fn restore_version(conn: &Connection, entry_id: i64, version_id: i64) -> rusqlite::Result<Option<Entry>> {
    let Some(v) = get_version(conn, version_id)?.filter(|v| v.entry_id == entry_id) else {
        return Ok(None);
    };
    let Some(cur) = get_entry(conn, entry_id)? else {
        return Ok(None);
    };
    let now = now_ms();
    let cur_tags = encode_tags(&cur.tags);
    snapshot(conn, entry_id, &cur.title, &cur.body, &cur_tags, cur.updated_at, now)?;
    conn.execute(
        "UPDATE entries SET title = ?2, body = ?3, tags = ?4, updated_at = ?5 WHERE id = ?1",
        params![entry_id, v.title, v.body, encode_tags(&v.tags), now],
    )?;
    get_entry(conn, entry_id)
}

// ---------- tags, export, images ----------

pub fn list_tags(conn: &Connection) -> rusqlite::Result<Vec<TagCount>> {
    let mut counts: std::collections::BTreeMap<String, i64> = Default::default();
    let mut stmt = conn.prepare("SELECT tags FROM entries WHERE tags != '' AND deleted_at IS NULL")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for raw in rows {
        for t in decode_tags(&raw?) {
            *counts.entry(t).or_default() += 1;
        }
    }
    let mut out: Vec<TagCount> = counts
        .into_iter()
        .map(|(tag, count)| TagCount { tag, count })
        .collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then(a.tag.cmp(&b.tag)));
    Ok(out)
}

/// Renames a tag on every note that has it, trashed ones included. Renaming to a tag that
/// already exists merges the two. Returns how many notes changed.
pub fn rename_tag(conn: &Connection, from: &str, to: &str) -> rusqlite::Result<usize> {
    let to = normalize_tag(to);
    if to.is_empty() {
        return Ok(0);
    }
    retag(conn, from, Some(&to))
}

/// Removes a tag from every note (the notes themselves stay). Returns how many changed.
pub fn delete_tag(conn: &Connection, tag: &str) -> rusqlite::Result<usize> {
    retag(conn, tag, None)
}

fn retag(conn: &Connection, from: &str, to: Option<&str>) -> rusqlite::Result<usize> {
    let from = normalize_tag(from);
    if from.is_empty() || to == Some(from.as_str()) {
        return Ok(0);
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let found: Vec<(i64, String)> = tx
        .prepare("SELECT id, tags FROM entries WHERE instr(tags, ?1) > 0")?
        .query_map(params![format!(",{from},")], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, raw) in &found {
        let tags: Vec<String> =
            decode_tags(raw).into_iter().filter_map(|t| if t == from { to.map(String::from) } else { Some(t) }).collect();
        // `updated_at` moves on by a millisecond: a window with the note open sees it changed
        // (and merges rather than saving over it), while lists keep their order.
        tx.execute(
            "UPDATE entries SET tags = ?2, updated_at = updated_at + 1 WHERE id = ?1",
            params![id, encode_tags(&tags)],
        )?;
    }
    tx.commit()?;
    Ok(found.len())
}

/// Every live entry plus its local created/updated date, for Markdown export.
pub fn all_for_export(conn: &Connection) -> rusqlite::Result<Vec<(Entry, String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, body, tags, pinned, created_at, updated_at,
                strftime('%Y-%m-%d %H:%M', created_at / 1000, 'unixepoch', 'localtime'),
                strftime('%Y-%m-%d %H:%M', updated_at / 1000, 'unixepoch', 'localtime')
         FROM entries WHERE deleted_at IS NULL ORDER BY created_at",
    )?;
    let rows = stmt.query_map([], |r| Ok((row_to_entry(r)?, r.get(7)?, r.get(8)?)))?;
    rows.collect()
}

/// File names of every screenshot still referenced anywhere — live entries, the trash
/// and edit history — so cleanup never removes an image something could bring back.
pub fn referenced_images(conn: &Connection) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT body FROM entries WHERE body LIKE '%](img:%'
         UNION ALL SELECT body FROM entry_versions WHERE body LIKE '%](img:%'",
    )?;
    let mut out = HashSet::new();
    for body in stmt.query_map([], |r| r.get::<_, String>(0))? {
        for part in body?.split("](img:").skip(1) {
            let name: String = part.chars().take_while(|c| *c != ')').collect();
            if !name.is_empty() {
                out.insert(name);
            }
        }
    }
    Ok(out)
}

/// Keeps a version of an entry in its History (e.g. the one sync is about to replace).
pub fn snapshot_version(conn: &Connection, id: i64, title: &str, body: &str, tags: &str, saved_at: i64) -> rusqlite::Result<()> {
    snapshot(conn, id, title, body, tags, saved_at, now_ms())
}

/// Stores the text read from a screenshot (by OCR, here) and re-indexes the entries that show
/// it. Those entries are then sent to a paired phone again, now with the text.
pub fn set_image_text(conn: &Connection, name: &str, text: &str) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    if set_image_text_in(&tx, name, text)? {
        let ids: Vec<i64> = tx
            .prepare("SELECT id FROM entries WHERE instr(body, '](img:' || ?1 || ')') > 0")?
            .query_map(params![name], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in ids {
            // A new change number only: the entry's content and `modified_at` stay as they are.
            tx.execute("UPDATE sync_clock SET rev = rev + 1 WHERE id = 1", [])?;
            tx.execute(
                "UPDATE entries SET rev = (SELECT rev FROM sync_clock WHERE id = 1), rev_from = NULL WHERE id = ?1",
                params![id],
            )?;
        }
    }
    tx.commit()
}

/// Stores a screenshot's text and re-indexes, inside a transaction that's already open (sync
/// uses this for text read on the other device). True if the text is new or different.
pub fn set_image_text_in(tx: &Connection, name: &str, text: &str) -> rusqlite::Result<bool> {
    let before: Option<String> =
        tx.query_row("SELECT text FROM image_text WHERE name = ?1", params![name], |r| r.get(0)).optional()?;
    if before.as_deref() == Some(text.trim()) {
        return Ok(false);
    }
    tx.execute(
        "INSERT INTO image_text (name, text, read_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(name) DO UPDATE SET text = excluded.text, read_at = excluded.read_at",
        params![name, text.trim(), now_ms()],
    )?;
    tx.execute(
        &format!(
            "UPDATE entries_fts SET screenshots = {}
             WHERE rowid IN (SELECT id FROM entries WHERE instr(body, '](img:' || ?1 || ')') > 0)",
            shots_of("(SELECT body FROM entries WHERE id = entries_fts.rowid)")
        ),
        params![name],
    )?;
    Ok(true)
}

/// Screenshots whose text has already been read (whether or not any was found).
pub fn read_images(conn: &Connection) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM image_text")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    rows.collect()
}

/// Drops the read text of screenshots that were deleted.
pub fn forget_image_text(conn: &Connection, names: &[String]) -> rusqlite::Result<()> {
    for name in names {
        conn.execute("DELETE FROM image_text WHERE name = ?1", params![name])?;
    }
    Ok(())
}

// ---------- backup helpers ----------

/// Cheap "did anything change?" signature, so daily backups skip identical copies.
pub fn fingerprint(conn: &Connection) -> rusqlite::Result<String> {
    conn.query_row(
        "SELECT (SELECT count(*) || ':' || coalesce(max(updated_at), 0) || ':' || coalesce(sum(pinned), 0)
                     || ':' || coalesce(sum(id), 0) || ':' || coalesce(sum(deleted_at), 0) FROM entries)
             || ':' || (SELECT count(*) || ':' || coalesce(max(id), 0) FROM entry_versions)",
        [],
        |r| r.get(0),
    )
}

/// Writes a consistent, compacted copy of the live database to `dest` (must not exist).
pub fn vacuum_into(conn: &Connection, dest: &Path) -> rusqlite::Result<()> {
    conn.execute("VACUUM INTO ?1", params![dest.to_string_lossy()])?;
    Ok(())
}

/// Local time as "2026-11-18_143005", for backup folder names.
pub fn local_stamp(conn: &Connection) -> rusqlite::Result<String> {
    conn.query_row("SELECT strftime('%Y-%m-%d_%H%M%S', 'now', 'localtime')", [], |r| r.get(0))
}

pub fn all_settings(conn: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare("SELECT key, value FROM settings")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

pub fn get_setting(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get(0))
        .optional()
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        init(&c).unwrap();
        c
    }

    #[test]
    fn create_search_update_delete() {
        let c = mem();
        let e = create_entry(&c, "Fixed docker DNS", "", &["Docker".into(), " networking ".into()]).unwrap();
        assert_eq!(e.tags, vec!["docker", "networking"]);
        update_entry(&c, e.id, "Fixed docker DNS", "Edited /etc/resolv.conf and restarted", &e.tags).unwrap();

        let hits = list_entries(&c, Some("resolv"), None).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].snippet.contains(HIT_START));

        assert_eq!(list_entries(&c, Some("doc"), Some("docker")).unwrap().len(), 1);
        assert_eq!(list_entries(&c, None, Some("python")).unwrap().len(), 0);
        assert_eq!(list_entries(&c, Some("\"weird ( query"), None).unwrap().len(), 0);

        assert_eq!(list_tags(&c).unwrap().len(), 2);
        let before = fingerprint(&c).unwrap();
        trash_entry(&c, e.id).unwrap();
        assert!(list_entries(&c, Some("resolv"), None).unwrap().is_empty());
        assert_ne!(before, fingerprint(&c).unwrap());
    }

    #[test]
    fn trash_restore_and_purge() {
        let c = mem();
        let e = create_entry(&c, "Keep me", "notes", &["a".into()]).unwrap();
        trash_entry(&c, e.id).unwrap();
        assert_eq!(list_entries(&c, None, None).unwrap().len(), 0);
        assert_eq!(list_tags(&c).unwrap().len(), 0);
        assert_eq!(trash_count(&c).unwrap(), 1);

        restore_entry(&c, e.id).unwrap();
        assert_eq!(list_entries(&c, None, None).unwrap().len(), 1);

        trash_entry(&c, e.id).unwrap();
        assert_eq!(purge_expired_trash(&c).unwrap(), 0); // too recent
        assert_eq!(purge_trash(&c, 0).unwrap(), 1);
        assert!(get_entry(&c, e.id).unwrap().is_none());
    }

    #[test]
    fn query_filters() {
        assert_eq!(
            parse_query("dns tag:Docker after:2026-10 has:image is:pinned http://x.io"),
            Filters {
                text: "dns http://x.io".into(),
                tags: vec!["docker".into()],
                after: vec![("2026-10-01".into(), "+1 month")],
                has: vec!["image".into()],
                pinned: true,
                ..Default::default()
            }
        );
        assert_eq!(parse_query("before:nonsense").text, "before:nonsense");

        let c = mem();
        let a = create_entry(&c, "Screenshot fix", "see ![s](img:1.png) and `ls`", &["docker".into()]).unwrap();
        let b = create_entry(&c, "Plain", "nothing here", &[]).unwrap();
        set_pinned(&c, b.id, true).unwrap();
        c.execute("UPDATE entries SET created_at = ?2 WHERE id = ?1", params![b.id, local_to_ms(&c, "2020-03-15 12:00").unwrap()])
            .unwrap();

        let ids = |q: &str| list_entries(&c, Some(q), None).unwrap().iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(ids("has:image"), vec![a.id]);
        assert_eq!(ids("has:code tag:docker"), vec![a.id]);
        assert_eq!(ids("is:pinned"), vec![b.id]);
        assert_eq!(ids("on:2020-03"), vec![b.id]);
        assert_eq!(ids("before:2021"), vec![b.id]);
        assert_eq!(ids("after:2021"), vec![a.id]);
        assert_eq!(ids("screenshot after:2021"), vec![a.id]);
        assert!(ids("screenshot before:2021").is_empty());
    }

    #[test]
    fn history_versions_and_restore() {
        let c = mem();
        let e = create_entry(&c, "", "", &[]).unwrap();
        update_entry(&c, e.id, "Title", "first version", &[]).unwrap(); // old state was blank → no version
        assert_eq!(list_versions(&c, e.id).unwrap().len(), 0);

        update_entry(&c, e.id, "Title", "second version", &[]).unwrap(); // first snapshot
        let v = list_versions(&c, e.id).unwrap();
        assert_eq!(v.len(), 1);
        assert!(v[0].snippet.contains("first"));
        update_entry(&c, e.id, "Title", "third version", &[]).unwrap(); // within 10 min → no new version
        assert_eq!(list_versions(&c, e.id).unwrap().len(), 1);

        let restored = restore_version(&c, e.id, v[0].id).unwrap().unwrap();
        assert_eq!(restored.body, "first version");
        assert_eq!(list_versions(&c, e.id).unwrap().len(), 2); // "third version" saved before restoring

        purge_entry(&c, e.id).unwrap();
        assert!(list_versions(&c, e.id).unwrap().is_empty());
    }

    #[test]
    fn saving_over_a_change_made_elsewhere_is_refused() {
        let c = mem();
        let e = create_entry(&c, "Note", "first", &[]).unwrap();
        // Another program (bt) appends while the note is open in a window.
        update_entry(&c, e.id, "Note", "first\n\nappended", &[]).unwrap();

        // The window still thinks the note is as it loaded it: its save is refused.
        let Save::Conflict(now) = save_entry(&c, e.id, "Note", "first, edited", &[], Some(e.updated_at), false).unwrap() else {
            panic!("expected a conflict")
        };
        assert_eq!(now.body, "first\n\nappended");
        assert_eq!(get_entry(&c, e.id).unwrap().unwrap().body, "first\n\nappended");

        // Saving against the current version works, and keeps the one it replaces in history.
        let Save::Saved(saved) =
            save_entry(&c, e.id, "Note", "first, edited\n\nappended", &[], Some(now.updated_at), true).unwrap()
        else {
            panic!("expected a save")
        };
        assert!(saved.updated_at > now.updated_at);
        assert!(list_versions(&c, e.id).unwrap().iter().any(|v| v.snippet.contains("appended")));

        assert!(matches!(save_entry(&c, 999, "x", "", &[], None, false).unwrap(), Save::Missing));
        trash_entry(&c, e.id).unwrap();
        assert!(get_entry(&c, e.id).unwrap().unwrap().trashed);
    }

    #[test]
    fn notices_writes_from_other_programs() {
        let dir = std::env::temp_dir().join(format!("bt-dv-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = open(&dir.join("x.db")).unwrap();
        let before = data_version(&app).unwrap();
        create_entry(&app, "own write", "", &[]).unwrap();
        assert_eq!(data_version(&app).unwrap(), before, "its own writes don't count");
        let cli = open(&dir.join("x.db")).unwrap();
        create_entry(&cli, "from bt", "", &[]).unwrap();
        assert_ne!(data_version(&app).unwrap(), before);
        drop((app, cli));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn referenced_images_include_trash_and_history() {
        let c = mem();
        let e = create_entry(&c, "T", "![](img:a.png)", &[]).unwrap();
        update_entry(&c, e.id, "T", "![](img:b.png)", &[]).unwrap();
        let other = create_entry(&c, "U", "![](img:c.png)", &[]).unwrap();
        trash_entry(&c, other.id).unwrap();
        let refs = referenced_images(&c).unwrap();
        assert!(refs.contains("a.png") && refs.contains("b.png") && refs.contains("c.png"));
    }

    #[test]
    fn migrates_old_database() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE entries (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL DEFAULT '',
             body TEXT NOT NULL DEFAULT '', tags TEXT NOT NULL DEFAULT '', pinned INTEGER NOT NULL DEFAULT 0,
             created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             INSERT INTO entries (title, created_at, updated_at) VALUES ('old', 1, 1);",
        )
        .unwrap();
        init(&c).unwrap();
        init(&c).unwrap(); // idempotent
        assert_eq!(list_entries(&c, None, None).unwrap().len(), 1);
    }

    #[test]
    fn screenshot_text_is_searchable() {
        let c = mem();
        let e = create_entry(&c, "Installer failed", "see ![](img:1-0.png)", &[]).unwrap();
        let other = create_entry(&c, "Unrelated", "no images", &[]).unwrap();
        let ids = |q: &str| list_entries(&c, Some(q), None).unwrap().iter().map(|e| e.id).collect::<Vec<_>>();
        assert!(ids("0x80070005").is_empty());

        // OCR finishes after the entry was saved...
        set_image_text(&c, "1-0.png", "Error 0x80070005\nAccess is denied").unwrap();
        assert_eq!(ids("0x80070005"), vec![e.id]);
        assert_eq!(ids("installer denied"), vec![e.id]); // title + screenshot together
        let hit = &list_entries(&c, Some("denied"), None).unwrap()[0];
        assert!(hit.snippet.contains("Access"));

        // ...or before: a later entry showing the same image gets its text straight away.
        let again = create_entry(&c, "Same screenshot", "![](img:1-0.png)", &[]).unwrap();
        let mut both = ids("0x80070005");
        both.sort();
        assert_eq!(both, vec![e.id, again.id]);

        // Edits keep it, removing the image drops it.
        update_entry(&c, e.id, "Installer failed", "see ![](img:1-0.png) and ran as admin", &[]).unwrap();
        assert!(ids("0x80070005").contains(&e.id));
        update_entry(&c, e.id, "Installer failed", "ran as admin", &[]).unwrap();
        assert!(!ids("0x80070005").contains(&e.id));
        assert!(!ids("denied").contains(&other.id));

        assert!(read_images(&c).unwrap().contains("1-0.png"));
        forget_image_text(&c, &["1-0.png".into()]).unwrap();
        assert!(read_images(&c).unwrap().is_empty());
    }

    #[test]
    fn search_any_word_ranks_partial_matches() {
        let c = mem();
        let a = create_entry(&c, "WSL DNS broken", "fixed resolv.conf", &[]).unwrap();
        create_entry(&c, "Printer", "driver reinstall", &[]).unwrap();
        let q = "Temporary failure in name resolution: wsl dns";
        assert!(list_entries(&c, Some(q), None).unwrap().is_empty()); // not every word
        let hits = search_any(&c, q).unwrap();
        assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![a.id]);
        assert!(search_any(&c, "a in of").unwrap().is_empty()); // only short words
        assert!(search_any(&c, "").unwrap().is_empty());
    }

    #[test]
    fn upgrades_old_search_index() {
        // A database from before screenshot search: FTS indexed straight from `entries`.
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE entries (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL DEFAULT '',
             body TEXT NOT NULL DEFAULT '', tags TEXT NOT NULL DEFAULT '', pinned INTEGER NOT NULL DEFAULT 0,
             created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, deleted_at INTEGER);
             CREATE VIRTUAL TABLE entries_fts USING fts5(title, body, tags, content = 'entries', content_rowid = 'id');
             CREATE TRIGGER entries_ai AFTER INSERT ON entries BEGIN
               INSERT INTO entries_fts(rowid, title, body, tags) VALUES (new.id, new.title, new.body, new.tags);
             END;
             INSERT INTO entries (title, body, created_at, updated_at) VALUES ('old docker note', 'body', 1, 1);",
        )
        .unwrap();
        init(&c).unwrap();
        init(&c).unwrap(); // idempotent
        assert_eq!(list_entries(&c, Some("docker"), None).unwrap().len(), 1);
        let trigger: String = c
            .query_row("SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'entries_ai'", [], |r| r.get(0))
            .unwrap();
        assert!(trigger.contains("screenshots"), "the old trigger was replaced");
        let e = create_entry(&c, "new note", "after upgrade", &[]).unwrap();
        update_entry(&c, e.id, "new note", "edited after upgrade", &[]).unwrap();
        assert_eq!(list_entries(&c, Some("edited"), None).unwrap().len(), 1);
        purge_entry(&c, e.id).unwrap();
        assert!(list_entries(&c, Some("edited"), None).unwrap().is_empty());
    }

    #[test]
    fn older_version_reopening_an_upgraded_database_keeps_working() {
        let c = mem();
        let e = create_entry(&c, "note", "first", &[]).unwrap();
        // What an older version runs at startup: its own triggers, only if missing.
        c.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS entries_au AFTER UPDATE OF title, body, tags ON entries BEGIN
               INSERT INTO entries_fts(entries_fts, rowid, title, body, tags) VALUES ('delete', old.id, old.title, old.body, old.tags);
             END;",
        )
        .unwrap();
        update_entry(&c, e.id, "note", "second", &[]).unwrap();
        assert_eq!(list_entries(&c, Some("second"), None).unwrap().len(), 1);
    }

    #[test]
    fn typos_are_counted() {
        let t = |a: &str, b: &str| typos(&a.chars().collect::<Vec<_>>(), &b.chars().collect::<Vec<_>>(), 2);
        assert_eq!(t("nginx", "nginx"), Some(0));
        assert_eq!(t("ngnix", "nginx"), Some(1), "swapped letters are one typo");
        assert_eq!(t("sertificate", "certificate"), Some(1));
        assert_eq!(t("kubrnetes", "kubernetes"), Some(1));
        assert_eq!(t("postgress", "postgres"), Some(1));
        assert_eq!(t("docker", "dkcore"), None);
    }

    #[test]
    fn recent_is_the_start_of_the_whole_list() {
        let c = mem();
        for i in 0..10 {
            import_entry(&c, &format!("note {i}"), "some text", &["t".into()], i, i * 1000).unwrap();
        }
        set_pinned(&c, 3, true).unwrap();
        trash_entry(&c, 10).unwrap();
        let ids = |l: Vec<EntrySummary>| l.iter().map(|e| e.id).collect::<Vec<_>>();
        let recent = list_recent(&c, 4).unwrap();
        assert_eq!(recent[0].snippet, "some text");
        let recent = ids(recent);
        assert_eq!(recent, [3, 9, 8, 7]);
        assert_eq!(recent, ids(list_entries(&c, None, None).unwrap())[..4]);
        assert_eq!(list_recent(&c, 50).unwrap().len(), 9);
    }

    #[test]
    fn misspelled_searches_find_the_closest_words() {
        let c = mem();
        create_entry(&c, "Renew the certificate", "certbot renew --nginx", &["ops".into()]).unwrap();
        create_entry(&c, "Kubernetes pods", "kubectl get pods", &[]).unwrap();
        create_entry(&c, "Unrelated", "nothing here", &[]).unwrap();

        assert!(list_entries(&c, Some("ngnix sertificate"), None).unwrap().is_empty());
        let r = search_fuzzy(&c, "ngnix sertificate", None).unwrap().expect("found");
        assert_eq!(r.entries.len(), 1);
        assert_eq!(r.entries[0].title, "Renew the certificate");
        assert_eq!(r.corrected, "nginx certificate");

        // A word still being typed, misspelled: compared with the start of words.
        let r = search_fuzzy(&c, "kubrne", None).unwrap().expect("found");
        assert_eq!(r.entries[0].title, "Kubernetes pods");

        // Filters still apply.
        assert!(search_fuzzy(&c, "ngnix tag:ops", None).unwrap().is_some());
        assert!(search_fuzzy(&c, "ngnix tag:home", None).unwrap().is_none());
        // Nothing to correct, a word with no close match, or too short to guess: nothing.
        assert!(search_fuzzy(&c, "nginx", None).unwrap().is_none());
        assert!(search_fuzzy(&c, "nginx zzzzzzzz", None).unwrap().is_none());
        assert!(search_fuzzy(&c, "kub", None).unwrap().is_none());
    }

    #[test]
    fn tags_can_be_renamed_merged_and_removed() {
        let c = mem();
        let a = create_entry(&c, "a", "", &["k8s".into(), "ops".into()]).unwrap();
        let b = create_entry(&c, "b", "", &["kubernetes".into()]).unwrap();
        let t = create_entry(&c, "trashed", "", &["k8s".into()]).unwrap();
        trash_entry(&c, t.id).unwrap();

        // Renaming onto an existing tag merges them, trashed notes included.
        assert_eq!(rename_tag(&c, "#K8s", "Kubernetes").unwrap(), 2);
        let tags = |id| get_entry(&c, id).unwrap().unwrap().tags;
        assert_eq!(tags(a.id), ["kubernetes", "ops"]);
        assert_eq!(tags(b.id), ["kubernetes"]);
        assert_eq!(tags(t.id), ["kubernetes"]);
        // The note counts as changed (an open editor notices), but only just.
        let after = get_entry(&c, a.id).unwrap().unwrap();
        assert_eq!(after.updated_at, a.updated_at + 1);

        // A tag that is the start of another isn't touched by mistake.
        let o = create_entry(&c, "o", "", &["ops-team".into()]).unwrap();
        assert_eq!(delete_tag(&c, "ops").unwrap(), 1);
        assert_eq!(tags(a.id), ["kubernetes"]);
        assert_eq!(tags(o.id), ["ops-team"]);

        assert_eq!(rename_tag(&c, "kubernetes", "  ").unwrap(), 0, "an empty name changes nothing");
        assert_eq!(rename_tag(&c, "missing", "x").unwrap(), 0);
        assert!(list_entries(&c, Some("tag:kubernetes"), None).unwrap().len() == 2);
    }

    #[test]
    fn previews_show_screenshots_and_attachments() {
        assert_eq!(preview("see ![shot](img:1.png) and [📎 report.pdf](img:2-report.pdf) done"), "see 🖼 and 📎 report.pdf done");
        let c = mem();
        create_entry(&c, "shot", "![s](img:1.png)", &[]).unwrap();
        create_entry(&c, "file", "[📎 a.pdf](img:2-a.pdf)", &[]).unwrap();
        let titles = |q| list_entries(&c, Some(q), None).unwrap().into_iter().map(|e| e.title).collect::<Vec<_>>();
        assert_eq!(titles("has:image"), ["shot"]);
        assert_eq!(titles("has:file"), ["file"]);
    }

    #[test]
    fn vacuum_into_makes_a_readable_copy() {
        let dir = std::env::temp_dir().join(format!("bt-test-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let live = open(&dir.join("live.db")).unwrap();
        create_entry(&live, "Backed up", "body text", &[]).unwrap();
        let copy_path = dir.join("copy.db");
        vacuum_into(&live, &copy_path).unwrap();
        let copy = open(&copy_path).unwrap();
        assert_eq!(list_entries(&copy, Some("body"), None).unwrap().len(), 1);
        assert_eq!(fingerprint(&live).unwrap(), fingerprint(&copy).unwrap());
        drop((live, copy));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
