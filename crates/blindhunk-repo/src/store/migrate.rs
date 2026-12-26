use super::{StoreError, db_err};
use rusqlite::config::DbConfig;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior};
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Migration {
    pub version: u32,
    pub statements: &'static [&'static str],
}

pub static MIGRATIONS: [Migration; 2] = [
    Migration {
        version: 1,
        statements: &[
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            "CREATE TABLE runs (run_id TEXT PRIMARY KEY, worktree_id TEXT NOT NULL, session TEXT NOT NULL, \
             command TEXT NOT NULL, started_at TEXT NOT NULL, manifest TEXT NOT NULL)",
            "CREATE TABLE task_starts (task_start_id TEXT PRIMARY KEY, worktree_id TEXT NOT NULL, \
             captured_at TEXT NOT NULL, classification_version TEXT NOT NULL, entries TEXT NOT NULL)",
        ],
    },
    Migration {
        version: 2,
        statements: &[
            "CREATE TABLE observations (observation_id TEXT PRIMARY KEY, run_id TEXT NOT NULL, \
             worktree_id TEXT NOT NULL, tier TEXT NOT NULL, caller_path TEXT NOT NULL, \
             caller_symbol TEXT NOT NULL, caller_digest TEXT NOT NULL, callee_path TEXT NOT NULL, \
             callee_symbol TEXT NOT NULL, callee_digest TEXT NOT NULL, recorded_at TEXT NOT NULL)",
            "CREATE TRIGGER observations_no_update BEFORE UPDATE ON observations \
             BEGIN SELECT RAISE(ABORT, 'immutable'); END",
            "CREATE TRIGGER observations_no_delete BEFORE DELETE ON observations \
             BEGIN SELECT RAISE(ABORT, 'immutable'); END",
            // A `REPLACE` removes the row it replaces without firing a delete trigger.
            "CREATE TRIGGER observations_no_replace BEFORE INSERT ON observations \
             WHEN EXISTS (SELECT 1 FROM observations \
             WHERE observation_id = NEW.observation_id OR rowid = NEW.rowid) \
             BEGIN SELECT RAISE(ABORT, 'immutable'); END",
        ],
    },
];

/// How the refusal of a database from a newer blindhunk ends; `StoreError::reason` reads it.
pub(super) const NEWER_SCHEMA_END: &str = "); upgrade blindhunk";

/// The refusal of a database that a newer blindhunk stamped.
pub(super) fn newer_schema(path: &Path, found: u32, latest: u32) -> StoreError {
    StoreError::Store(format!(
        "{} has schema v{found}, newer than this blindhunk (v{latest}{NEWER_SCHEMA_END}",
        path.display()
    ))
}

pub static CACHE_MIGRATIONS: [Migration; 1] = [Migration {
    version: 1,
    statements: &[
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
        "CREATE TABLE entries (key TEXT PRIMARY KEY, component TEXT NOT NULL, worktree_id TEXT NOT NULL, \
         created_at INTEGER NOT NULL, used_at INTEGER NOT NULL, bytes INTEGER NOT NULL, payload BLOB NOT NULL, \
         checksum TEXT NOT NULL, source_run_id TEXT)",
        "CREATE TABLE quarantine (key TEXT NOT NULL, component TEXT NOT NULL, reason TEXT NOT NULL, \
         quarantined_at INTEGER NOT NULL, payload BLOB)",
    ],
}];

/// Applies every step above the stored `user_version` and bumps it in one `BEGIN IMMEDIATE` transaction;
/// any error rolls the whole transaction back. Returns the resulting version.
pub fn migrate_with(conn: &mut Connection, migrations: &[Migration]) -> rusqlite::Result<u32> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current: u32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let mut version = current;
    for m in migrations.iter().filter(|m| m.version > current) {
        for sql in m.statements {
            tx.execute_batch(sql)?;
        }
        tx.pragma_update(None, "user_version", m.version)?;
        version = m.version;
    }
    tx.commit()?;
    Ok(version)
}

/// Creates `path` with mode 0600 before SQLite sees it; an existing file is tightened to 0600.
fn precreate(path: &Path) -> Result<(), StoreError> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => super::tighten(path),
        Err(e) => Err(StoreError::io(path, &e)),
    }
}

fn sibling(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    db.with_file_name(name)
}

