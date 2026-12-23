//! `blindhunk cache stats|prune|repair` over the disposable cache. Every spawn gets its own
//! temporary `BLINDHUNK_HOME` (DEC-012); tests inspect the databases with `rusqlite`.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use blindhunk_repo::store::{Location, Store};
use rusqlite::{Connection, params};
use serde_json::Value;
use support::{BIN, GitRepo, error_of, pairs};

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn now() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

/// A temporary `BLINDHUNK_HOME` plus native fixture copies; each copy is its own root.
struct World {
    tmp: tempfile::TempDir,
    home: PathBuf,
}

impl World {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        Self { tmp, home }
    }

    /// Copies the native fixture to `<tmp>/<rel>` and runs one demo there; returns the canonical copy.
    fn demo(&self, rel: &str) -> PathBuf {
        let copy = self.tmp.path().join(rel);
        copy_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/retry/native"),
            &copy,
        );
        let copy = copy.canonicalize().unwrap();
        let out = Command::new(BIN)
            .args([
                "demo",
                "--runtime",
                "native",
                "--format",
                "json",
                "--fixture-dir",
            ])
            .arg(&copy)
            .env("BLINDHUNK_HOME", &self.home)
            .output()
            .unwrap();
        assert!(out.status.code().is_some_and(|c| c <= 1), "{out:?}");
        copy
    }

    /// Like `json`, from `cwd`.
    fn json_in(&self, cwd: &Path, args: &[&str]) -> Value {
        let out = Command::new(BIN)
            .args(args)
            .current_dir(cwd)
            .env("BLINDHUNK_HOME", &self.home)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .env("BLINDHUNK_HOME", &self.home)
            .output()
            .unwrap()
    }

    /// Runs a command expected to exit 0 and parses its JSON stdout.
    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
    }

    fn root_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = fs::read_dir(self.home.join("cache/roots"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        ids.sort();
        ids
    }

    fn cache_db(&self, root: &str) -> Connection {
        Connection::open(
            self.home
                .join("cache/roots")
                .join(root)
                .join("cache.sqlite"),
        )
        .unwrap()
    }

    fn history_db(&self, root: &str) -> Connection {
        Connection::open(
            self.home
                .join("data/roots")
                .join(root)
                .join("history.sqlite"),
        )
        .unwrap()
    }

    /// The root ID whose cache `meta` names `alias`.
    fn root_of(&self, alias: &str) -> String {
        self.root_ids()
            .into_iter()
            .find(|id| {
                self.cache_db(id)
                    .query_row("SELECT value FROM meta WHERE key = 'root_alias'", [], |r| {
                        r.get::<_, String>(0)
                    })
                    .is_ok_and(|a| a == alias)
            })
            .unwrap_or_else(|| panic!("no root with alias {alias}"))
    }

    /// Replaces every entry of `root` with the seeded `(key, used_at, bytes)` rows.
    fn seed(&self, root: &str, rows: &[(&str, i64, usize)]) {
        let db = self.cache_db(root);
        db.execute("DELETE FROM entries", []).unwrap();
        for (key, used_at, size) in rows {
            insert_entry(&db, key, *used_at, &vec![7u8; *size]);
        }
    }
}

fn insert_entry(db: &Connection, key: &str, used_at: i64, payload: &[u8]) {
    db.execute(
        "INSERT INTO entries (key, component, worktree_id, created_at, used_at, bytes, payload, \
         checksum, source_run_id) VALUES (?1, 'demo-cell:seed', 'BH-WT-seed', ?2, ?2, ?3, ?4, ?5, 'run-seed')",
        params![
            key,
            used_at,
            i64::try_from(payload.len()).unwrap(),
            payload,
            blake3::hash(payload).to_hex().to_string()
        ],
    )
    .unwrap();
}

