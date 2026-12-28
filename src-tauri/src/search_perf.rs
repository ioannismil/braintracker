//! How search holds up with thousands of notes. Not part of the normal test run:
//!
//!   cargo test --release --lib search_perf -- --ignored --nocapture
//!
//! Builds databases of made-up notes in a temporary folder (yours is never opened) and times
//! what the windows call while you type. `BT_PERF_SIZES=1000,5000` picks the note counts;
//! `BT_PERF_OUT=<folder>` also writes each search's reply as JSON, as the windows receive it.

use crate::db;
use rusqlite::{params, Connection};
use std::time::Instant;

const RUNS: usize = 15;

/// A small repeatable random number generator (xorshift), so every run has the same notes.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Words notes really use, most common first; made-up ones follow them in `Words`.
const REAL: &str = "the to a and in of for with on is it from this that after docker server error file run \
    config nginx git restart install build fixed update port service database log user command deploy path \
    version node windows linux python key backup certificate ssh container image network proxy script test \
    memory disk query index table connection timeout permission denied failed postgres redis kubernetes pod \
    kubectl branch merge commit rebase token password firewall dns router volume mount package npm cargo rust \
    typescript react component render cache browser cookie header request response json yaml systemd cron \
    journalctl certbot renew domain subnet gateway tailscale coolify traefik android gradle emulator";

struct Words {
    list: Vec<String>,
}

impl Words {
    fn new(rng: &mut Rng) -> Self {
        const SYL: [&str; 30] = [
            "ba", "con", "der", "el", "fi", "gor", "ha", "in", "jo", "ka", "lem", "mi", "nor", "op", "pre", "qua",
            "re", "sta", "ti", "un", "ver", "wi", "xe", "yo", "zu", "tra", "ment", "sol", "pli", "ach",
        ];
        let mut list: Vec<String> = REAL.split_whitespace().map(String::from).collect();
        while list.len() < 20_000 {
            let n = 2 + rng.below(3);
            list.push((0..n).map(|_| SYL[rng.below(SYL.len())]).collect());
        }
        Words { list }
    }

    /// Like real text: a few words are everywhere, most are rare (Zipf). 3% are one-offs such
    /// as addresses and hashes, which is what makes the list of indexed words grow.
    fn pick(&self, rng: &mut Rng) -> String {
        match rng.below(100) {
            0 => format!("10.{}.{}.{}", rng.below(256), rng.below(256), rng.below(256)),
            1 => format!("{:010x}", rng.next() & 0xff_ffff_ffff),
            2 => format!("/srv/{}/{}.conf", self.list[rng.below(self.list.len())], rng.below(1000)),
            _ => self.list[((self.list.len() as f64).powf(rng.unit()) - 1.0) as usize].clone(),
        }
    }

    fn text(&self, rng: &mut Rng, words: usize) -> String {
        let mut out = String::new();
        for i in 0..words {
            if i > 0 {
                out.push_str(if i % 14 == 0 { "\n" } else { " " });
            }
            out.push_str(&self.pick(rng));
        }
        out
    }
}

/// `n` notes over three years: mostly short, some long; code in a third, a screenshot with
/// readable text in a fifth, 0–3 of 40 tags each.
fn fill(conn: &Connection, n: usize) -> rusqlite::Result<()> {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let words = Words::new(&mut rng);
    let now = db::now_ms();
    let tx = conn.unchecked_transaction()?;
    for i in 0..n {
        let len = (15.0 * 60f64.powf(rng.unit())) as usize; // 15–900 words, median about 115
        let mut body = words.text(&mut rng, len);
        if rng.below(3) == 0 {
            body.push_str(&format!("\n```\n{}\n```", words.text(&mut rng, 12)));
        }
        if rng.below(5) == 0 {
            let name = format!("{}-0-abc.png", 1_700_000_000_000 + i as i64);
            tx.execute(
                "INSERT INTO image_text (name, text, read_at) VALUES (?1, ?2, ?3)",
                params![name, words.text(&mut rng, 60), now],
            )?;
            body.push_str(&format!("\n![](img:{name})"));
        }
        let title_len = 3 + rng.below(6);
        let title = words.text(&mut rng, title_len);
        let tags: Vec<String> = (0..rng.below(4)).map(|_| words.list[15 + rng.below(40)].clone()).collect();
        let at = now - rng.below(3 * 365 * 86_400) as i64 * 1000;
        db::import_entry(&tx, &title, &body, &tags, at, at)?;
    }
    tx.commit()
}