/// `VACUUM INTO` a private temp file, then rename to `<db>.bak-v<from>`. Returns `None` (and
/// discards the copy) when a concurrent opener already migrated, so a v<from> backup is never overwritten.
fn backup(conn: &Connection, db: &Path, from: u32) -> Result<Option<PathBuf>, StoreError> {
    let dest = sibling(db, &format!(".bak-v{from}"));
    let tmp = sibling(db, &format!(".bak-v{from}.tmp-{}", super::random_hex()?));
    let result = precreate(&tmp)
        .and_then(|()| {
            // The bytes of the path as they are: a lossy text of them names another file.
            let into = ValueRef::Text(tmp.as_os_str().as_bytes());
            conn.execute("VACUUM INTO ?1", [into])
                .map(drop)
                .map_err(StoreError::from)
        })
        .and_then(|()| {
            let copied: u32 = Connection::open_with_flags(&tmp, OpenFlags::SQLITE_OPEN_READ_ONLY)?
                .pragma_query_value(None, "user_version", |r| r.get(0))?;
            if copied != from {
                return Ok(None);
            }
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .and_then(|()| std::fs::rename(&tmp, &dest))
                .map_err(|e| StoreError::io(&dest, &e))?;
            Ok(Some(dest))
        });
    if !matches!(result, Ok(Some(_))) {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(|e| match e {
        StoreError::Busy(m) => StoreError::Busy(m),
        e => StoreError::Store(format!(
            "cannot back up {} before migrating: {e}",
            db.display()
        )),
    })
}

/// The backup to name in a failed-migration error: ours, or one a concurrent opener left for `from`.
fn known_backup(db: &Path, from: u32, own: Option<PathBuf>) -> Option<PathBuf> {
    own.or_else(|| {
        let existing = sibling(db, &format!(".bak-v{from}"));
        (from > 0 && existing.exists()).then_some(existing)
    })
}

/// Runs `step` again while it fails busy, sleeping briefly, until `deadline`, and resets the
/// connection's busy timeout to what is left before each try. SQLite returns `SQLITE_BUSY` at once,
/// without calling the busy handler, for some lock upgrades (the first journal-mode switch of a new
/// database among them), so `busy_timeout` alone is not enough.
fn retry_busy<T>(
    conn: &Connection,
    deadline: Instant,
    mut step: impl FnMut() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    loop {
        conn.busy_timeout(deadline.saturating_duration_since(Instant::now()))?;
        match step() {
            Err(e)
                if matches!(
                    e.sqlite_error_code(),
                    Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            r => return r,
        }
    }
}

/// Opens (creating owner-only) a WAL database and brings it to the latest of `migrations`:
/// open, back up when upgrading, migrate in one transaction, map errors.
pub fn open_db(
    path: &Path,
    migrations: &[Migration],
    busy_timeout: Duration,
) -> Result<Connection, StoreError> {
    let latest = migrations.last().map_or(0, |m| m.version);
    precreate(path)?;
    // SQLite keeps the log of a linked database beside its target.
    let target = path.canonicalize().map_err(|e| StoreError::io(path, &e))?;
    let log = sibling(&target, "-wal");
    let had_log = log.symlink_metadata().is_ok();
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // One deadline covers the retried steps, so they wait about one busy timeout, not three.
    let deadline = Instant::now() + busy_timeout;
    let supported = |conn: &Connection| -> Result<u32, StoreError> {
        let found: u32 = retry_busy(conn, deadline, || {
            conn.pragma_query_value(None, "user_version", |r| r.get(0))
        })
        .map_err(|e| db_err(path, e))?;
        if found <= latest {
            return Ok(found);
        }
        // Closing must not move a log into the database, and must keep one that was there; without
        // either, it takes away the empty one that this open made.
        if had_log || log.metadata().is_ok_and(|m| m.len() > 0) {
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        }
        Err(newer_schema(path, found, latest))
    };
    // Asked before the switch to WAL, which would rewrite a newer database, and again after it.
    supported(&conn)?;
    retry_busy(&conn, deadline, || {
        conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0))
    })
    .map_err(|e| db_err(path, e))?;
    let from = supported(&conn)?;
    // Back to the full timeout for the migration and for whoever uses the connection next.
    conn.busy_timeout(busy_timeout)?;
    let own = if from > 0 && from < latest {
        backup(&conn, path, from)?
    } else {
        None
    };
    if from == latest {
        return Ok(conn);
    }
    let to = migrate_with(&mut conn, migrations).map_err(|e| match StoreError::from(e) {
        StoreError::Store(m) => StoreError::Store(match known_backup(path, from, own) {
            Some(b) => format!(
                "migration of {} to v{latest} failed and was rolled back: {m}; the pre-migration backup is {}",
                path.display(),
                b.display()
            ),
            None => format!("initializing {} failed and was rolled back: {m}", path.display()),
        }),
        busy => busy,
    })?;
    // A newer build stamped it between the last look and the lock: nothing was applied.
    if to > latest {
        supported(&conn)?;
    }
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_version(p: &Path) -> u32 {
        Connection::open(p)
            .unwrap()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap()
    }

    /// Fresh-database races: every opener waits for the others instead of failing busy.
    #[test]
    fn concurrent_first_opens_all_succeed() {
        for round in 0..30 {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("h.sqlite");
            let gate = std::sync::Barrier::new(6);
            let results: Vec<Result<u32, String>> = std::thread::scope(|s| {
                let jobs: Vec<_> = (0..6)
                    .map(|_| {
                        s.spawn(|| {
                            gate.wait();
                            open_db(&db, &MIGRATIONS, Duration::from_secs(5))
                                .map(|c| {
                                    c.pragma_query_value(None, "user_version", |r| r.get(0))
                                        .unwrap()
                                })
                                .map_err(|e| e.to_string())
                        })
                    })
                    .collect();
                jobs.into_iter().map(|j| j.join().unwrap()).collect()
            });
            let latest = MIGRATIONS.last().unwrap().version;
            assert!(
                results.iter().all(|r| *r == Ok(latest)),
                "round {round}: {results:?}"
            );
        }
    }

    #[test]
    fn failed_migration_names_a_backup_another_opener_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("h.sqlite");
        assert_eq!(known_backup(&db, 1, None), None);
        std::fs::write(dir.path().join("h.sqlite.bak-v1"), b"").unwrap();
        let named = dir.path().join("h.sqlite.bak-v1");
        assert_eq!(known_backup(&db, 1, None), Some(named.clone()));
        assert_eq!(known_backup(&db, 0, None), None);
        let own = dir.path().join("own");
        assert_eq!(known_backup(&db, 1, Some(own.clone())), Some(own));
    }

    #[test]
    fn stale_backup_never_overwrites_a_v1_backup_with_v2_data() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("h.sqlite");
        let conn = open_db(&db, &MIGRATIONS, Duration::from_secs(1)).unwrap();
        let dest = dir.path().join("h.sqlite.bak-v1");
        std::fs::write(&dest, b"").unwrap();
        // Another opener already migrated: this caller's `from = 1` is stale (db is v1 in header terms).
        conn.pragma_update(None, "user_version", 2).unwrap();
        let bak = backup(&conn, &db, 1).unwrap();
        assert_eq!(bak, None);
        assert_eq!(std::fs::read(&dest).unwrap(), b"");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        conn.pragma_update(None, "user_version", 1).unwrap();
        let bak = backup(&conn, &db, 1).unwrap().unwrap();
        assert_eq!(user_version(&bak), 1);
    }

    #[test]
    fn a_version_stamped_while_waiting_for_the_lock_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("h.sqlite");
        let wait = Duration::from_secs(20);
        drop(open_db(&db, &MIGRATIONS[..1], wait).unwrap());
        let newer = Connection::open(&db).unwrap();
        newer.execute_batch("BEGIN IMMEDIATE").unwrap();
        std::thread::scope(|s| {
            let open = s.spawn(|| open_db(&db, &MIGRATIONS, wait).map(drop));
            // The backup is made after the last look at the version and before the lock.
            let end = Instant::now() + wait;
            while !dir.path().join("h.sqlite.bak-v1").exists() {
                assert!(Instant::now() < end && !open.is_finished());
                std::thread::sleep(Duration::from_millis(5));
            }
            newer
                .execute_batch("PRAGMA user_version = 3; COMMIT")
                .unwrap();
            let err = open.join().unwrap().unwrap_err();
            assert_eq!(err.reason(), Some("schema_newer"), "{err}");
        });
        assert_eq!(user_version(&db), 3);
    }

    #[test]
    fn a_damaged_database_is_named_in_the_error() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("history.sqlite");
        std::fs::write(&db, [b'x'; 4096]).unwrap();
        let error = open_db(&db, &[], Duration::from_secs(1)).unwrap_err();
        assert!(error.to_string().contains("history.sqlite"), "{error}");
    }
}
