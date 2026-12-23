//! `cache stats|prune|repair`: inspect, evict and repair the per-root cache databases.
//!
//! Only `cache.sqlite` files are opened, never `history.sqlite`; nothing is created on a store
//! that does not exist yet. Timestamps are INTEGER unix seconds.

use super::{Row, now};
use crate::store::migrate::{CACHE_MIGRATIONS, open_db};
use crate::store::{
    Location, RootError, StoreError, StoreOptions, Unmarked, db_err, discover_in, select,
};
use rusqlite::types::Value;
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior, params};
use serde::Serialize;
use std::path::{Path, PathBuf};

const DEFAULT_RETAIN_DAYS: u64 = 30;
const EXPORT_HINT: &str = "run history is never pruned; `blindhunk data export --output <PATH>` archives it before any other cleanup";

/// A root as recorded in its store `meta`; alias and path are `None` when unreadable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RootRef {
    pub root_id: String,
    pub root_alias: Option<String>,
    pub root_path: Option<String>,
}

struct Scanned {
    root: RootRef,
    db: PathBuf,
    conn: Connection,
}

fn io(path: &Path, e: &std::io::Error) -> StoreError {
    StoreError::io(path, e)
}

fn timeout() -> std::time::Duration {
    StoreOptions::default().busy_timeout
}

fn open(db: &Path, flags: OpenFlags) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(db, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| unreadable(db, e))?;
    conn.busy_timeout(timeout())
        .map_err(|e| unreadable(db, e))?;
    Ok(conn)
}

/// An empty file, or a database missing its tables: nothing was ever initialised there.
fn uninitialised(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(_, Some(m)) if m.starts_with("no such table"))
}

fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}

