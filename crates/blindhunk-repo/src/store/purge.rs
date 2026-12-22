//! `data purge`: remove exactly one root, or the whole store, from marked store directories.
//!
//! Only known store files are deleted (`history.sqlite*`, `cache.sqlite*`, and for the whole store
//! the `key` and the marker), then emptied directories. Symlinks are never followed; a store
//! directory that is not ours (symlink, no valid marker) is never entered and makes `apply` fail.
//! Every database is write-locked before anything is unlinked.

use super::{
    Found, Location, MARKER, RootError, StoreError, StoreOptions, Unmarked, db_err, discover,
    marked, open_readonly, select,
};
use crate::cache::maintenance::RootRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::Serialize;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const EXPORT_HINT: &str = "purging is irreversible; `blindhunk data export --output <PATH>` archives the run history first";

#[derive(Clone, Copy, Debug)]
pub enum PurgeScope<'a> {
    /// A root ID or unique alias.
    Root(&'a str),
    All,
}

#[derive(Debug, Serialize)]
pub struct PurgeRoot {
    #[serde(flatten)]
    pub root: RootRef,
    pub runs: u64,
    pub task_starts: u64,
    pub cache_entries: u64,
    /// On-disk bytes of the files that would be removed.
    pub bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct PurgePlan {
    pub scope: &'static str,
    pub root_count: usize,
    pub roots: Vec<PurgeRoot>,
    /// Bytes of every file the purge removes, store-level files included.
    pub bytes: u64,
    /// Existing store directories left alone (symlink, missing or foreign marker); `apply` refuses
    /// while any exist.
    pub unmarked: Vec<Unmarked>,
    pub export_hint: &'static str,
    /// Root directories with the name prefix of their database files.
    #[serde(skip)]
    root_dirs: Vec<(PathBuf, &'static str)>,
    /// Key and markers, deleted after every root file.
    #[serde(skip)]
    store_files: Vec<PathBuf>,
    /// Emptied directories to remove, deepest first.
    #[serde(skip)]
    store_dirs: Vec<PathBuf>,
}

#[derive(Debug, Default, Serialize)]
pub struct Applied {
    pub files_removed: usize,
    pub dirs_removed: usize,
    /// Directories that could not be removed, each with the reason (usually unknown files inside).
    pub kept: Vec<String>,
    /// Planned roots whose directory is still present after the purge.
    pub remaining_roots: Vec<String>,
}

/// Regular files and symlinks (not directories) in `dir` whose name starts with `prefix`, with sizes.
fn known_files(dir: &Path, prefix: &str) -> Result<Vec<(PathBuf, u64)>, StoreError> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).map_err(|e| StoreError::io(dir, &e))? {
        let e = e.map_err(|e| StoreError::io(dir, &e))?;
        let named = e.file_name().to_string_lossy().starts_with(prefix);
        if named && e.file_type().is_ok_and(|t| !t.is_dir()) {
            let len = e.metadata().map_or(0, |m| m.len());
            out.push((e.path(), len));
        }
    }
    out.sort();
    Ok(out)
}

/// One `count(*)`; an unreadable or uninitialised database counts as 0, a busy one fails.
fn count(db: &Path, sql: &str) -> Result<u64, StoreError> {
    let tolerate = |e: StoreError| match e {
        busy @ StoreError::Busy(_) => Err(busy),
        StoreError::Store(_) => Ok(0),
    };
    let conn = match open_readonly(db) {
        Ok(Some(c)) => c,
        Ok(None) => return Ok(0),
        Err(e) => return tolerate(e),
    };
    match conn.query_row(sql, [], |r| r.get::<_, i64>(0)) {
        Ok(n) => Ok(u64::try_from(n).unwrap_or(0)),
        Err(e) => tolerate(e.into()),
    }
}