fn entry_keys(db: &Connection) -> Vec<String> {
    let mut stmt = db.prepare("SELECT key FROM entries ORDER BY key").unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn stats_match_store_contents_per_root() {
    let w = World::new();
    w.demo("one");
    w.demo("two");
    let ids = w.root_ids();
    assert_eq!(ids.len(), 2, "{ids:?}");
    // Give the roots distinct, known ages so oldest and newest differ.
    let (a, b) = (w.root_of("one"), w.root_of("two"));
    w.seed(&a, &[("k1", 1_700_000_100, 10), ("k2", 1_700_000_200, 20)]);
    w.seed(&b, &[("k3", 1_700_000_300, 30)]);

    let stats = w.json(&["cache", "stats", "--json"]);
    assert_eq!(stats["data_dir"], w.home.join("data").to_str().unwrap());
    assert_eq!(stats["cache_dir"], w.home.join("cache").to_str().unwrap());
    let roots = stats["roots"].as_array().unwrap();
    assert_eq!(roots.len(), 2);
    for root in roots {
        let id = root["root_id"].as_str().unwrap();
        let (n, bytes, oldest, newest): (i64, i64, Option<i64>, Option<i64>) = w
            .cache_db(id)
            .query_row(
                "SELECT count(*), coalesce(sum(bytes), 0), min(used_at), max(used_at) FROM entries",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(root["entries"], n, "{id}");
        assert_eq!(root["bytes"], bytes, "{id}");
        assert_eq!(
            root["oldest_used_at"],
            oldest.map_or(Value::Null, Value::from)
        );
        assert_eq!(
            root["newest_used_at"],
            newest.map_or(Value::Null, Value::from)
        );
        let alias = root["root_alias"].as_str().unwrap();
        let path = fs::canonicalize(w.tmp.path().join(alias)).unwrap();
        assert_eq!(root["root_path"], path.to_str().unwrap(), "{id}");
    }
    assert_eq!(stats["entries"], 3);
    assert_eq!(stats["bytes"], 60);
    let text = String::from_utf8(w.run(&["cache", "stats"]).stdout).unwrap();
    for id in &ids {
        assert!(text.contains(id.as_str()), "{text}");
    }
    // Text prints times as RFC 3339 UTC; JSON above keeps the seconds.
    assert!(
        text.contains("oldest used_at 2023-11-14T22:15:00Z, newest used_at 2023-11-14T22:16:40Z"),
        "{text}"
    );
    let out = w.run(&["cache", "prune", "--retain-days", "1"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("\n2023-11-14T22:15:00Z\t"), "{text}");
}

#[test]
fn stats_on_fresh_store_prints_dirs_and_zeros() {
    let w = World::new();
    let out = w.run(&["cache", "stats"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains(w.home.join("data").to_str().unwrap()),
        "{text}"
    );
    assert!(
        text.contains(w.home.join("cache").to_str().unwrap()),
        "{text}"
    );
    assert!(text.contains("roots: 0, entries: 0, bytes: 0"), "{text}");
    let stats = w.json(&["cache", "stats", "--format", "json"]);
    assert_eq!(stats["roots"], serde_json::json!([]));
    assert_eq!((&stats["entries"], &stats["bytes"]), (&0.into(), &0.into()));
    for sub in ["prune", "repair"] {
        let out = w.run(&["cache", sub, "--json"]);
        assert_eq!(out.status.code(), Some(0), "{sub}: {out:?}");
    }
    assert!(
        !w.home.exists(),
        "cache commands create nothing on a fresh store"
    );
}

#[test]
fn prune_preview_lists_exactly_removed_oldest_first() {
    let w = World::new();
    w.demo("one");
    w.demo("two");
    let (a, b) = (w.root_of("one"), w.root_of("two"));
    let t = now() - 1000;
    // 500 bytes in total; `--max-bytes 250` evicts oldest first, ties by key, then by root ID.
    w.seed(
        &a,
        &[
            ("k-c", t, 100),
            ("k-a", t, 100),
            ("k-b", t - 50, 100),
            ("k-d", t - 10, 100),
        ],
    );
    w.seed(&b, &[("k-a", t, 100)]);
    let tied_first = if a < b { a.clone() } else { b.clone() };
    let expected = vec![
        ("k-b".to_owned(), a.clone()),
        ("k-d".to_owned(), a.clone()),
        ("k-a".to_owned(), tied_first),
    ];
    let history_before = (
        w.history_db(&a)
            .query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        w.history_db(&b)
            .query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
            .unwrap(),
    );

    let exact = w.json(&["cache", "prune", "--max-bytes", "500", "--json"]);
    assert_eq!(exact["entry_count"], 0, "a total equal to the budget stays");
    let preview = w.json(&["cache", "prune", "--max-bytes", "250", "--json"]);
    assert_eq!(preview["applied"], false);
    assert_eq!(preview["message"], "nothing deleted");
    assert_eq!(pairs(&preview, "key", "root_id"), expected);
    assert_eq!(preview["entry_count"], 3);
    assert_eq!(preview["bytes"], 300);
    let affected: std::collections::BTreeSet<&String> = expected.iter().map(|e| &e.1).collect();
    let named: Vec<&str> = preview["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["root_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        named,
        affected.iter().map(|s| s.as_str()).collect::<Vec<_>>()
    );
    assert!(
        preview["export_hint"]
            .as_str()
            .unwrap()
            .contains("data export")
    );
    assert_eq!(entry_keys(&w.cache_db(&a)), ["k-a", "k-b", "k-c", "k-d"]);
    assert_eq!(entry_keys(&w.cache_db(&b)), ["k-a"]);

    let text_out = w.run(&["cache", "prune", "--max-bytes", "250"]);
    assert_eq!(text_out.status.code(), Some(0), "{text_out:?}");
    let text = String::from_utf8(text_out.stdout).unwrap();
    assert!(text.contains("3 entries"), "{text}");
    assert!(text.contains("300 bytes"), "{text}");
    assert!(text.contains("nothing deleted"), "{text}");
    assert!(text.contains("data export"), "{text}");
    let order: Vec<usize> = ["k-b", "k-d", "k-a"]
        .map(|k| text.find(k).unwrap())
        .to_vec();
    assert!(order.is_sorted(), "{text}");
    assert_eq!(
        entry_keys(&w.cache_db(&a)).len(),
        4,
        "preview removes nothing"
    );

    let applied = w.json(&["cache", "prune", "--max-bytes", "250", "--yes", "--json"]);
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["message"], "deleted");
    assert_eq!(applied["deleted"], 3);
    assert_eq!(pairs(&applied, "key", "root_id"), expected);
    let (left_a, left_b) = (entry_keys(&w.cache_db(&a)), entry_keys(&w.cache_db(&b)));
    // the tied `k-a` goes from the root with the smaller ID.
    let (survivor_a, survivor_b): (&[&str], &[&str]) = if a < b {
        (&["k-c"], &["k-a"])
    } else {
        (&["k-a", "k-c"], &[])
    };
    assert_eq!(left_a, survivor_a);
    assert_eq!(left_b, survivor_b);
    let history_after = (
        w.history_db(&a)
            .query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        w.history_db(&b)
            .query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
            .unwrap(),
    );
    assert_eq!(history_before, history_after);
}

#[test]
fn prune_retain_days_removes_aged_entries() {
    let w = World::new();
    w.demo("one");
    let a = w.root_of("one");
    let t = now();
    // The default retention is 30 days.
    w.seed(
        &a,
        &[("d29", t - 29 * 86_400, 10), ("d31", t - 31 * 86_400, 10)],
    );
    let aged = w.json(&["cache", "prune", "--json"]);
    assert_eq!(pairs(&aged, "key", "root_id"), [("d31".into(), a.clone())]);
    let two_days = 2 * 86_400;
    w.seed(
        &a,
        &[
            ("aged-b", t - two_days, 10),
            ("aged-a", t - two_days - 500, 10),
            ("fresh", t - 60, 10),
        ],
    );
    // Nothing is two days too old by default.
    let none = w.json(&["cache", "prune", "--json"]);
    assert_eq!(none["entry_count"], 0);
    assert_eq!(none["applied"], false);

    let preview = w.json(&["cache", "prune", "--retain-days", "1", "--json"]);
    assert_eq!(preview["applied"], false);
    let expected = vec![
        ("aged-a".to_owned(), a.clone()),
        ("aged-b".to_owned(), a.clone()),
    ];
    assert_eq!(pairs(&preview, "key", "root_id"), expected);
    assert_eq!(entry_keys(&w.cache_db(&a)).len(), 3);

    let applied = w.json(&["cache", "prune", "--retain-days", "1", "--yes", "--json"]);
    assert_eq!(applied["applied"], true);
    assert_eq!(pairs(&applied, "key", "root_id"), expected);
    assert_eq!(entry_keys(&w.cache_db(&a)), ["fresh"]);
}

fn history_state(w: &World, root: &str) -> (i64, i64, Vec<u8>) {
    let h = w.history_db(root);
    let count = |t: &str| {
        h.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))
            .unwrap()
    };
    let dir = w.home.join("data/roots").join(root);
    let mut bytes = Vec::new();
    for name in ["history.sqlite", "history.sqlite-wal"] {
        bytes.extend(fs::read(dir.join(name)).unwrap_or_default());
    }
    (count("runs"), count("task_starts"), bytes)
}

#[test]
fn prune_and_repair_leave_history_unchanged() {
    let w = World::new();
    // A Git root records task starts; a directory root records demo runs.
    let repo = GitRepo::new();
    repo.write("src/lib.rs", "pub fn f() {}\n");
    repo.commit_all("base");
    for _ in 0..2 {
        let out = Command::new(BIN)
            .args(["snapshot", "--capture-task-start", "--json"])
            .current_dir(&repo.dir)
            .env("BLINDHUNK_HOME", &w.home)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
    }
    w.demo("one");
    // Give the Git root a cache database too, so its history sits beside cache rows that change.
    let snap = w.json_in(&repo.dir, &["snapshot", "--json"]);
    let git_root = snap["root"]["root_id"].as_str().unwrap().to_owned();
    let location = Location {
        data: w.home.join("data"),
        cache: w.home.join("cache"),
    };
    Store::open(&location)
        .unwrap()
        .cache_db(
            &git_root,
            snap["root"]["root_alias"].as_str().unwrap(),
            &repo.dir,
        )
        .unwrap();
    let roots: Vec<String> = fs::read_dir(w.home.join("data/roots"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(roots.len(), 2, "{roots:?}");
    assert_eq!(w.root_ids().len(), 2, "both roots have a cache database");
    for id in w.root_ids() {
        w.seed(
            &id,
            &[("old", now() - 3 * 86_400, 10), ("new", now() - 5, 10)],
        );
    }
    let before: Vec<_> = roots.iter().map(|r| history_state(&w, r)).collect();
    assert!(before.iter().any(|b| b.0 > 0), "demo run rows exist");
    let git_at = roots.iter().position(|r| r == &git_root).unwrap();
    assert_eq!(before[git_at].1, 2, "the Git root recorded two task starts");

    let pruned = w.json(&["cache", "prune", "--retain-days", "1", "--yes", "--json"]);
    assert_eq!(pruned["entry_count"], 2, "one aged entry per root");
    assert!(
        entry_keys(&w.cache_db(&git_root)) == ["new"],
        "the Git root's cache changed"
    );
    let repaired = w.json(&["cache", "repair", "--json"]);
    assert_eq!(repaired["corrupt"], 0);
    let after: Vec<_> = roots.iter().map(|r| history_state(&w, r)).collect();
    assert_eq!(before, after, "history rows and bytes are unchanged");
}

#[test]
fn repair_quarantines_corrupt_entry_and_reports_count() {
    let w = World::new();
    w.demo("one");
    let a = w.root_of("one");
    w.seed(
        &a,
        &[
            ("good-1", now() - 30, 10),
            ("bad", now() - 20, 10),
            ("good-2", now() - 10, 10),
        ],
    );
    w.cache_db(&a)
        .execute("UPDATE entries SET payload = x'00ff' WHERE key = 'bad'", [])
        .unwrap();

    let first = w.json(&["cache", "repair", "--json"]);
    assert_eq!(first["corrupt"], 1, "{first}");
    assert_eq!(first["databases_recreated"], 0);
    let db = w.cache_db(&a);
    assert_eq!(entry_keys(&db), ["good-1", "good-2"]);
    let (key, reason): (String, String) = db
        .query_row("SELECT key, reason FROM quarantine", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(
        (key.as_str(), reason.as_str()),
        ("bad", "checksum_mismatch")
    );
    let payload: Vec<u8> = db
        .query_row("SELECT payload FROM quarantine", [], |r| r.get(0))
        .unwrap();
    assert_eq!(payload, [0, 0xff], "the quarantined bytes stay inspectable");
    drop(db);

    let second = w.json(&["cache", "repair", "--json"]);
    assert_eq!(second["corrupt"], 0, "{second}");
    assert_eq!(entry_keys(&w.cache_db(&a)), ["good-1", "good-2"]);

    // A length that disagrees with the payload is corrupt too.
    w.cache_db(&a)
        .execute("UPDATE entries SET bytes = 999 WHERE key = 'good-1'", [])
        .unwrap();
    assert_eq!(w.json(&["cache", "repair", "--json"])["corrupt"], 1);
    assert_eq!(entry_keys(&w.cache_db(&a)), ["good-2"]);
}

fn meta_of(db: &Connection) -> Vec<(String, String)> {
    let mut stmt = db
        .prepare("SELECT key, value FROM meta ORDER BY key")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn files_named(dir: &Path, prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(prefix))
        .collect();
    names.sort();
    names
}

/// A process that still has the database open keeps its WAL and SHM on disk: both move with it, so
/// the replacement cannot replay them.
#[test]
fn repair_moves_a_held_wal_and_shm_with_the_damaged_database() {
    let w = World::new();
    w.demo("one");
    let a = w.root_of("one");
    let dir = w.home.join("cache/roots").join(&a);
    let rows: Vec<(String, i64, usize)> = (0..6)
        .map(|i| (format!("k{i}"), now() - 10, 6000))
        .collect();
    let rows: Vec<(&str, i64, usize)> = rows.iter().map(|(k, t, n)| (k.as_str(), *t, *n)).collect();
    w.seed(&a, &rows);
    // Damaged before the database is held: closing any descriptor of it would drop SQLite's locks.
    let db_path = dir.join("cache.sqlite");
    let mut damaged = fs::read(&db_path).unwrap();
    let from = damaged.len() - 4096;
    damaged[from..].fill(0xff);
    fs::write(&db_path, &damaged).unwrap();
    let held = w.cache_db(&a);
    held.execute("INSERT INTO meta (key, value) VALUES ('held', 'x')", [])
        .unwrap();
    let wal = fs::read(dir.join("cache.sqlite-wal")).unwrap();

    let report = w.json(&["cache", "repair", "--json"]);
    let moved = report["roots"][0]["database_moved_to"].as_str().unwrap();
    assert_eq!(fs::read(moved).unwrap(), damaged);
    assert_eq!(fs::read(format!("{moved}-wal")).unwrap(), wal);
    let name = Path::new(moved).file_name().unwrap().to_str().unwrap();
    assert_eq!(
        files_named(&dir, "cache.sqlite"),
        [
            "cache.sqlite".to_owned(),
            name.to_owned(),
            format!("{name}-shm"),
            format!("{name}-wal")
        ]
    );
    drop(held);
}

#[test]
fn repair_recreates_a_damaged_database_keeping_root_meta() {
    let w = World::new();
    w.demo("one");
    let a = w.root_of("one");
    let dir = w.home.join("cache/roots").join(&a);
    let rows: Vec<(String, i64, usize)> = (0..6)
        .map(|i| (format!("k{i}"), now() - 10, 6000))
        .collect();
    let rows: Vec<(&str, i64, usize)> = rows.iter().map(|(k, t, n)| (k.as_str(), *t, *n)).collect();
    w.seed(&a, &rows);
    let meta = meta_of(&w.cache_db(&a));
    assert!(meta.iter().any(|(k, _)| k == "root_path"), "{meta:?}");
    // Damage the last page, and leave stale WAL and SHM files behind.
    let db_path = dir.join("cache.sqlite");
    let mut bytes = fs::read(&db_path).unwrap();
    let from = bytes.len() - 4096;
    bytes[from..].fill(0xff);
    fs::write(&db_path, bytes).unwrap();
    fs::write(dir.join("cache.sqlite-wal"), b"stale wal bytes").unwrap();
    fs::write(dir.join("cache.sqlite-shm"), b"stale shm bytes").unwrap();
    let damaged = fs::read(&db_path).unwrap();

    let report = w.json(&["cache", "repair", "--json"]);
    assert_eq!(report["databases_recreated"], 1, "{report}");
    let moved = report["roots"][0]["database_moved_to"].as_str().unwrap();
    let kept = files_named(&dir, "cache.sqlite.corrupt-");
    // SQLite removes files that are no WAL and SHM as repair closes the database: only the
    // database is left to move.
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(moved.ends_with(&kept[0]), "{moved} {kept:?}");
    assert_eq!(fs::read(moved).unwrap(), damaged);
    let fresh_wal = fs::read(dir.join("cache.sqlite-wal")).unwrap_or_default();
    assert_ne!(
        fresh_wal, b"stale wal bytes",
        "the stale WAL is not replayed into the new database"
    );
    let db = w.cache_db(&a);
    assert_eq!(
        db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert!(entry_keys(&db).is_empty());
    assert_eq!(
        meta_of(&db),
        meta,
        "root_id, root_alias and root_path survive"
    );
    drop(db);
    let again = w.json(&["cache", "repair", "--json"]);
    assert_eq!(
        (&again["databases_recreated"], &again["corrupt"]),
        (&0.into(), &0.into())
    );
    assert!(again["roots"][0]["database_moved_to"].is_null());
}

#[test]
fn repair_recreates_a_database_with_a_garbage_header() {
    let w = World::new();
    w.demo("one");
    let a = w.root_of("one");
    let dir = w.home.join("cache/roots").join(&a);
    fs::write(
        dir.join("cache.sqlite"),
        b"this is not a database ".repeat(200),
    )
    .unwrap();
    let _ = fs::remove_file(dir.join("cache.sqlite-wal"));
    let _ = fs::remove_file(dir.join("cache.sqlite-shm"));
    // stats names the file and the remedy instead of failing opaquely.
    let out = w.run(&["cache", "stats", "--json", "--root", &a]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let error = error_of(&out);
    assert_eq!(error["code"], "store_error");
    assert!(
        error["message"].as_str().unwrap().contains("cache.sqlite"),
        "{error}"
    );
    assert!(error["remedy"].as_str().unwrap().contains("cache repair"));

    let report = w.json(&["cache", "repair", "--json"]);
    assert_eq!(report["databases_recreated"], 1, "{report}");
    assert_eq!(files_named(&dir, "cache.sqlite.corrupt-").len(), 1);
    let db = w.cache_db(&a);
    assert_eq!(
        db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert!(entry_keys(&db).is_empty());
    assert!(meta_of(&db).contains(&("root_id".into(), a.clone())));
    drop(db);
    assert_eq!(
        w.json(&["cache", "repair", "--json"])["databases_recreated"],
        0
    );
}

#[test]
fn repair_initialises_an_uninitialised_cache_database() {
    let w = World::new();
    w.demo("one");
    w.demo("two");
    let (empty, no_tables) = (w.root_of("one"), w.root_of("two"));
    let clear = |id: &str| {
        let dir = w.home.join("cache/roots").join(id);
        for name in ["cache.sqlite", "cache.sqlite-wal", "cache.sqlite-shm"] {
            let _ = fs::remove_file(dir.join(name));
        }
        dir.join("cache.sqlite")
    };
    fs::write(clear(&empty), b"").unwrap();
    Connection::open(clear(&no_tables))
        .unwrap()
        .pragma_update(None, "user_version", 1)
        .unwrap();

    // Neither database was ever initialised: stats and prune see no entries instead of failing.
    let stats = w.json(&["cache", "stats", "--json"]);
    assert_eq!(
        (&stats["entries"], stats["roots"].as_array().unwrap().len()),
        (&0.into(), 2)
    );
    let pruned = w.json(&["cache", "prune", "--yes", "--json"]);
    assert_eq!(pruned["entry_count"], 0);

    let report = w.json(&["cache", "repair", "--json"]);
    assert_eq!(report["corrupt"], 0, "{report}");
    assert_eq!(
        report["databases_recreated"], 1,
        "only the one missing its tables is replaced: {report}"
    );
    for id in [&empty, &no_tables] {
        let db = w.cache_db(id);
        for table in ["meta", "entries", "quarantine"] {
            let n: i64 = db
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name = ?1",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "{id} {table}");
        }
        assert!(meta_of(&db).contains(&("root_id".into(), id.clone())));
    }
    let again = w.json(&["cache", "repair", "--json"]);
    assert_eq!(
        (&again["databases_recreated"], &again["corrupt"]),
        (&0.into(), &0.into())
    );
    assert_eq!(
        w.json(&["cache", "stats", "--json"])["roots"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn cache_busy_store_exit_two() {
    let w = World::new();
    w.demo("one");
    let a = w.root_of("one");
    // An exclusive-locking connection blocks even readers of a WAL database.
    let holder = w.cache_db(&a);
    holder
        .pragma_update(None, "locking_mode", "EXCLUSIVE")
        .unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    holder
        .execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('held', '1')",
            [],
        )
        .unwrap();

    let started = Instant::now();
    let commands: [&[&str]; 3] = [
        &["cache", "stats", "--json"],
        &["cache", "prune", "--yes", "--json"],
        &["cache", "repair", "--json"],
    ];
    let outs: Vec<Output> = std::thread::scope(|s| {
        let jobs: Vec<_> = commands
            .iter()
            .map(|args| s.spawn(|| w.run(args)))
            .collect();
        jobs.into_iter().map(|j| j.join().unwrap()).collect()
    });
    assert!(
        started.elapsed() >= Duration::from_secs(4),
        "waited for the busy timeout"
    );
    for (args, out) in commands.iter().zip(&outs) {
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        let error = error_of(out);
        assert_eq!(error["code"], "store_busy", "{args:?}");
        assert_eq!(error["exit_code"], 2);
        assert_eq!(error["retryable"], true);
        let remedy = error["remedy"].as_str().unwrap();
        assert!(remedy.contains("retry"), "{error}");
        assert!(
            remedy.contains("blindhunk cache"),
            "the remedy names the command: {error}"
        );
    }
    drop(holder);
}

#[test]
fn cache_commands_accept_root_filter() {
    let w = World::new();
    w.demo("a/proj");
    w.demo("one");
    w.demo("one-x");
    w.demo("two");
    let (one, two) = (w.root_of("one"), w.root_of("two"));
    let t = now() - 3 * 86_400;
    w.seed(&one, &[("k-one", t, 10)]);
    w.seed(&two, &[("k-two", t, 10)]);

    for selector in [one.as_str(), "one"] {
        let stats = w.json(&["cache", "stats", "--root", selector, "--json"]);
        let roots = stats["roots"].as_array().unwrap();
        assert_eq!(roots.len(), 1, "{selector}");
        assert_eq!(roots[0]["root_id"], one.as_str());
    }
    let preview = w.json(&[
        "cache",
        "prune",
        "--root",
        "one",
        "--retain-days",
        "1",
        "--json",
    ]);
    assert_eq!(
        pairs(&preview, "key", "root_id"),
        [("k-one".to_owned(), one.clone())]
    );
    let applied = w.json(&[
        "cache",
        "prune",
        "--root",
        &one,
        "--retain-days",
        "1",
        "--yes",
        "--format",
        "json",
        "--no-color",
    ]);
    assert_eq!(
        pairs(&applied, "key", "root_id"),
        [("k-one".to_owned(), one.clone())]
    );
    assert!(entry_keys(&w.cache_db(&one)).is_empty());
    assert_eq!(
        entry_keys(&w.cache_db(&two)),
        ["k-two"],
        "other roots stay untouched"
    );
    w.cache_db(&two)
        .execute("UPDATE entries SET payload = x'00' WHERE key = 'k-two'", [])
        .unwrap();
    let repaired = w.json(&["cache", "repair", "--root", "one", "--json"]);
    assert_eq!(repaired["corrupt"], 0, "repair --root skips the other root");
    assert_eq!(entry_keys(&w.cache_db(&two)), ["k-two"]);
    assert_eq!(
        w.json(&["cache", "repair", "--root", &two, "--json"])["corrupt"],
        1
    );

    // Two roots named `proj` make the alias ambiguous.
    w.demo("b/proj");
    for sub in ["stats", "prune", "repair"] {
        let out = w.run(&["cache", sub, "--root", "proj", "--json"]);
        assert_eq!(out.status.code(), Some(3), "{sub}: {out:?}");
        let error = error_of(&out);
        assert_eq!(error["code"], "ambiguous_root", "{sub}");
        assert_eq!(error["retryable"], false);
        assert_eq!(error["details"]["root_ids"].as_array().unwrap().len(), 2);
        assert!(error["remedy"].as_str().unwrap().contains("root ID"));
    }
    let out = w.run(&["cache", "stats", "--root", "no-such-root", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(error_of(&out)["code"], "invalid_argument");
    let out = w.run(&["cache", "stats", "--json", "--format", "text"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(error_of(&out)["code"], "conflicting_arguments");
    assert!(
        error_of(&out)["remedy"]
            .as_str()
            .unwrap()
            .contains("blindhunk cache"),
        "clap errors name the cache command"
    );
}

#[test]
fn text_errors_print_the_candidate_ids() {
    let w = World::new();
    w.demo("a/proj");
    w.demo("b\u{1b}/proj");
    let ids = w.root_ids();
    for command in [["cache", "stats"], ["data", "purge"]] {
        let out = w.run(&[command[0], command[1], "--root", "proj"]);
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        let text = String::from_utf8(out.stderr).unwrap();
        assert!(text.starts_with("error: "), "{text}");
        assert!(text.contains("\ndetails.root_ids:\n  BH-ROOT-"), "{text}");
        for id in &ids {
            assert!(text.contains(&format!("\n  {id} /")), "{id}: {text}");
        }
        assert!(text.contains("b\\u{1b}/proj\n"), "{text}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(text.contains("\nremedy: "), "{text}");
    }

    let repo = GitRepo::new();
    repo.write("f", "x\n");
    repo.commit_all("base");
    let snapshot = |args: &[&str]| {
        Command::new(BIN)
            .arg("snapshot")
            .args(args)
            .current_dir(&repo.dir)
            .env("BLINDHUNK_HOME", &w.home)
            .output()
            .unwrap()
    };
    let unknown = ["--task-start", "BH-TASK-nope"];
    let none = String::from_utf8(snapshot(&unknown).stderr).unwrap();
    assert!(none.contains("\ndetails.task_start_ids: none\n"), "{none}");
    assert!(
        none.contains("`blindhunk snapshot --capture-task-start`"),
        "{none}"
    );
    let captured = snapshot(&["--capture-task-start", "--json"]);
    let captured: Value = serde_json::from_slice(&captured.stdout).unwrap();
    let id = captured["selection"]["task_start_id"].as_str().unwrap();
    let text = String::from_utf8(snapshot(&unknown).stderr).unwrap();
    assert!(
        text.contains(&format!("\ndetails.task_start_ids:\n  {id}\n")),
        "{text}"
    );
}

#[test]
fn cache_help_lists_exit_and_error_codes() {
    let w = World::new();
    let out = w.run(&["cache", "--help"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let help = String::from_utf8(out.stdout).unwrap();
    for needle in [
        "stats",
        "prune",
        "repair",
        "Exit codes:",
        "store_busy (exit 2)",
        "ambiguous_root (exit 3)",
        "store_error (exit 3)",
        "invalid_argument (exit 3)",
        "conflicting_arguments (exit 3)",
        "unknown_argument (exit 3)",
        "io_error (exit 3)",
    ] {
        assert!(help.contains(needle), "{needle}: {help}");
    }
    for sub in ["stats", "prune", "repair"] {
        let out = w.run(&["cache", sub, "--help"]);
        let help = String::from_utf8(out.stdout).unwrap();
        for flag in ["--root", "--format", "--json", "--no-color"] {
            assert!(help.contains(flag), "{sub} {flag}: {help}");
        }
    }
    let prune = String::from_utf8(w.run(&["cache", "prune", "--help"]).stdout).unwrap();
    for flag in ["--retain-days", "--max-bytes", "--yes"] {
        assert!(prune.contains(flag), "{flag}: {prune}");
    }
    assert!(!w.home.exists());
}

#[test]
fn demo_history_write_failure_is_store_busy_not_a_warning() {
    let w = World::new();
    let copy = w.demo("one");
    let root = w.root_of("one");
    let holder = w.history_db(&root);
    holder
        .pragma_update(None, "locking_mode", "EXCLUSIVE")
        .unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    holder
        .execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('held', '1')",
            [],
        )
        .unwrap();

    let out = Command::new(BIN)
        .args([
            "demo",
            "--runtime",
            "native",
            "--format",
            "json",
            "--fixture-dir",
        ])
        .arg(&copy)
        .env("BLINDHUNK_HOME", &w.home)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        out.stdout.is_empty(),
        "no report is printed for a run whose history was lost"
    );
    let error = error_of(&out);
    assert_eq!(error["code"], "store_busy");
    assert_eq!(error["retryable"], true);
    drop(holder);
    let runs: i64 = w
        .history_db(&root)
        .query_row("SELECT count(*) FROM runs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(runs, 1, "only the first run was recorded");
}

#[test]
fn demo_unusable_store_exits_three_store_error() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    let copy = w.demo("one");
    let home = w.tmp.path().join("locked-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o500)).unwrap();
    // Root ignores directory permissions; the store would open, so there is nothing to test.
    if fs::create_dir(home.join("probe")).is_ok() {
        use std::io::Write as _;
        std::io::stderr()
            .write_all(b"SKIPPED: root writes into a mode 500 directory\n")
            .unwrap();
        return;
    }
    let out = Command::new(BIN)
        .args([
            "demo",
            "--runtime",
            "native",
            "--format",
            "json",
            "--fixture-dir",
        ])
        .arg(&copy)
        .env("BLINDHUNK_HOME", &home)
        .output()
        .unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(out.stdout.is_empty(), "no report without a usable store");
    let error = error_of(&out);
    assert_eq!(error["code"], "store_error");
    assert_eq!(error["retryable"], false);
    let message = error["message"].as_str().unwrap();
    assert!(
        message.starts_with("run store could not be opened: "),
        "{error}"
    );
    assert!(message.contains(home.to_str().unwrap()), "{error}");
    assert!(
        error["remedy"]
            .as_str()
            .unwrap()
            .contains("fix the store path"),
        "{error}"
    );
}

/// Every regular file under `dir` with its bytes (symlinks are not followed).
fn tree_bytes(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut todo = vec![dir.to_owned()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let ty = e.file_type().unwrap();
            if ty.is_dir() {
                todo.push(e.path());
            } else if ty.is_file() {
                out.insert(e.path(), fs::read(e.path()).unwrap());
            }
        }
    }
    out
}

#[test]
fn unreadable_cache_directory_is_reported_and_blocks_changes() {
    let w = World::new();
    let real = w.tmp.path().join("real-cache");
    fs::create_dir_all(&real).unwrap();
    fs::create_dir_all(&w.home).unwrap();
    // `Store::open` follows a symlinked cache directory, so the cache lands behind the link.
    std::os::unix::fs::symlink(&real, w.home.join("cache")).unwrap();
    w.demo("app");
    assert!(real.join("roots").is_dir());
    let link = w.home.join("cache");
    let link_s = link.to_str().unwrap();
    let before = tree_bytes(&real);

    // stats and the prune preview say so instead of reporting an empty cache.
    for args in [
        &["cache", "stats", "--json"][..],
        &["cache", "prune", "--json"][..],
    ] {
        let v = w.json(args);
        assert_eq!(v["unmarked"][0]["path"], link_s, "{args:?}: {v}");
        assert!(
            v["unmarked"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("is a symlink")
        );
    }
    let text = String::from_utf8(w.run(&["cache", "stats"]).stdout).unwrap();
    assert!(
        text.contains("left untouched") && text.contains(link_s),
        "{text}"
    );

    // Anything that would change the cache, or select a root in it, is a store_error.
    for args in [
        &["cache", "prune", "--yes", "--json"][..],
        &["cache", "repair", "--json"][..],
        &["cache", "stats", "--root", "app", "--json"][..],
    ] {
        let out = w.run(args);
        assert_eq!(out.status.code(), Some(3), "{args:?}: {out:?}");
        let e = error_of(&out);
        assert_eq!(e["code"], "store_error", "{args:?}: {e}");
        assert!(e["message"].as_str().unwrap().contains(link_s), "{e}");
    }
    assert_eq!(
        tree_bytes(&real),
        before,
        "a refused command changed the cache"
    );
}

/// A root whose cache database cannot be examined, or is no regular file, may have any alias: none is
/// selected by one, and its ID is answered with the file that stops it.
#[test]
fn an_alias_is_not_selected_while_a_cache_database_cannot_be_examined() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    for (how, why) in [
        ("directory mode", "Permission denied"),
        ("symlink", "not a regular file"),
        ("directory", "not a regular file"),
    ] {
        let w = World::new();
        w.demo("a/app");
        w.demo("b/app");
        let ids = w.root_ids();
        let (first, broken) = (&ids[0], &ids[1]);
        w.seed(first, &[("old", 0, 10)]);
        let dir = w.home.join("cache/roots").join(broken);
        let db = dir.join("cache.sqlite");
        let aside = w.tmp.path().join("aside.sqlite");
        let mut behind = db.clone();
        if how != "directory mode" {
            fs::rename(&db, &aside).unwrap();
            behind = aside.clone();
            if how == "symlink" {
                symlink(&aside, &db).unwrap();
            } else {
                fs::create_dir(&db).unwrap();
            }
        }
        let kept = fs::read(&behind).unwrap();
        let mode = |m| fs::set_permissions(&dir, fs::Permissions::from_mode(m)).unwrap();
        if how == "directory mode" {
            mode(0o600);
            if fs::File::open(&db).is_ok() {
                std::io::Write::write_all(
                    &mut std::io::stderr(),
                    b"NOT-RUN: a directory of mode 600 is still searched (root?)\n",
                )
                .unwrap();
                mode(0o700);
                continue;
            }
        }
        let mut outs = Vec::new();
        for selector in ["app", broken] {
            for command in [&["prune", "--yes"][..], &["repair"], &["stats"], &["prune"]] {
                let args = [&["cache"], command, &["--root", selector, "--json"]].concat();
                outs.push((selector, w.run(&args), args.join(" ")));
            }
        }
        // The other root's ID works, and without a selector the broken one is passed over.
        let by_id = w.run(&["cache", "stats", "--root", first, "--json"]);
        let all = w.run(&["cache", "stats", "--json"]);
        mode(0o700);
        for (selector, out, args) in outs {
            assert_eq!(out.status.code(), Some(3), "{how} {args}: {out:?}");
            let e = error_of(&out);
            assert_eq!(e["code"], "store_error", "{how} {args}: {e}");
            let message = e["message"].as_str().unwrap();
            let mut needles = vec![db.to_str().unwrap(), why];
            if selector == "app" {
                needles.extend([broken.as_str(), "pass a root ID"]);
            }
            for needle in needles {
                assert!(
                    message.contains(needle),
                    "{how} {args}: {needle}: {message}"
                );
            }
        }
        for out in [by_id, all] {
            assert_eq!(out.status.code(), Some(0), "{how}: {out:?}");
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(v["roots"].as_array().unwrap().len(), 1, "{how}: {v}");
            assert_eq!(v["roots"][0]["root_id"], first.as_str(), "{how}: {v}");
        }
        assert_eq!(entry_keys(&w.cache_db(first)), ["old"], "{how}");
        assert_eq!(fs::read(&behind).unwrap(), kept, "{how}");
    }

    // A root that has no cache database is unknown here, and its alias stops no other.
    let w = World::new();
    w.demo("app");
    w.demo("solo");
    let solo = w.root_of("solo");
    fs::remove_file(w.home.join("cache/roots").join(&solo).join("cache.sqlite")).unwrap();
    let v = w.json(&["cache", "stats", "--root", "app", "--json"]);
    assert_eq!(v["roots"].as_array().unwrap().len(), 1, "{v}");
    for selector in ["solo", &solo] {
        let out = w.run(&["cache", "stats", "--root", selector, "--json"]);
        assert_eq!(
            error_of(&out)["code"],
            "invalid_argument",
            "{selector}: {out:?}"
        );
    }
}
