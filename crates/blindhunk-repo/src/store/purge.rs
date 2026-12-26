//! `data purge`: remove exactly one root, or the whole store, from marked store directories.
//!
//! Only known store files are deleted (`history.sqlite*`, `cache.sqlite*`, `setup.sqlite*`,
//! `install.lock`, and for the whole store those of `user/`, the `key` and the marker), then emptied
//! directories. A symlink found when planning or by the last check is not followed, and a store
//! directory that is not ours (symlink, no valid marker) is never entered and makes `apply` fail.
//! Files are unlinked by path, though: a planned directory swapped for a link after the last check
//! is followed (see `apply_with`). Every install lock and database is locked before anything is
//! unlinked (one too damaged to lock is only held open), a database that may not be written refuses
//! the purge, a pending install refuses the whole purge (DEC-032), and so does a scope, database or
//! lock file that arrived since it was planned, or a planned directory or locked file that is no
//! longer the same one (DEC-041).

use super::readonly::{DbState, ReadOnlyStore, is_store_name};
use super::setup::{DB, LOCK, SetupScope, SetupView, USER_DIR, lock_file};
use super::{
    Found, Location, MARKER, RootError, StoreError, StoreOptions, Unmarked, below_real_parent,
    db_err, discover, list_roots, marked, open_readonly, select_for_purge, valid_root_id,
};
use crate::cache::maintenance::RootRef;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::Serialize;
use std::ffi::{CString, OsStr};
use std::fs::{File, Metadata, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const DATA_FILES: &[&str] = &["history.sqlite", DB, LOCK];
const CACHE_FILES: &[&str] = &["cache.sqlite"];
const USER_FILES: &[&str] = &[DB, LOCK];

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

/// The `reason` of an emptied database with a log beside it: what the log holds cannot be read.
pub const LOG_BESIDE_EMPTIED: &str = "log_beside_emptied_database";

/// The `reason` of a setup database that is no regular file: what its log holds is out of sight.
pub const NOT_A_FILE: &str = "not_a_regular_file";

/// The `reason` of a log whose setup database is gone: the purge deletes it.
pub const LOG_WITHOUT_DATABASE: &str = "log_without_database";

/// A scope whose setup database holds a pending install, or could not be read to tell; also one
/// whose log is left without it.
#[derive(Debug, Serialize)]
pub struct PendingScope {
    /// `project` or `user`.
    pub scope: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_id: Option<String>,
    pub database: String,
    /// Why the database was not read; absent when it holds a pending transaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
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
    /// Selected scopes with a pending install; `apply` refuses while one has.
    pub pending: Vec<PendingScope>,
    /// A database or lock file of a selected scope may not be read and written; `apply` refuses.
    #[serde(skip)]
    pub denied: bool,
    pub export_hint: &'static str,
    /// Where `apply` looks again for what arrived since.
    #[serde(skip)]
    location: Location,
    /// Root directories with the name prefixes of their files.
    #[serde(skip)]
    root_dirs: Vec<(PathBuf, &'static [&'static str])>,
    /// `<data>/user`, only for the whole store.
    #[serde(skip)]
    user_dir: Option<PathBuf>,
    /// Key and markers, deleted after every root file.
    #[serde(skip)]
    store_files: Vec<PathBuf>,
    /// Emptied directories to remove, deepest first.
    #[serde(skip)]
    store_dirs: Vec<PathBuf>,
    /// Every directory `apply` deletes in or removes, with which directory it was.
    #[serde(skip)]
    dirs: Vec<(PathBuf, FileId)>,
}

#[derive(Debug, Default, Serialize)]
pub struct Applied {
    pub files_removed: usize,
    pub dirs_removed: usize,
    /// Directories that could not be removed, each with the reason (usually unknown files inside).
    pub kept: Vec<String>,
    /// Planned roots whose directory is still present after the purge.
    pub remaining_roots: Vec<String>,
    /// `<data>/user` when a purge of the whole store left it behind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_user: Option<String>,
}

/// What is at `path`, not following a symlink. Only an absent path is `None`: one that cannot be
/// examined is an error, never "nothing there".
fn lstat(path: &Path) -> Result<Option<Metadata>, StoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(StoreError::io(path, &e)),
    }
}

fn is_file(path: &Path) -> Result<bool, StoreError> {
    Ok(lstat(path)?.is_some_and(|m| m.is_file()))
}

fn is_dir(path: &Path) -> Result<bool, StoreError> {
    Ok(lstat(path)?.is_some_and(|m| m.is_dir()))
}