/// The three tables a cache database needs.
fn has_schema(conn: &Connection) -> rusqlite::Result<bool> {
    for table in ["meta", "entries", "quarantine"] {
        if !has_table(conn, table)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// True for failures that mean the database file itself is damaged.
fn damaged(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

/// The `roots/<id>/cache.sqlite` of the roots `selector` names (all when `None`), opened read-only,
/// in ID order. Built on `store::discover_in`: marked cache directory, no symlinks, valid root IDs;
/// history is never read. A missing or unmarked directory yields no roots and creates nothing.
/// Without a selector a `cache.sqlite` that cannot be examined or is no regular file is passed over;
/// with one its root is compared too, as a root whose alias cannot be read (DEC-041).
fn scan(
    location: &Location,
    selector: Option<&str>,
    strict: bool,
) -> Result<(Vec<Scanned>, Vec<Unmarked>), RootError> {
    let discovered = discover_in(location, false, true)?;
    // A cache directory that is a symlink or lacks the marker is reported; a command that would
    // change the cache refuses instead of silently doing nothing.
    if strict {
        discovered.require_marked()?;
    }
    let blocked = discovered.require_marked().err();
    let unmarked = discovered.unmarked;
    let mut found = discovered.roots;
    found.retain(|f| {
        f.cache.as_ref().is_some_and(
            |d| match std::fs::symlink_metadata(d.join("cache.sqlite")) {
                Ok(m) => m.is_file() || selector.is_some(),
                Err(e) => e.kind() != std::io::ErrorKind::NotFound && selector.is_some(),
            },
        )
    });
    if let Some(selector) = selector {
        found = match (select(found, selector), blocked) {
            (Err(RootError::NoRoot { .. }), Some(e)) => return Err(e.into()),
            (r, _) => r?,
        };
        // A root named by its ID may have a database that must not be opened.
        for dir in found.iter().filter_map(|f| f.cache.as_ref()) {
            let db = dir.join("cache.sqlite");
            match std::fs::symlink_metadata(&db) {
                Ok(m) if m.is_file() => {}
                Ok(_) => {
                    let why = format!("{}: not a regular file", db.display());
                    return Err(StoreError::Store(why).into());
                }
                Err(e) => return Err(StoreError::io(&db, &e).into()),
            }
        }
    }
    let mut roots = Vec::with_capacity(found.len());
    for f in found {
        let Some(dir) = f.cache else { continue };
        let db = dir.join("cache.sqlite");
        let conn = open(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        roots.push(Scanned {
            root: f.root,
            db,
            conn,
        });
    }
    Ok((roots, unmarked))
}

#[derive(Debug, Serialize)]
pub struct RootStats {
    #[serde(flatten)]
    pub root: RootRef,
    pub entries: i64,
    pub bytes: i64,
    pub oldest_used_at: Option<i64>,
    pub newest_used_at: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct Stats {
    pub data_dir: String,
    pub cache_dir: String,
    pub roots: Vec<RootStats>,
    pub entries: i64,
    pub bytes: i64,
    /// A cache directory that was left alone: a symlink, or without a valid marker.
    pub unmarked: Vec<Unmarked>,
}

pub fn stats(location: &Location, selector: Option<&str>) -> Result<Stats, RootError> {
    let mut report = Stats {
        data_dir: location.data.to_string_lossy().into_owned(),
        cache_dir: location.cache.to_string_lossy().into_owned(),
        roots: Vec::new(),
        entries: 0,
        bytes: 0,
        unmarked: Vec::new(),
    };
    let (scanned, unmarked) = scan(location, selector, false)?;
    report.unmarked = unmarked;
    for s in scanned {
        // A database never initialised holds no entries; `cache repair` creates its tables.
        let table = has_table(&s.conn, "entries").map_err(|e| unreadable(&s.db, e))?;
        let (entries, bytes, oldest, newest) = if table {
            s.conn
                .query_row(
                    "SELECT count(*), coalesce(sum(bytes), 0), min(used_at), max(used_at) FROM entries",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .map_err(|e| unreadable(&s.db, e))?
        } else {
            (0, 0, None, None)
        };
        report.entries += entries;
        report.bytes += bytes;
        report.roots.push(RootStats {
            root: s.root,
            entries,
            bytes,
            oldest_used_at: oldest,
            newest_used_at: newest,
        });
    }
    Ok(report)
}

/// Names the database in every error; a damaged or uninitialised one also names the repair command.
fn unreadable(db: &Path, e: rusqlite::Error) -> StoreError {
    if damaged(&e) || uninitialised(&e) {
        StoreError::Store(format!(
            "{} is damaged or was never initialised ({e}); run `blindhunk cache repair`",
            db.display()
        ))
    } else {
        db_err(db, e)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PrunePolicy {
    pub retain_days: u64,
    pub max_bytes: Option<u64>,
    pub yes: bool,
}

impl Default for PrunePolicy {
    fn default() -> Self {
        Self {
            retain_days: DEFAULT_RETAIN_DAYS,
            max_bytes: None,
            yes: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Candidate {
    pub root_id: String,
    pub key: String,
    pub component: String,
    pub bytes: i64,
    pub used_at: i64,
    /// The stored row, so a delete skips a row that changed since the scan.
    #[serde(skip)]
    rowid: i64,
    #[serde(skip)]
    key_raw: Value,
    #[serde(skip)]
    used_at_raw: Value,
}

#[derive(Debug, Serialize)]
pub struct PruneReport {
    pub applied: bool,
    pub retain_days: u64,
    pub max_bytes: Option<u64>,
    pub entries: Vec<Candidate>,
    pub entry_count: usize,
    /// Rows actually removed; fewer than `entry_count` when a row changed after the scan.
    pub deleted: usize,
    pub bytes: i64,
    pub roots: Vec<RootRef>,
    /// A cache directory that was left alone; with `--yes` it is a `store_error` instead.
    pub unmarked: Vec<Unmarked>,
    pub export_hint: &'static str,
    pub message: &'static str,
}

/// The entries one prune removes, oldest first by `(used_at, key, root_id)`: everything used before
/// `now - retain_days`, then the oldest of the rest until the remaining total is at most `max_bytes`.
fn choose(mut all: Vec<Candidate>, policy: &PrunePolicy, now: i64) -> Vec<Candidate> {
    all.sort_by(|a, b| (a.used_at, &a.key, &a.root_id).cmp(&(b.used_at, &b.key, &b.root_id)));
    let age = i64::try_from(policy.retain_days)
        .unwrap_or(i64::MAX)
        .saturating_mul(86_400);
    let cutoff = now.saturating_sub(age);
    let mut total: i128 = all
        .iter()
        .filter(|c| c.used_at >= cutoff)
        .map(|c| i128::from(c.bytes))
        .sum();
    all.into_iter()
        .filter(|c| {
            if c.used_at < cutoff {
                return true;
            }
            let over = policy.max_bytes.is_some_and(|m| total > i128::from(m));
            if over {
                total -= i128::from(c.bytes);
            }
            over
        })
        .collect()
}

pub fn prune(
    location: &Location,
    selector: Option<&str>,
    policy: &PrunePolicy,
) -> Result<PruneReport, RootError> {
    prune_at(location, selector, policy, now())
}

fn prune_at(
    location: &Location,
    selector: Option<&str>,
    policy: &PrunePolicy,
    now: i64,
) -> Result<PruneReport, RootError> {
    let (scanned, unmarked) = scan(location, selector, policy.yes)?;
    let mut all = Vec::new();
    for s in &scanned {
        if !has_table(&s.conn, "entries").map_err(|e| unreadable(&s.db, e))? {
            continue;
        }
        let mut stmt = s
            .conn
            .prepare("SELECT rowid, key, component, bytes, used_at FROM entries")
            .map_err(|e| unreadable(&s.db, e))?;
        let rows = stmt
            .query_map([], |r| {
                let (key, used_at): (Value, Value) = (r.get(1)?, r.get(4)?);
                Ok(Candidate {
                    root_id: s.root.root_id.clone(),
                    rowid: r.get(0)?,
                    key: text(key.clone()),
                    component: text(r.get(2)?),
                    // A row whose size or age cannot be read is evicted first.
                    bytes: r.get(3).unwrap_or(0),
                    used_at: if let Value::Integer(t) = used_at {
                        t
                    } else {
                        i64::MIN
                    },
                    key_raw: key,
                    used_at_raw: used_at,
                })
            })
            .map_err(|e| unreadable(&s.db, e))?;
        for row in rows {
            all.push(row.map_err(|e| unreadable(&s.db, e))?);
        }
    }
    let chosen = choose(all, policy, now);
    let affected: Vec<RootRef> = scanned
        .iter()
        .filter(|s| chosen.iter().any(|c| c.root_id == s.root.root_id))
        .map(|s| s.root.clone())
        .collect();
    let mut deleted = 0;
    if policy.yes {
        for s in scanned
            .iter()
            .filter(|s| affected.iter().any(|a| a.root_id == s.root.root_id))
        {
            let mut conn = open(&s.db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| unreadable(&s.db, e))?;
            for c in chosen.iter().filter(|c| c.root_id == s.root.root_id) {
                deleted += tx
                    .execute(
                        "DELETE FROM entries WHERE rowid = ?1 AND key IS ?2 AND used_at IS ?3",
                        params![c.rowid, c.key_raw, c.used_at_raw],
                    )
                    .map_err(|e| unreadable(&s.db, e))?;
            }
            tx.commit().map_err(|e| unreadable(&s.db, e))?;
        }
    }
    Ok(PruneReport {
        applied: policy.yes,
        retain_days: policy.retain_days,
        max_bytes: policy.max_bytes,
        entry_count: chosen.len(),
        deleted,
        bytes: chosen.iter().map(|c| c.bytes).sum(),
        entries: chosen,
        roots: affected,
        unmarked,
        export_hint: EXPORT_HINT,
        message: if policy.yes {
            "deleted"
        } else {
            "nothing deleted"
        },
    })
}

/// A column of any storage class as text (keys and components are TEXT in a healthy database).
fn text(v: Value) -> String {
    match v {
        Value::Text(s) => s,
        Value::Blob(b) => String::from_utf8_lossy(&b).into_owned(),
        Value::Integer(i) => i.to_string(),
        Value::Real(f) => f.to_string(),
        Value::Null => String::new(),
    }
}

#[derive(Debug, Serialize)]
pub struct RepairRoot {
    #[serde(flatten)]
    pub root: RootRef,
    pub corrupt: usize,
    /// Where an unreadable database was moved, when it had to be replaced.
    pub database_moved_to: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RepairReport {
    pub roots: Vec<RepairRoot>,
    /// Entries quarantined across all roots.
    pub corrupt: usize,
    pub databases_recreated: usize,
}

pub fn repair(location: &Location, selector: Option<&str>) -> Result<RepairReport, RootError> {
    let (scanned, _) = scan(location, selector, true)?;
    let mut report = RepairReport {
        roots: Vec::new(),
        corrupt: 0,
        databases_recreated: 0,
    };
    for Scanned { root, db, conn } in scanned {
        drop(conn);
        let mut moved = None;
        let mut conn = open(&db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let mut sound = integrity_ok(&db, &conn)?;
        if sound {
            // Creates the tables of a database that was never initialised (an empty file).
            drop(conn);
            conn = open_db(&db, &CACHE_MIGRATIONS, timeout())?;
            sound = has_schema(&conn).map_err(|e| unreadable(&db, e))?;
        }
        if !sound {
            drop(conn);
            let kept = move_aside(&db)?;
            moved = Some(kept.to_string_lossy().into_owned());
            conn = open_db(&db, &CACHE_MIGRATIONS, timeout())?;
            report.databases_recreated += 1;
        }
        // A recreated or newly initialised database is empty: it gets back what the scan could read.
        for (k, v) in [
            ("root_id", Some(root.root_id.as_str())),
            ("root_alias", root.root_alias.as_deref()),
            ("root_path", root.root_path.as_deref()),
        ] {
            if let Some(v) = v {
                let sql = "INSERT OR IGNORE INTO meta (key, value) VALUES (?1, ?2)";
                conn.execute(sql, [k, v]).map_err(|e| unreadable(&db, e))?;
            }
        }
        let corrupt = quarantine_corrupt(&mut conn).map_err(|e| unreadable(&db, e))?;
        conn.execute_batch("REINDEX")
            .map_err(|e| unreadable(&db, e))?;
        report.corrupt += corrupt;
        report.roots.push(RepairRoot {
            root,
            corrupt,
            database_moved_to: moved,
        });
    }
    Ok(report)
}

/// `PRAGMA integrity_check` says `ok`; damage reported as an error counts as not ok.
fn integrity_ok(db: &Path, conn: &Connection) -> Result<bool, RootError> {
    let rows = conn.prepare("PRAGMA integrity_check").and_then(|mut s| {
        s.query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()
    });
    match rows {
        Ok(rows) => Ok(rows == ["ok"]),
        Err(e) if damaged(&e) => Ok(false),
        Err(e) => Err(unreadable(db, e).into()),
    }
}

/// Renames the damaged database and its WAL/SHM files to `<name>.corrupt-<ts>[-wal|-shm]`, never
/// onto an existing name, so a stale WAL cannot be replayed into the replacement.
fn move_aside(db: &Path) -> Result<PathBuf, StoreError> {
    let stamp = now();
    let named = |n: u32, suffix: &str| {
        let mut name = db.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".corrupt-{stamp}"));
        if n > 0 {
            name.push(format!("-{n}"));
        }
        name.push(suffix);
        db.with_file_name(name)
    };
    let n = (0..).find(|n| !named(*n, "").exists()).unwrap_or_default();
    for suffix in ["", "-wal", "-shm"] {
        let from = if suffix.is_empty() {
            db.to_owned()
        } else {
            let mut name = db.file_name().unwrap_or_default().to_os_string();
            name.push(suffix);
            db.with_file_name(name)
        };
        match std::fs::rename(&from, named(n, suffix)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(&from, &e)),
            _ => {}
        }
    }
    Ok(named(n, ""))
}

/// Moves every entry that fails the lookup checks into `quarantine` (payload kept for inspection)
/// in one transaction; returns how many.
fn quarantine_corrupt(conn: &mut Connection) -> rusqlite::Result<usize> {
    let mut bad = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT rowid, key, component, payload, checksum, bytes, source_run_id, used_at FROM entries",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let row = Row {
                payload: r.get(3).ok(),
                checksum: r.get(4).ok(),
                bytes: r.get(5).ok(),
                source_run_id: r.get(6).ok(),
            };
            if let Some(reason) = row.fault() {
                let key: Value = r.get(1)?;
                bad.push((
                    r.get::<_, i64>(0)?,
                    key.clone(),
                    text(key),
                    text(r.get(2)?),
                    reason,
                    row.payload,
                    r.get::<_, Value>(7)?,
                ));
            }
        }
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut moved = 0;
    for (rowid, key_raw, key, component, reason, payload, used_at) in &bad {
        // A row used or replaced since the scan is not the one that was found corrupt.
        let gone = tx.execute(
            "DELETE FROM entries WHERE rowid = ?1 AND key IS ?2 AND used_at IS ?3",
            params![rowid, key_raw, used_at],
        )?;
        if gone == 1 {
            tx.execute(
                "INSERT INTO quarantine (key, component, reason, quarantined_at, payload) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![key, component, reason, now(), payload],
            )?;
            moved += 1;
        }
    }
    tx.commit()?;
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(root: &str, key: &str, used_at: i64, bytes: i64) -> Candidate {
        Candidate {
            root_id: root.into(),
            key: key.into(),
            component: "c".into(),
            bytes,
            used_at,
            rowid: 0,
            key_raw: Value::Null,
            used_at_raw: Value::Null,
        }
    }

    fn keys(chosen: &[Candidate]) -> Vec<(&str, &str)> {
        chosen
            .iter()
            .map(|c| (c.root_id.as_str(), c.key.as_str()))
            .collect()
    }

    #[test]
    fn move_aside_never_overwrites_an_earlier_copy() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cache.sqlite");
        let files = ["", "-wal", "-shm"];
        let beside = |s: &str| dir.path().join(format!("cache.sqlite{s}"));
        for suffix in files {
            std::fs::write(beside(suffix), format!("new{suffix}")).unwrap();
        }
        // Taken for this second and the next ones, however late the move reads the clock.
        let at = now();
        let earlier: Vec<PathBuf> = (at..at + 60)
            .flat_map(|t| files.map(|s| dir.path().join(format!("cache.sqlite.corrupt-{t}{s}"))))
            .collect();
        for path in &earlier {
            std::fs::write(path, "earlier").unwrap();
        }
        let kept = move_aside(&db).unwrap();
        let name = kept.to_str().unwrap();
        assert!(name.ends_with("-1"), "{kept:?}");
        for suffix in files {
            let moved = std::fs::read(format!("{name}{suffix}")).unwrap();
            assert_eq!(moved, format!("new{suffix}").into_bytes(), "{suffix}");
            assert!(!beside(suffix).exists(), "{suffix}");
        }
        assert!(
            earlier
                .iter()
                .all(|p| std::fs::read(p).unwrap() == b"earlier")
        );
    }

    #[test]
    fn choose_orders_by_age_then_key_then_root() {
        let all = vec![
            cand("r2", "b", 100, 10),
            cand("r1", "b", 100, 10),
            cand("r1", "a", 100, 10),
            cand("r1", "z", 50, 10),
            cand("r1", "z", 70, 10),
            cand("r2", "a", 70, 10),
        ];
        let policy = PrunePolicy {
            max_bytes: Some(0),
            ..PrunePolicy::default()
        };
        let chosen = choose(all, &policy, 1_000);
        assert_eq!(
            keys(&chosen),
            [
                ("r1", "z"),
                ("r2", "a"),
                ("r1", "z"),
                ("r1", "a"),
                ("r1", "b"),
                ("r2", "b")
            ]
        );
    }

    #[test]
    fn choose_stops_once_under_the_byte_budget_and_ages_out_first() {
        let day = 86_400;
        let now = 100 * day;
        let all = vec![
            cand("r", "old", now - 40 * day, 100),
            cand("r", "mid", now - day, 100),
            cand("r", "new", now - 1, 100),
        ];
        let age_only = choose(all.clone(), &PrunePolicy::default(), now);
        assert_eq!(keys(&age_only), [("r", "old")]);
        // The aged entry does not count toward the budget: 200 left, budget 150 evicts `mid`.
        let both = PrunePolicy {
            max_bytes: Some(150),
            ..PrunePolicy::default()
        };
        assert_eq!(
            keys(&choose(all.clone(), &both, now)),
            [("r", "old"), ("r", "mid")]
        );
        let roomy = PrunePolicy {
            max_bytes: Some(200),
            ..PrunePolicy::default()
        };
        assert_eq!(keys(&choose(all, &roomy, now)), [("r", "old")]);
    }

    #[test]
    fn choose_keeps_an_entry_used_exactly_at_the_cutoff() {
        let (day, now) = (86_400, 100 * 86_400);
        let all = vec![
            cand("r", "at-cutoff", now - day, 1),
            cand("r", "just-older", now - day - 1, 1),
        ];
        let policy = PrunePolicy {
            retain_days: 1,
            ..PrunePolicy::default()
        };
        assert_eq!(keys(&choose(all, &policy, now)), [("r", "just-older")]);
        let tight = PrunePolicy {
            max_bytes: Some(2),
            ..PrunePolicy::default()
        };
        let two = vec![cand("r", "a", now, 1), cand("r", "b", now, 1)];
        assert!(
            choose(two, &tight, now).is_empty(),
            "a total equal to the budget is kept"
        );
    }
}