fn plan_root(
    f: Found,
    root_dirs: &mut Vec<(PathBuf, &'static str)>,
) -> Result<PurgeRoot, StoreError> {
    let mut bytes = 0;
    let (mut runs, mut task_starts, mut cache_entries) = (0, 0, 0);
    if let Some(dir) = &f.data {
        let history = dir.join("history.sqlite");
        runs = count(&history, "SELECT count(*) FROM runs")?;
        task_starts = count(&history, "SELECT count(*) FROM task_starts")?;
    }
    if let Some(dir) = &f.cache {
        cache_entries = count(&dir.join("cache.sqlite"), "SELECT count(*) FROM entries")?;
    }
    // Listed after the counts: opening a database read-only can add its `-shm`/`-wal`.
    for (dir, prefix) in [(&f.data, "history.sqlite"), (&f.cache, "cache.sqlite")] {
        if let Some(dir) = dir {
            bytes += known_files(dir, prefix)?
                .iter()
                .map(|(_, len)| len)
                .sum::<u64>();
            root_dirs.push((dir.clone(), prefix));
        }
    }
    Ok(PurgeRoot {
        root: f.root,
        runs,
        task_starts,
        cache_entries,
        bytes,
    })
}

/// What `scope` would remove. Deletes nothing and creates no store files, though a read-only SQLite
/// open may leave empty `-shm`/`-wal` side files next to a WAL database.
pub fn plan(location: &Location, scope: PurgeScope) -> Result<PurgePlan, RootError> {
    let found = discover(location)?;
    let blocked = found.require_marked().err();
    let selected = match scope {
        // An unreadable store directory explains a root that cannot be found.
        PurgeScope::Root(selector) => match (select(found.roots, selector), blocked) {
            (Err(RootError::NoRoot { .. }), Some(e)) => return Err(e.into()),
            (r, _) => r?,
        },
        PurgeScope::All => found.roots,
    };
    let mut root_dirs = Vec::new();
    let mut roots = Vec::with_capacity(selected.len());
    for f in selected {
        roots.push(plan_root(f, &mut root_dirs)?);
    }
    let mut bytes: u64 = roots.iter().map(|r| r.bytes).sum();
    let (mut store_files, mut store_dirs) = (Vec::new(), Vec::new());
    if matches!(scope, PurgeScope::All) {
        // The key and the markers go last, so an interrupted purge still leaves a marked store.
        let bases: Vec<&PathBuf> = [&location.data, &location.cache]
            .into_iter()
            .filter(|b| marked(b))
            .collect();
        if marked(&location.data) {
            store_files.push(location.data.join("key"));
        }
        // The cache stays a store while prepared dependencies live in it.
        let deps = std::fs::symlink_metadata(location.cache.join("deps")).is_ok_and(|m| m.is_dir());
        store_files.extend(
            bases
                .iter()
                .filter(|b| !(deps && b.as_path() == location.cache))
                .map(|b| b.join(MARKER)),
        );
        store_dirs.extend(bases.iter().map(|b| b.join("roots")));
        store_dirs.extend(bases.iter().map(|b| (*b).clone()));
        // Left by an earlier purge that was interrupted after deleting every file.
        store_dirs.extend(found.leftovers);
        store_files.retain(|p| {
            std::fs::symlink_metadata(p).is_ok_and(|m| {
                bytes += m.len();
                !m.is_dir()
            })
        });
    }
    Ok(PurgePlan {
        scope: if matches!(scope, PurgeScope::All) {
            "all"
        } else {
            "root"
        },
        root_count: roots.len(),
        roots,
        bytes,
        unmarked: found.unmarked,
        export_hint: EXPORT_HINT,
        root_dirs,
        store_files,
        store_dirs,
    })
}

/// Opens `db` read-write and takes `BEGIN EXCLUSIVE`, so no other blindhunk process writes while the
/// files go. Busy fails with `store_busy`; a database that is not a database (corrupt) is purged
/// unlocked; any other failure (permissions, I/O) is a `store_error` and nothing is deleted.
fn lock(db: &Path) -> Result<Option<Connection>, StoreError> {
    if !std::fs::symlink_metadata(db).is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }
    let open = || -> rusqlite::Result<Connection> {
        let conn = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(StoreOptions::default().busy_timeout)?;
        conn.execute_batch("BEGIN EXCLUSIVE")?;
        Ok(conn)
    };
    match open() {
        Ok(conn) => Ok(Some(conn)),
        // Too damaged to lock: purge it unlocked so a corrupt store can still be removed.
        Err(e)
            if matches!(
                e.sqlite_error_code(),
                Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(db_err(db, e)),
    }
}

/// Deletes the planned files, then every planned directory that is now empty, and reports what is
/// left. Refuses, deleting nothing, when a store directory is a symlink or lacks a valid marker.
/// Files go first and the markers last, directories after, so an interruption leaves either a
/// marked store (a rerun finishes the job) or only empty `roots/<id>` directories, which discovery
/// reports as leftovers and a rerun of `--all` removes. The cache marker is not planned while
/// `<cache>/deps` is a directory, so what is left there is still a marked store. A root is `remaining` when its directory is
/// still there afterwards (a new database, or unknown files kept inside it).
pub fn apply(plan: &PurgePlan) -> Result<Applied, StoreError> {
    if !plan.unmarked.is_empty() {
        let list: Vec<String> = plan
            .unmarked
            .iter()
            .map(|u| format!("`{}` {}", u.path, u.reason))
            .collect();
        return Err(StoreError::Store(format!(
            "refusing to purge: {}; nothing was deleted",
            list.join("; ")
        )));
    }
    let mut locks = Vec::new();
    for (dir, prefix) in &plan.root_dirs {
        locks.extend(lock(&dir.join(prefix))?);
    }
    let mut files = Vec::new();
    for (dir, prefix) in &plan.root_dirs {
        files.extend(known_files(dir, prefix)?.into_iter().map(|(p, _)| p));
    }
    files.extend(plan.store_files.iter().cloned());
    let mut done = Applied::default();
    for file in &files {
        match std::fs::remove_file(file) {
            Ok(()) => done.files_removed += 1,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::io(file, &e)),
        }
    }
    drop(locks);
    let dirs = plan
        .root_dirs
        .iter()
        .map(|(d, _)| d)
        .chain(plan.store_dirs.iter());
    for dir in dirs {
        // Non-recursive: a directory that still holds unknown files is kept and reported.
        match std::fs::remove_dir(dir) {
            Ok(()) => done.dirs_removed += 1,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => done.kept.push(format!("{}: {e}", dir.display())),
        }
    }
    // Still there: a root directory that could not be removed (unknown files) or was recreated.
    let mut remaining: Vec<String> = plan
        .root_dirs
        .iter()
        .filter(|(dir, _)| std::fs::symlink_metadata(dir).is_ok())
        .filter_map(|(dir, _)| dir.file_name()?.to_str().map(str::to_owned))
        .collect();
    remaining.sort();
    remaining.dedup();
    done.remaining_roots = remaining;
    Ok(done)
}