/// Regular files and symlinks (not directories) in `dir` that are the store file `known`, with sizes.
fn known_files(dir: &Path, known: &str) -> Result<Vec<(PathBuf, u64)>, StoreError> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).map_err(|e| StoreError::io(dir, &e))? {
        let e = e.map_err(|e| StoreError::io(dir, &e))?;
        let named = is_store_name(&e.file_name(), known);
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

/// Whether a setup database holds a transaction that is neither committed nor aborted. One without
/// the table holds none.
fn has_pending(conn: &Connection) -> rusqlite::Result<bool> {
    let count = |sql| conn.query_row(sql, [], |r| r.get::<_, i64>(0));
    Ok(
        count("SELECT count(*) FROM sqlite_schema WHERE name = 'transactions'")? != 0
            && count(
                "SELECT count(*) FROM transactions WHERE state NOT IN ('committed', 'aborted')",
            )? != 0,
    )
}

/// Whether this process may not read and write the file at `path`. Opens nothing: closing a
/// descriptor of a database would drop the locks this process holds on it.
fn denied(path: &Path) -> bool {
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `name` is NUL-terminated and lives through the call.
    let may = unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            name.as_ptr(),
            libc::R_OK | libc::W_OK,
            libc::AT_EACCESS | libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    may != 0 && std::io::Error::last_os_error().kind() == ErrorKind::PermissionDenied
}

/// Whether a `-wal` that holds something lies beside an emptied database. SQLite drops it at the
/// next open that may write, so it cannot be asked and counts as a pending install.
pub(super) fn lost_log(db: &Path) -> Result<bool, StoreError> {
    // The log first: a database that is just being created is never taken for emptied (DEC-051).
    Ok(held_log(db)? && lstat(db)?.is_some_and(|m| m.is_file() && m.len() == 0))
}

fn log_of(db: &Path) -> PathBuf {
    let mut log = db.as_os_str().to_owned();
    log.push("-wal");
    log.into()
}

/// Whether a `-wal` that holds something lies beside `db`.
fn held_log(db: &Path) -> Result<bool, StoreError> {
    Ok(lstat(&log_of(db))?.is_some_and(|m| m.len() > 0))
}

/// Whether a `-wal` lies beside the database `db` that cannot be opened with it, so `apply` refuses.
fn unfit_log(db: &Path) -> bool {
    let log = log_of(db);
    is_file(db).unwrap_or(false)
        && lstat(&log).is_ok_and(|m| m.is_some_and(|m| !m.is_file() || denied(&log)))
}

/// The preview's entry for one scope, read without changing anything.
fn pending_in(read: &ReadOnlyStore, data: &Path, root_id: Option<&str>) -> Option<PendingScope> {
    if !marked(data) {
        return None;
    }
    let scope = root_id.map_or(SetupScope::User, SetupScope::Project);
    let database = scope.dir(data)?.join(DB);
    // What cannot be examined here is named by the read.
    let reason = match lstat(&database) {
        // A killed purge leaves this, so it is named and not refused (DEC-059 (3)).
        Ok(None) if held_log(&database).unwrap_or(false) => Some(LOG_WITHOUT_DATABASE),
        Ok(None) => return None,
        Ok(Some(found)) if !found.is_file() => Some(NOT_A_FILE),
        _ if lost_log(&database).unwrap_or(false) => Some(LOG_BESIDE_EMPTIED),
        _ => match read.db(&database, SetupView::latest(), has_pending) {
            DbState::Absent | DbState::Open(false) => return None,
            DbState::Open(true) => None,
            DbState::Unverified { reason } => Some(reason),
            DbState::Newer { .. } => Some("newer_schema"),
        },
    };
    Some(PendingScope {
        scope: if root_id.is_some() { "project" } else { "user" },
        root_id: root_id.map(str::to_owned),
        database: database.to_string_lossy().into_owned(),
        reason,
    })
}

/// The bytes of the files `apply` would delete in `dir`.
fn bytes_in(dir: &Path, prefixes: &[&str]) -> Result<u64, StoreError> {
    let mut bytes = 0;
    for prefix in prefixes {
        bytes += known_files(dir, prefix)?
            .iter()
            .map(|(_, len)| len)
            .sum::<u64>();
    }
    Ok(bytes)
}

fn plan_root(
    f: Found,
    root_dirs: &mut Vec<(PathBuf, &'static [&'static str])>,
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
    for (dir, prefixes) in [(&f.data, DATA_FILES), (&f.cache, CACHE_FILES)] {
        if let Some(dir) = dir {
            bytes += bytes_in(dir, prefixes)?;
            root_dirs.push((dir.clone(), prefixes));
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

/// One root is not purged while its `roots/<id>`, or a `roots` that would hold it, is no real
/// directory: what lies behind is never entered and would stay while the root reads as gone (DEC-041).
fn refuse_unentered(location: &Location, id: &str) -> Result<(), StoreError> {
    for base in [&location.data, &location.cache]
        .into_iter()
        .filter(|b| marked(b))
    {
        let roots = base.join("roots");
        // `roots` first: its entry is looked up through it.
        for path in [&roots, &roots.join(id)] {
            if lstat(path)?.is_some_and(|m| !m.is_dir()) {
                return Err(StoreError::Store(format!(
                    "refusing to purge: `{}` is not a real directory, so what it holds would stay; move it aside; nothing was deleted",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

/// What `scope` would remove. Deletes nothing and creates no store files, though a read-only SQLite
/// open may leave empty `-shm`/`-wal` side files next to a WAL history or cache database.
pub fn plan(location: &Location, scope: PurgeScope) -> Result<PurgePlan, RootError> {
    let found = discover(location)?;
    let blocked = found.require_marked().err();
    let selected = match scope {
        // An unreadable store directory explains a root that cannot be found.
        PurgeScope::Root(selector) => {
            // An alias is refused by the selection while any entry is not a real directory.
            if valid_root_id(selector) {
                refuse_unentered(location, selector)?;
            }
            match (
                select_for_purge(found.roots, found.hidden, selector),
                blocked,
            ) {
                (Err(RootError::NoRoot { .. }), Some(e)) => return Err(e.into()),
                (r, _) => r?,
            }
        }
        PurgeScope::All => found.roots,
    };
    let mut root_dirs = Vec::new();
    let mut roots = Vec::with_capacity(selected.len());
    for f in selected {
        roots.push(plan_root(f, &mut root_dirs)?);
    }
    let mut bytes: u64 = roots.iter().map(|r| r.bytes).sum();
    let read = ReadOnlyStore::open(location)?;
    let mut pending: Vec<PendingScope> = roots
        .iter()
        .filter_map(|r| pending_in(&read, &location.data, Some(&r.root.root_id)))
        .collect();
    let mut user_dir = None;
    if matches!(scope, PurgeScope::All) && marked(&location.data) {
        let user = location.data.join(USER_DIR);
        if is_dir(&user)? {
            bytes += bytes_in(&user, USER_FILES)?;
            pending.extend(pending_in(&read, &location.data, None));
            user_dir = Some(user);
        }
    }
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
    let mut dirs = Vec::new();
    for dir in root_dirs.iter().map(|(d, _)| d).chain(&user_dir) {
        let found = lstat(dir)?.filter(Metadata::is_dir);
        dirs.push((dir.clone(), file_id(&found.ok_or_else(|| changed(dir))?)));
    }
    // A store directory may be absent here, or one that is only reported as kept.
    for dir in &store_dirs {
        if let Some(found) = lstat(dir)?.filter(Metadata::is_dir) {
            dirs.push((dir.clone(), file_id(&found)));
        }
    }
    let mut plan = PurgePlan {
        scope: if matches!(scope, PurgeScope::All) {
            "all"
        } else {
            "root"
        },
        root_count: roots.len(),
        roots,
        bytes,
        unmarked: found.unmarked,
        pending,
        denied: false,
        export_hint: EXPORT_HINT,
        location: location.clone(),
        root_dirs,
        user_dir,
        store_files,
        store_dirs,
        dirs,
    };
    let may_not = scope_dirs(&plan).any(|(dir, names)| {
        let mut files = names.iter().map(|name| dir.join(name));
        files.any(|file| denied(&file) || unfit_log(&file))
    });
    plan.denied = may_not;
    Ok(plan)
}

/// Opens `db` read-write and takes `BEGIN EXCLUSIVE`, so no other blindhunk process writes while the
/// files go. Busy fails with `store_busy`; a database that is not a database (corrupt) is purged
/// unlocked (`None`); any other failure (permissions, I/O), and a database that may not be written,
/// is a `store_error` and nothing is deleted.
fn lock(db: &Path) -> Result<Option<Connection>, StoreError> {
    let real = below_real_parent(db).map_err(|e| StoreError::io(db, &e))?;
    let open = || -> rusqlite::Result<Option<Connection>> {
        let conn = Connection::open_with_flags(
            &real,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        // SQLite opens a file it may not write read-only, and `BEGIN EXCLUSIVE` then takes no write
        // lock. Asked before the contents are read, so that a damaged one is refused too.
        if conn.is_readonly("main")? {
            return Ok(None);
        }
        conn.busy_timeout(StoreOptions::default().busy_timeout)?;
        // A refused purge leaves every byte: closing must not move a `-wal` that holds writes into
        // the database. An empty one, which this or the preview's open made, still goes.
        if std::fs::symlink_metadata(log_of(db)).is_ok_and(|m| m.len() > 0) {
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        }
        conn.execute_batch("BEGIN EXCLUSIVE")?;
        Ok(Some(conn))
    };
    match open() {
        Ok(Some(conn)) => Ok(Some(conn)),
        Ok(None) => Err(StoreError::Store(format!(
            "{}: may be read but not written, so it cannot be locked; make it writable; nothing was deleted",
            db.display()
        ))),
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

/// Device and inode: which file is at a path.
type FileId = (u64, u64);

fn file_id(m: &Metadata) -> FileId {
    (m.dev(), m.ino())
}

/// A database that was there when the locks were taken.
struct Locked {
    path: PathBuf,
    id: FileId,
    /// `None` for a database too damaged to lock.
    _conn: Option<Connection>,
    /// Holds such a database open until the purge ends, so no new file gets its inode. Never set
    /// beside a connection: closing it would drop the locks of that connection.
    _pin: Option<File>,
}

/// Takes the write lock of every database, and refuses the purge while a setup database among them
/// holds a pending install. One too damaged to read is purged: no repair can use it. `unlocked` runs
/// between the failed lock of such a database and the handle that holds it, for the test of that.
fn lock_databases(
    plan: &PurgePlan,
    mut unlocked: impl FnMut(&Path),
) -> Result<Vec<Locked>, StoreError> {
    let (mut locks, mut pending, mut lost) = (Vec::new(), Vec::new(), Vec::new());
    let mut unfit = Vec::new();
    for (dir, prefixes) in scope_dirs(plan) {
        for prefix in prefixes.iter().filter(|p| **p != LOCK) {
            let db = dir.join(prefix);
            // Identified before the open, so a file swapped in between is refused later.
            let Some(found) = lstat(&db)? else {
                continue;
            };
            if !found.is_file() {
                if *prefix == DB {
                    unfit.push(describe(plan, dir, &db));
                }
                continue;
            }
            // Asked before the lock, whose open would drop that log.
            if *prefix == DB && lost_log(&db)? {
                lost.push(describe(plan, dir, &db));
                continue;
            }
            let conn = lock(&db)?;
            if let Some(conn) = conn.as_ref().filter(|_| *prefix == DB) {
                match has_pending(conn) {
                    Ok(false) => {}
                    Ok(true) => pending.push(describe(plan, dir, &db)),
                    Err(e)
                        if matches!(
                            e.sqlite_error_code(),
                            Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
                        ) => {}
                    Err(e) => return Err(db_err(&db, e)),
                }
            }
            let pin = match conn {
                Some(_) => None,
                None => {
                    unlocked(&db);
                    let pin = OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                        .open(&db)
                        .map_err(|e| StoreError::io(&db, &e))?;
                    // A new file here may have the inode of the damaged one, and the handle then
                    // holds that one, never locked and never asked for a pending install.
                    if lock(&db)?.is_some() {
                        return Err(changed(&db));
                    }
                    Some(pin)
                }
            };
            locks.push(Locked {
                path: db,
                id: file_id(&found),
                _conn: conn,
                _pin: pin,
            });
        }
    }
    if !unfit.is_empty() {
        return Err(StoreError::Store(format!(
            "refusing to purge: the setup database of {} is not a regular file, so a pending install beside it cannot be seen; follow what `blindhunk doctor` says of it, then rerun; nothing was deleted",
            unfit.join(" and ")
        )));
    }
    // `install repair` refuses such a database too, so this comes first.
    if !lost.is_empty() {
        return Err(StoreError::Store(format!(
            "refusing to purge: a log beside an emptied setup database, which may hold a pending install, lies in {}; move the `-wal` beside it aside and keep it, out of this directory, then rerun; nothing was deleted",
            lost.join(" and ")
        )));
    }
    if pending.is_empty() {
        return Ok(locks);
    }
    Err(StoreError::Store(format!(
        "refusing to purge: an install is pending in {}; run `blindhunk install repair --yes` in that repository (`--scope user` for the user scope) first, or, if the installed files are gone, delete that database with its `-wal` and `-shm`; nothing was deleted",
        pending.join(" and ")
    )))
}

fn describe(plan: &PurgePlan, dir: &Path, db: &Path) -> String {
    if plan.user_dir.as_deref() == Some(dir) {
        return format!("the user scope (`{}`)", db.display());
    }
    let id = dir.file_name().unwrap_or_default().to_string_lossy();
    let place = plan
        .roots
        .iter()
        .find(|r| r.root.root_id == id)
        .and_then(|r| r.root.root_path.as_deref())
        .map_or_else(String::new, |p| format!(" at {p}"));
    format!("the project scope of {id}{place} (`{}`)", db.display())
}

/// Every directory of a scope this purge removes, with its store files.
fn scope_dirs(plan: &PurgePlan) -> impl Iterator<Item = (&PathBuf, &'static [&'static str])> {
    plan.root_dirs
        .iter()
        .map(|(d, p)| (d, *p))
        .chain(plan.user_dir.iter().map(|d| (d, USER_FILES)))
}

/// The scope directories that are there now, among those this purge selects: the one root, or every
/// root and `user/`.
fn scopes_now(plan: &PurgePlan) -> Result<Vec<PathBuf>, StoreError> {
    let all = plan.scope == "all";
    let mut out = Vec::new();
    for base in [&plan.location.data, &plan.location.cache] {
        if lstat(base)?.is_none() || !marked(base) {
            continue;
        }
        if all {
            out.extend(list_roots(base)?.into_iter().map(|(_, dir)| dir));
        } else {
            for root in &plan.roots {
                let dir = base.join("roots").join(&root.root.root_id);
                // A link or a file there is a half that arrived too.
                if lstat(&dir)?.is_some() {
                    out.push(dir);
                }
            }
        }
    }
    let user = plan.location.data.join(USER_DIR);
    if all && marked(&plan.location.data) && is_dir(&user)? {
        out.push(user);
    }
    Ok(out)
}

fn changed(path: &Path) -> StoreError {
    StoreError::Busy(format!(
        "{} was moved, replaced or appeared while purging; nothing was deleted; retry when that process finishes",
        path.display()
    ))
}

/// Whether `path` still holds the directory (`dir`) or regular file `id`, itself and not a link to it.
fn still(path: &Path, id: FileId, dir: bool) -> Result<bool, StoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(m) => Ok((if dir { m.is_dir() } else { m.is_file() }) && file_id(&m) == id),
        // A parent that became a file holds nothing either.
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(false),
        Err(e) => Err(StoreError::io(path, &e)),
    }
}

/// Refuses as busy when a planned directory is not the same directory any more.
fn refuse_moved_dirs(plan: &PurgePlan) -> Result<(), StoreError> {
    for (dir, id) in &plan.dirs {
        if !still(dir, *id, true)? {
            return Err(changed(dir));
        }
    }
    Ok(())
}

/// Refuses as busy when a planned directory or a locked path holds something else than it did, and
/// when a scope, database or lock file is there that was not planned and locked.
fn refuse_changes(
    plan: &PurgePlan,
    held: &[(PathBuf, File)],
    databases: &[Locked],
) -> Result<(), StoreError> {
    refuse_moved_dirs(plan)?;
    for dir in scopes_now(plan)? {
        if scope_dirs(plan).all(|(planned, _)| *planned != dir) {
            return Err(changed(&dir));
        }
    }
    let mut known: Vec<(&Path, FileId)> = databases
        .iter()
        .map(|db| (db.path.as_path(), db.id))
        .collect();
    for (path, file) in held {
        let meta = file.metadata().map_err(|e| StoreError::io(path, &e))?;
        known.push((path, file_id(&meta)));
    }
    for (path, id) in &known {
        if !still(path, *id, false)? {
            return Err(changed(path));
        }
    }
    for (dir, prefixes) in scope_dirs(plan) {
        for name in prefixes {
            let path = dir.join(name);
            if known.iter().all(|(p, _)| *p != path) && is_file(&path)? {
                return Err(changed(&path));
            }
        }
    }
    Ok(())
}

/// The files to unlink: each database before its sidecars and backups, so a purge that is stopped
/// leaves no database that reads without what only its `-wal` holds; the lock files last.
fn listed(plan: &PurgePlan) -> Result<Vec<PathBuf>, StoreError> {
    let mut files = Vec::new();
    for (dir, prefixes) in scope_dirs(plan) {
        for prefix in prefixes {
            let mut found: Vec<PathBuf> = known_files(dir, prefix)?
                .into_iter()
                .map(|(p, _)| p)
                .collect();
            found.sort_by_key(|p| p.file_name() != Some(OsStr::new(prefix)));
            files.append(&mut found);
        }
    }
    // Lock files go last, while their locks are held.
    files.sort_by_key(|f| f.file_name().is_some_and(|n| n == LOCK));
    Ok(files)
}

/// Deletes the planned files, then every planned directory that is now empty, and reports what is
/// left. Refuses, deleting nothing, when a store directory is a symlink or lacks a valid marker, while
/// an installer holds a lock or something arrived or changed since the plan (`store_busy`), while an
/// install is pending, or when a database may not be written or a file it would have to examine cannot
/// be.
/// Files go first and the markers last, directories after, so an interruption leaves either a
/// marked store (a rerun finishes the job) or only empty `roots/<id>` directories, which discovery
/// reports as leftovers and a rerun of `--all` removes. The cache marker is not planned while
/// `<cache>/deps` is a directory, so what is left there is still a marked store. A root, or `user/`,
/// is `remaining` when its directory is still there afterwards (a new database, or unknown files
/// kept inside it).
pub fn apply(plan: &PurgePlan) -> Result<Applied, StoreError> {
    apply_with(plan, || (), |file| std::fs::remove_file(file))
}

/// `locked` runs between the locks and the last check, `unlink` deletes one file: both for tests.
fn apply_with(
    plan: &PurgePlan,
    locked: impl FnOnce(),
    mut unlink: impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<Applied, StoreError> {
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
    // Before anything is opened through a directory that was swapped.
    refuse_moved_dirs(plan)?;
    // Only existing lock files: a purge creates nothing.
    let mut held = Vec::new();
    for (dir, prefixes) in scope_dirs(plan) {
        let path = dir.join(LOCK);
        if prefixes.contains(&LOCK)
            && is_file(&path)?
            && let Some(file) = lock_file(&path, false, || ())?
        {
            held.push((path, file));
        }
    }
    let locks = lock_databases(plan, |_| ())?;
    locked();
    let files = listed(plan);
    // Checked after the listing, and only listed paths are unlinked. A listing that failed because
    // something changed is reported as that change.
    refuse_changes(plan, &held, &locks)?;
    let mut files = files?;
    // What is left is the time from this check to the last unlink, and every unlink goes by path:
    //
    // - A planned directory that is moved in it, and a symlink or another directory put in its
    //   place, is followed: files there under the listed names are deleted, also outside the store.
    // - A listed path is unlinked whatever it holds by then: a file renamed over it is deleted.
    // - A database, lock file or scope first created in it, under a name that is on no list or
    //   already unlinked, survives: a root or `user/` that was planned, and `user/` in any case, is
    //   then reported as still present, a new root is under `kept` through its `roots/` and stays
    //   without the marker until `Store::open` writes it again.
    //
    // The sidecars are unlinked by name, after their database. A process that opens a database whose
    // file is already gone, or that had only old sidecars, creates a new one. For that empty file
    // SQLite deletes an old `-wal` (`pagerOpenWalIfPresent`) but takes up an old `-shm`, whose index
    // may still describe the old `-wal`. Where the database was locked here, the write lock on that
    // `-shm` is held, so the open can fail (disk I/O error) or wait. Where there were only old
    // sidecars, nothing is locked: the process opens and writes at once, and others can get a disk
    // I/O error while it lives. A sidecar unlinked here after that process made or took it is the new
    // database's: the database stays, but what was written to it can be lost, and while that process
    // lives others do not share its sidecars, which can damage the database.
    //
    // A `History` or `SetupDb` whose database was unlinked refuses its writes once the locks go. A
    // cache connection opened before the unlink still writes into the unlinked file as long as it
    // lives, and that is lost: the cache is disposable. A database too damaged to lock has no write
    // lock at all.
    files.extend(plan.store_files.iter().cloned());
    let mut done = Applied::default();
    for file in &files {
        match unlink(file) {
            Ok(()) => done.files_removed += 1,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::io(file, &e)),
        }
    }
    drop(locks);
    drop(held);
    for dir in scope_dirs(plan).map(|(d, _)| d).chain(&plan.store_dirs) {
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
    let user = plan.location.data.join(USER_DIR);
    if plan.scope == "all" && std::fs::symlink_metadata(&user).is_ok_and(|m| m.is_dir()) {
        done.remaining_user = Some(user.to_string_lossy().into_owned());
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::setup::TxnKind;
    use crate::store::{RunManifest, Store, TaskStart};
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;

    const ROOT: &str = "BH-ROOT-0123456789abcdef";
    const OTHER: &str = "BH-ROOT-fedcba9876543210";

    struct World {
        _tmp: tempfile::TempDir,
        at: Location,
        store: Store,
    }

    /// A store with one root, `ROOT`, that has a run history.
    fn world() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let at = Location {
            data: tmp.path().join("data"),
            cache: tmp.path().join("cache"),
        };
        let store = Store::open(&at).unwrap();
        store.history(ROOT, "app", tmp.path()).unwrap();
        World {
            _tmp: tmp,
            at,
            store,
        }
    }

    impl World {
        fn root(&self, id: &str) -> PathBuf {
            self.at.data.join("roots").join(id)
        }

        /// Every store byte: all files but the `-shm` and empty `-wal` files a lock leaves.
        fn bytes(&self) -> BTreeMap<PathBuf, Vec<u8>> {
            fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
                for e in std::fs::read_dir(dir).unwrap() {
                    let e = e.unwrap();
                    let kind = e.file_type().unwrap();
                    if kind.is_dir() {
                        walk(&e.path(), out);
                    } else if kind.is_symlink() {
                        let link = std::fs::read_link(e.path()).unwrap();
                        out.insert(e.path(), link.into_os_string().into_encoded_bytes());
                    } else {
                        out.insert(e.path(), std::fs::read(e.path()).unwrap());
                    }
                }
            }
            let mut out = BTreeMap::new();
            walk(&self.at.data, &mut out);
            walk(&self.at.cache, &mut out);
            out.retain(|path, body| {
                let name = path.to_str().unwrap();
                !name.ends_with("-shm") && !(name.ends_with("-wal") && body.is_empty())
            });
            out
        }

        /// The purge of `scope`, during which `arrive` runs once everything is locked, is refused
        /// as busy and deletes nothing.
        fn refused(&self, scope: PurgeScope, what: &str, arrive: impl FnOnce()) {
            let plan = plan(&self.at, scope).unwrap();
            let mut before = None;
            let error = apply_with(
                &plan,
                || {
                    arrive();
                    before = Some(self.bytes());
                },
                |file| std::fs::remove_file(file),
            );
            let error = match error {
                Err(e @ StoreError::Busy(_)) => e.to_string(),
                other => panic!("{what}: {other:?}"),
            };
            assert!(
                error.contains("appeared while purging") && error.contains("nothing was deleted"),
                "{what}: {error}"
            );
            assert_eq!(Some(self.bytes()), before, "{what}");
        }
    }

    #[test]
    fn purge_refuses_what_arrives_after_the_locks() {
        let w = world();
        w.refused(PurgeScope::All, "a first user-scope install", || {
            let db = w.store.setup(SetupScope::User).unwrap();
            db.begin(TxnKind::Install, None, &[]).unwrap();
        });

        let w = world();
        w.refused(PurgeScope::All, "a first install in a new root", || {
            drop(w.store.lock(SetupScope::Project(OTHER)).unwrap());
            let db = w.store.setup(SetupScope::Project(OTHER)).unwrap();
            db.begin(TxnKind::Install, None, &[]).unwrap();
        });

        let w = world();
        w.refused(PurgeScope::All, "a new cache root", || {
            drop(w.store.cache_db(OTHER, "app", &w.at.data).unwrap());
        });

        for scope in [PurgeScope::All, PurgeScope::Root(ROOT)] {
            let w = world();
            w.refused(scope, "an approval in a planned root", || {
                let db = w.store.setup(SetupScope::Project(ROOT)).unwrap();
                db.approve("p", "d").unwrap();
            });

            let w = world();
            w.refused(scope, "a new install lock", || {
                drop(w.store.lock(SetupScope::Project(ROOT)).unwrap());
            });

            let w = world();
            w.refused(scope, "a new cache directory of the root", || {
                drop(w.store.cache_db(ROOT, "app", &w.at.data).unwrap());
            });

            let w = world();
            w.refused(scope, "another database at a locked path", || {
                let other = w.at.data.join("other");
                std::fs::write(&other, "new").unwrap();
                std::fs::rename(other, w.root(ROOT).join("history.sqlite")).unwrap();
            });
        }

        let w = world();
        w.refused(
            PurgeScope::Root(ROOT),
            "a linked cache directory of the root",
            || {
                std::fs::create_dir_all(w.at.cache.join("roots")).unwrap();
                symlink(&w.at.data, w.at.cache.join("roots").join(ROOT)).unwrap();
            },
        );

        let w = world();
        drop(w.store.lock(SetupScope::Project(ROOT)).unwrap());
        w.refused(
            PurgeScope::All,
            "another lock file at a locked path",
            || {
                let other = w.at.data.join("other");
                std::fs::write(&other, "").unwrap();
                std::fs::rename(other, w.root(ROOT).join("install.lock")).unwrap();
            },
        );

        let w = world();
        std::fs::write(w.root(ROOT).join("setup.sqlite"), [b'x'; 4096]).unwrap();
        w.refused(PurgeScope::All, "a database over a damaged one", || {
            let other = w.at.data.join("other");
            std::fs::write(&other, "new").unwrap();
            std::fs::rename(other, w.root(ROOT).join("setup.sqlite")).unwrap();
        });

        let w = world();
        drop(w.store.lock(SetupScope::User).unwrap());
        w.refused(
            PurgeScope::All,
            "a database in a planned user scope",
            || {
                let db = w.store.setup(SetupScope::User).unwrap();
                db.approve("p", "d").unwrap();
            },
        );
    }

    #[test]
    fn a_root_purge_ignores_what_arrives_elsewhere() {
        let w = world();
        let plan = plan(&w.at, PurgeScope::Root(ROOT)).unwrap();
        let done = apply_with(
            &plan,
            || {
                w.store.setup(SetupScope::User).unwrap();
                w.store.setup(SetupScope::Project(OTHER)).unwrap();
            },
            |file| std::fs::remove_file(file),
        )
        .unwrap();
        assert_eq!(done.remaining_roots, Vec::<String>::new());
        assert!(!w.root(ROOT).exists());
        assert!(w.at.data.join("user/setup.sqlite").is_file());
        assert!(w.root(OTHER).join("setup.sqlite").is_file());
    }

    /// Each database goes before its sidecars and backups, and the lock files after every database.
    #[cfg(target_os = "linux")]
    #[test]
    fn purge_unlinks_each_database_before_its_sidecars_and_locks_last() {
        let w = world();
        drop(w.store.cache_db(ROOT, "app", &w.at.data).unwrap());
        drop(w.store.setup(SetupScope::Project(ROOT)).unwrap());
        drop(w.store.lock(SetupScope::Project(ROOT)).unwrap());
        let cache = w.at.cache.join("roots").join(ROOT);
        std::fs::write(w.root(ROOT).join("history.sqlite.bak-v1"), "old").unwrap();
        let plan = plan(&w.at, PurgeScope::All).unwrap();
        let events = crate::walk::inotify::watch(&[&w.root(ROOT), &cache], libc::IN_DELETE, || {
            apply(&plan).unwrap();
        });
        let gone: Vec<&str> = events
            .iter()
            .filter(|(bits, _)| bits & libc::IN_DELETE != 0)
            .map(|(_, name)| name.as_str())
            .collect();
        let at = |name: &str| {
            gone.iter()
                .position(|n| *n == name)
                .unwrap_or_else(|| panic!("{name} was not deleted: {gone:?}"))
        };
        for db in ["history.sqlite", "setup.sqlite", "cache.sqlite"] {
            let (wal, shm) = (at(&format!("{db}-wal")), at(&format!("{db}-shm")));
            assert!(at(db) < wal && at(db) < shm, "{db}: {gone:?}");
        }
        assert!(
            at("history.sqlite") < at("history.sqlite.bak-v1"),
            "{gone:?}"
        );
        for db in ["history.sqlite", "setup.sqlite", "cache.sqlite"] {
            assert!(at(db) < at("install.lock"), "{db}: {gone:?}");
        }
    }

    /// SQLite drops the `-wal` of an empty database at the open that would lock it.
    #[test]
    fn a_log_beside_an_emptied_setup_database_holds_a_pending_install() {
        for shm_left in [false, true] {
            let w = world();
            let db = w.store.setup(SetupScope::Project(ROOT)).unwrap();
            db.begin(TxnKind::Install, None, &[]).unwrap();
            let left = ["", "-wal", "-shm"].map(|suffix| {
                let file = w.root(ROOT).join(format!("setup.sqlite{suffix}"));
                (std::fs::read(&file).unwrap(), file)
            });
            drop(db);
            let [(_, database), (log, log_at), (index, index_at)] = left;
            std::fs::write(database, "").unwrap();
            std::fs::write(log_at, log).unwrap();
            if shm_left {
                std::fs::write(index_at, index).unwrap();
            }
            for scope in [PurgeScope::Root(ROOT), PurgeScope::All] {
                let plan = plan(&w.at, scope).unwrap();
                assert_eq!(plan.pending.len(), 1, "{:?}", plan.pending);
                assert_eq!(plan.pending[0].reason, Some(LOG_BESIDE_EMPTIED));
                let before = w.bytes();
                // `install repair` refuses this state too: the way out is to keep the log.
                let out = "move the `-wal` beside it aside and keep it";
                let refused = apply(&plan).unwrap_err().to_string();
                assert!(
                    refused
                        .starts_with("refusing to purge: a log beside an emptied setup database")
                        && refused.contains(out)
                        && !refused.contains("install repair"),
                    "{refused}"
                );
                assert_eq!(w.bytes(), before, "-shm left: {shm_left}");
                let read = ReadOnlyStore::open(&w.at).unwrap();
                let view = read.setup(SetupScope::Project(ROOT)).unwrap();
                if let Err(e) = view.pending() {
                    let e = e.to_string();
                    assert!(
                        e.contains("-wal` aside and keep it") && !e.contains("install repair"),
                        "{e}"
                    );
                }
            }
            // What both name ends the refusal.
            let log = w.root(ROOT).join("setup.sqlite-wal");
            std::fs::rename(&log, log.with_extension("kept")).unwrap();
            apply(&plan(&w.at, PurgeScope::All).unwrap()).unwrap();
        }
    }

    /// A writer that died leaves commits that only the `-wal` holds. A purge stopped after its first
    /// unlink of that scope must not leave the database to be read without them.
    #[test]
    fn a_stopped_purge_shows_no_older_state() {
        for reopen in [false, true] {
            let w = world();
            let scope = SetupScope::Project(ROOT);
            let db = w.store.setup(scope).unwrap();
            db.approve("p", "old").unwrap();
            let txn = db.begin(TxnKind::Install, None, &[]).unwrap();
            drop(db);
            // The rest is in the `-wal` alone: copied while the writer lives, put back once it is gone.
            let db = w.store.setup(scope).unwrap();
            db.commit(&txn).unwrap();
            db.approve("p", "new").unwrap();
            let left = ["", "-wal", "-shm"].map(|suffix| {
                let file = w.root(ROOT).join(format!("setup.sqlite{suffix}"));
                (std::fs::read(&file).unwrap(), file)
            });
            drop(db);
            for (body, file) in &left {
                std::fs::write(file, body).unwrap();
            }
            let alone = w._tmp.path().join("alone");
            std::fs::write(&alone, &left[0].0).unwrap();
            let digest: String = Connection::open(&alone)
                .unwrap()
                .query_row("SELECT digest FROM approvals", [], |r| r.get(0))
                .unwrap();
            assert_eq!(digest, "old", "the main file alone holds the older state");

            let plan_all = plan(&w.at, PurgeScope::All).unwrap();
            let mut first = None;
            let stopped = apply_with(
                &plan_all,
                || (),
                |file| {
                    let name = file.file_name().unwrap().to_str().unwrap();
                    if name.starts_with("setup.sqlite") {
                        if first.is_some() {
                            return Err(std::io::Error::other("stopped"));
                        }
                        first = Some(name.to_owned());
                    }
                    std::fs::remove_file(file)
                },
            );
            assert!(stopped.is_err() && first.is_some(), "{stopped:?}");

            let read = ReadOnlyStore::open(&w.at).unwrap();
            if let Some(view) = read.setup(scope) {
                let approval = view.approval("p").map(|a| a.map(|a| a.digest));
                let pending = view.pending().map(|p| p.len());
                assert!(
                    !matches!(&approval, Ok(Some(d)) if d == "old")
                        && !matches!(pending, Ok(n) if n > 0),
                    "after {first:?}: approval {approval:?}, pending {pending:?}"
                );
            }
            if reopen {
                // A writer finds nothing of the old `-wal` either.
                let db = w.store.setup(scope).unwrap();
                assert_eq!(db.approval("p").unwrap(), None);
                assert_eq!(db.pending().unwrap(), []);
            }
            let done = apply(&plan(&w.at, PurgeScope::All).unwrap()).unwrap();
            assert_eq!(done.remaining_roots, Vec::<String>::new());
            assert!(!w.at.data.exists());
        }
    }

    /// A damaged database is not locked, so only an open handle keeps its inode from the next file.
    /// Whether the file system would give it out again is chance, so the handle is looked for.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_database_recreated_over_a_damaged_one_is_refused() {
        let w = world();
        let db = w.root(ROOT).join("setup.sqlite");
        std::fs::write(&db, [b'x'; 4096]).unwrap();
        w.refused(
            PurgeScope::All,
            "a database where a damaged one was",
            || {
                let held = std::fs::read_dir("/proc/self/fd")
                    .unwrap()
                    .any(|fd| std::fs::read_link(fd.unwrap().path()).is_ok_and(|to| to == db));
                assert!(held, "the damaged database is not held open");
                std::fs::remove_file(&db).unwrap();
                let new = w.store.setup(SetupScope::Project(ROOT)).unwrap();
                new.approve("p", "d").unwrap();
            },
        );
    }

    /// The handle of a damaged database is opened after its lock failed: a new file there may have
    /// got the same inode, so the lock is tried again.
    #[test]
    fn a_database_replaced_before_its_handle_is_taken_is_refused() {
        let w = world();
        let db = w.root(ROOT).join("setup.sqlite");
        std::fs::write(&db, [b'x'; 4096]).unwrap();
        let plan = plan(&w.at, PurgeScope::All).unwrap();
        let mut replaced = false;
        let locked = lock_databases(&plan, |unlocked| {
            if unlocked == db {
                std::fs::remove_file(&db).unwrap();
                let new = w.store.setup(SetupScope::Project(ROOT)).unwrap();
                new.approve("p", "d").unwrap();
                replaced = true;
            }
        });
        assert!(replaced, "the damaged database was locked");
        match locked.map(|locks| locks.len()) {
            Err(StoreError::Busy(m)) => assert!(m.contains("nothing was deleted"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(db.is_file());
    }

    #[test]
    fn purge_refuses_a_locked_path_that_holds_something_else() {
        for name in ["history.sqlite", "setup.sqlite", "install.lock"] {
            for put in ["nothing", "a symlink", "a directory"] {
                let w = world();
                drop(w.store.setup(SetupScope::Project(ROOT)).unwrap());
                drop(w.store.lock(SetupScope::Project(ROOT)).unwrap());
                let path = w.root(ROOT).join(name);
                let aside = w._tmp.path().join("aside");
                w.refused(PurgeScope::All, &format!("{put} at {name}"), || {
                    std::fs::rename(&path, &aside).unwrap();
                    match put {
                        "a symlink" => symlink(&aside, &path).unwrap(),
                        "a directory" => std::fs::create_dir(&path).unwrap(),
                        _ => {}
                    }
                });
            }
        }
    }

    #[test]
    fn purge_refuses_a_planned_directory_that_is_not_the_same() {
        const NAMES: [&str; 2] = ["setup.sqlite-wal", "setup.sqlite.bak-v1"];
        for planned in ["the root directory", "user/", "roots/"] {
            for put in [
                "nothing",
                "a file",
                "a symlink",
                "another directory",
                "another directory with the old entries",
            ] {
                let w = world();
                drop(w.store.setup(SetupScope::User).unwrap());
                let dir = match planned {
                    "user/" => w.at.data.join("user"),
                    "roots/" => w.at.data.join("roots"),
                    _ => w.root(ROOT),
                };
                // Somebody else's files under the store's names, where the link leads.
                let outside = w._tmp.path().join("outside");
                let theirs = if planned == "roots/" {
                    outside.join(ROOT)
                } else {
                    outside.clone()
                };
                std::fs::create_dir_all(&theirs).unwrap();
                for name in NAMES {
                    std::fs::write(theirs.join(name), "mine").unwrap();
                }
                w.refused(PurgeScope::All, &format!("{put} at {planned}"), || {
                    let aside = w._tmp.path().join("aside");
                    std::fs::rename(&dir, &aside).unwrap();
                    match put {
                        "a file" => std::fs::write(&dir, "new").unwrap(),
                        // Only the directory is another one: every file in it is the planned one.
                        "another directory with the old entries" => {
                            std::fs::create_dir(&dir).unwrap();
                            for e in std::fs::read_dir(&aside).unwrap() {
                                let name = e.unwrap().file_name();
                                std::fs::rename(aside.join(&name), dir.join(&name)).unwrap();
                            }
                        }
                        "a symlink" => symlink(&outside, &dir).unwrap(),
                        "another directory" => {
                            std::fs::create_dir(&dir).unwrap();
                            std::fs::write(dir.join(NAMES[1]), "new").unwrap();
                        }
                        _ => {}
                    }
                });
                for name in NAMES {
                    assert_eq!(std::fs::read(theirs.join(name)).unwrap(), b"mine");
                }
            }
        }

        // A store directory of an empty store: the key and the marker are deleted by path too.
        let w = world();
        std::fs::remove_dir_all(w.root(ROOT)).unwrap();
        let outside = w._tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        for name in ["key", MARKER] {
            std::fs::copy(w.at.data.join(name), outside.join(name)).unwrap();
        }
        w.refused(PurgeScope::All, "a symlink at the data directory", || {
            std::fs::rename(&w.at.data, w._tmp.path().join("aside")).unwrap();
            symlink(&outside, &w.at.data).unwrap();
        });
        assert!(outside.join("key").is_file() && outside.join(MARKER).is_file());
    }

    /// Between the plan and the locks too: nothing is opened through a directory swapped for a link.
    #[test]
    fn a_directory_swapped_before_the_locks_is_never_entered() {
        let w = world();
        let plan = plan(&w.at, PurgeScope::All).unwrap();
        let outside = w._tmp.path().join("outside");
        let other = Store::open(&Location {
            data: outside.clone(),
            cache: w._tmp.path().join("outside-cache"),
        })
        .unwrap();
        let theirs = other.setup(SetupScope::Project(ROOT)).unwrap();
        theirs.begin(TxnKind::Install, None, &[]).unwrap();
        drop(theirs);
        std::fs::rename(w.root(ROOT), w._tmp.path().join("aside")).unwrap();
        symlink(outside.join("roots").join(ROOT), w.root(ROOT)).unwrap();
        let refused = apply(&plan);
        assert!(matches!(refused, Err(StoreError::Busy(_))), "{refused:?}");
    }

    /// A handle from before the purge writes neither to the unlinked file nor to the next one.
    #[test]
    fn a_history_opened_before_a_purge_writes_nothing() {
        let w = world();
        let history = w.store.history(ROOT, "app", w._tmp.path()).unwrap();
        let writes = || {
            [
                history.record_run(RunManifest {
                    run_id: "r".into(),
                    worktree_id: "w".into(),
                    session: "s".into(),
                    command: "demo".into(),
                    started_at: "now".into(),
                    argv: Vec::new(),
                    env: Vec::new(),
                    components: Vec::new(),
                }),
                history
                    .record_task_start(TaskStart {
                        worktree_id: "w".into(),
                        captured_at: "now".into(),
                        classification_version: "1".into(),
                        entries: Vec::new(),
                    })
                    .map(drop),
            ]
        };
        apply(&plan(&w.at, PurgeScope::All).unwrap()).unwrap();
        for written in writes() {
            assert!(matches!(written, Err(StoreError::Busy(_))), "{written:?}");
        }
        assert!(!w.at.data.exists());

        let store = Store::open(&w.at).unwrap();
        drop(store.history(ROOT, "app", w._tmp.path()).unwrap());
        for written in writes() {
            assert!(matches!(written, Err(StoreError::Busy(_))), "{written:?}");
        }
        let db = w.root(ROOT).join("history.sqlite");
        for table in ["runs", "task_starts"] {
            assert_eq!(
                count(&db, &format!("SELECT count(*) FROM {table}")).unwrap(),
                0
            );
        }
    }

    #[test]
    fn a_lock_follows_a_symlinked_parent_never_a_symlinked_database() {
        let w = world();
        let alias = w._tmp.path().join("alias");
        symlink(w.root(ROOT), &alias).unwrap();
        let locked = lock(&alias.join("history.sqlite"));
        assert!(matches!(locked, Ok(Some(_))), "{locked:?}");
        drop(locked);
        symlink(
            w.root(ROOT).join("history.sqlite"),
            w.root(ROOT).join("link.sqlite"),
        )
        .unwrap();
        assert!(lock(&alias.join("link.sqlite")).is_err());
        assert!(open_readonly(&alias.join("link.sqlite")).unwrap().is_none());
    }

    #[test]
    fn purge_deletes_only_the_names_that_blindhunk_and_sqlite_write() {
        let w = world();
        drop(w.store.setup(SetupScope::Project(ROOT)).unwrap());
        drop(w.store.cache_db(ROOT, "app", &w.at.data).unwrap());
        let (data, cache) = (w.root(ROOT), w.at.cache.join("roots").join(ROOT));
        let tmp = format!("history.sqlite.bak-v1.tmp-{}", "0a".repeat(8));
        let ours = [
            data.join("setup.sqlite-journal"),
            data.join("history.sqlite.bak-v12"),
            data.join(&tmp),
            data.join(format!("{tmp}-journal")),
            cache.join("cache.sqlite.bak-v1"),
            cache.join("cache.sqlite.corrupt-1700000000"),
            cache.join("cache.sqlite.corrupt-1700000000-2-wal"),
        ];
        let theirs = [
            data.join("setup.sqlite.old"),
            data.join("setup.sqlite.old-wal"),
            data.join("setup.sqlite-wal.kept"),
            data.join("setup.sqlite-wal-wal"),
            data.join("history.sqlite.bak-v1.kept"),
            data.join("history.sqlite.bak-v"),
            data.join("history.sqlite.bak-v1.tmp-0a"),
            data.join("history.sqlite.corrupt-1700000000"),
            cache.join("cache.sqlite.corrupt-old"),
        ];
        for file in ours.iter().chain(&theirs) {
            std::fs::write(file, "old").unwrap();
        }
        let done = apply(&plan(&w.at, PurgeScope::All).unwrap()).unwrap();
        assert_eq!(done.remaining_roots, [ROOT]);
        for file in &ours {
            assert!(!file.exists(), "{}", file.display());
        }
        for file in &theirs {
            assert!(file.exists(), "{}", file.display());
        }
        assert!(!data.join("setup.sqlite").exists());
    }
}