/// Runs `f` RUNS times and prints the median and slowest time, and what it returned.
fn time(label: &str, mut f: impl FnMut() -> String) {
    let mut found = f(); // not counted: the first run also reads from disk
    let mut ms: Vec<f64> = (0..RUNS)
        .map(|_| {
            let t = Instant::now();
            found = f();
            t.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    ms.sort_by(f64::total_cmp);
    println!("  {label:<44} {:>8.2} {:>8.2}   {found}", ms[RUNS / 2], ms[RUNS - 1]);
}

#[test]
#[ignore = "a benchmark: run it with --release --ignored --nocapture"]
fn search_perf() {
    let sizes = std::env::var("BT_PERF_SIZES").unwrap_or_else(|_| "1000,5000".into());
    let out = std::env::var_os("BT_PERF_OUT").map(std::path::PathBuf::from);
    for n in sizes.split(',').map(|s| s.trim().parse::<usize>().expect("BT_PERF_SIZES")) {
        let dir = std::env::temp_dir().join(format!("braintracker-perf-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("perf.db");
        let conn = db::open(&path).unwrap();
        fill(&conn, n).unwrap();
        drop(conn);
        let t = Instant::now();
        let conn = db::open(&path).unwrap();
        let opened = t.elapsed().as_secs_f64() * 1000.0;
        let mb = std::fs::metadata(&path).unwrap().len() as f64 / 1e6;
        println!("\n{n} notes ({mb:.0} MB, opens in {opened:.1} ms){:>17} {:>8}   finds", "median", "slowest");

        // Each includes turning the reply into JSON, as sending it to the window does.
        let searches: [(&str, &str, Option<&str>); 10] = [
            ("no search (whole list)", "", None),
            ("one letter: d", "d", None),
            ("common word: docker", "docker", None),
            ("two words: docker network", "docker network", None),
            ("half-typed: kube", "kube", None),
            ("less common word: emulator", "emulator", None),
            ("common word in a tag: docker + #nginx", "docker", Some("nginx")),
            ("filters: docker tag:server after:2025", "docker tag:server after:2025", None),
            ("filter only: has:image", "has:image", None),
            ("nothing found: zzzzzzzz", "zzzzzzzz", None),
        ];
        for (i, (label, q, tag)) in searches.iter().enumerate() {
            let run = || serde_json::to_string(&db::list_entries(&conn, Some(q), *tag).unwrap()).unwrap();
            time(label, || {
                let json = run();
                format!("{} notes, {} KB", json.matches("\"snippet\":").count(), json.len() / 1024)
            });
            if let Some(out) = &out {
                std::fs::create_dir_all(out).unwrap();
                std::fs::write(out.join(format!("{n}-{i}.json")), run()).unwrap();
            }
        }
        time("opening quick search (6 recent notes)", || format!("{} notes", db::list_recent(&conn, 6).unwrap().len()));
        let fuzzy = |q: &str| match db::search_fuzzy(&conn, q, None).unwrap() {
            Some(r) => format!("{} notes for \"{}\"", r.entries.len(), r.corrected),
            None => "nothing".into(),
        };
        time("typo fallback: kubernetse", || fuzzy("kubernetse"));
        time("typo fallback, 2 words: ngnix certifcate", || fuzzy("ngnix certifcate"));
        time("typo fallback, no close word: qqqqwwwwxxxx", || fuzzy("qqqqwwwwxxxx"));
        let error = "error the connection to the database server failed after timeout permission denied for user zzzzzzzz";
        time("any-word fallback: a whole error message", || format!("{} notes", db::search_any(&conn, error).unwrap().len()));
        time("tag list (loaded with every search)", || format!("{} tags", db::list_tags(&conn).unwrap().len()));

        let e = db::get_entry(&conn, n as i64 / 2).unwrap().unwrap();
        let mut k = 0;
        time("saving a note (updates the index)", || {
            k += 1;
            db::save_entry(&conn, e.id, &e.title, &format!("{} {k}", e.body), &e.tags, None, false).unwrap();
            String::new()
        });
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
