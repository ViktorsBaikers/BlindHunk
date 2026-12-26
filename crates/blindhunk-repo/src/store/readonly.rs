//! The read-only store open (REQ-023, DEC-014): it never creates, chmods, migrates or deletes
//! anything, also when a writer comes or goes while it reads.

use super::setup::{DB, LOCK, SetupScope, SetupView, USER_DIR};
use super::{
    Location, MARKER, StoreError, Unmarked, below_real_parent, leftover_dirs, marked, root_entries,
    unmarked_reason,
};
use rusqlite::{Connection, ErrorCode, OpenFlags, ffi};
use std::ffi::{CStr, OsStr, c_char, c_int};
use std::fmt::Write as _;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::thread::sleep;
use std::time::Duration;

const VFS_NAME: &str = "blindhunk-readonly";
const VFS_CNAME: &CStr = c"blindhunk-readonly";

/// What reading one database without changing it gave. `Open` holds what was read, never a
/// connection: nothing is queried after the last check.
#[derive(Debug)]
pub enum DbState<T = ()> {
    Absent,
    Newer {
        found: u32,
        latest: u32,
    },
    /// `wal_without_shm`, `store_changed`, `unfinished_write`, `busy` or `unreadable`.
    Unverified {
        reason: &'static str,
    },
    Open(T),
}

/// One path `ReadOnlyStore::files` lists, with its permission bits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreFile {
    pub path: PathBuf,
    pub mode: u32,
    pub dir: bool,
}

/// What `ReadOnlyStore::entries` found.
#[derive(Debug, Default)]
pub struct Entries {
    /// What `ReadOnlyStore::files` lists.
    pub files: Vec<StoreFile>,
    /// What has the name of a store file or directory and is a symlink or of another type.
    pub wrong: Vec<PathBuf>,
    /// What could not be examined or listed, each with why: nothing of it is in `files`.
    pub unread: Vec<(PathBuf, StoreError)>,
}

#[derive(Debug)]
pub struct ReadOnlyStore {
    location: Location,
}

impl ReadOnlyStore {
    /// An absent location reads as empty; one that cannot be examined is an error.
    pub fn open(location: &Location) -> Result<Self, StoreError> {
        for dir in [&location.data, &location.cache] {
            match std::fs::symlink_metadata(dir) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(StoreError::io(dir, &e)),
                _ => {}
            }
        }
        Ok(Self {
            location: location.clone(),
        })
    }

    /// Whether the data or the cache directory is a marked store.
    pub fn exists(&self) -> bool {
        marked(&self.location.data) || marked(&self.location.cache)
    }

    /// Whether both the data and the cache directory are marked stores.
    pub fn complete(&self) -> bool {
        marked(&self.location.data) && marked(&self.location.cache)
    }

    /// The store directories that are never entered, and why. What a purge leaves behind, or holds
    /// only the journal and a config directory, is not one of them.
    pub fn unmarked(&self) -> Vec<Unmarked> {
        [(&self.location.data, true), (&self.location.cache, false)]
            .into_iter()
            .filter(|(dir, _)| {
                !matches!(std::fs::symlink_metadata(dir), Err(e) if e.kind() == ErrorKind::NotFound)
            })
            .filter_map(|(dir, data)| {
                let reason = unmarked_reason(dir)?;
                leftover_dirs(dir, data).is_none().then(|| Unmarked {
                    path: dir.to_string_lossy().into_owned(),
                    reason,
                })
            })
            .collect()
    }

    /// The store's own directories and files (DEC-024): never a symlink, never anything below
    /// `<cache>/deps` or `<data>/journal`, nothing of an unmarked store directory.
    pub fn files(&self) -> Result<Vec<StoreFile>, StoreError> {
        let all = self.entries();
        match all.unread.into_iter().next() {
            Some((_, e)) => Err(e),
            None => Ok(all.files),
        }
    }

    /// `files`, and apart from it what that leaves out for its type or because it cannot be
    /// examined.
    pub fn entries(&self) -> Entries {
        let mut out = Entries::default();
        let data: &[&str] = &["history.sqlite", DB, LOCK];
        for (base, names, is_data) in [
            (&self.location.data, data, true),
            (&self.location.cache, &["cache.sqlite"][..], false),
        ] {
            if !marked(base) {
                continue;
            }
            push(&mut out, base, true);
            push(&mut out, &base.join(MARKER), false);
            let roots = base.join("roots");
            if push(&mut out, &roots, true) {
                match root_entries(base) {
                    Ok(all) => {
                        for (_, dir, _) in all {
                            if push(&mut out, &dir, true) {
                                push_named(&mut out, &dir, names);
                            }
                        }
                    }
                    Err(e) => out.unread.push((roots, e)),
                }
            }
            if is_data {
                push(&mut out, &base.join("key"), false);
                let user = base.join(USER_DIR);
                if push(&mut out, &user, true) {
                    push_named(&mut out, &user, &[DB, LOCK]);
                }
            }
        }
        out
    }

    /// Runs `query` on the database at `path`, whose newest known schema is `latest`, opened by the
    /// DEC-014 rule. Its value is given only when the sidecars and the file are still the ones it
    /// was read from, else `store_changed`; a query that fails reads `unreadable`, and may have run
    /// again before that.
    pub fn db<T>(
        &self,
        path: &Path,
        latest: u32,
        mut query: impl FnMut(&Connection) -> rusqlite::Result<T>,
    ) -> DbState<T> {
        probe(path, latest, || (), |conn, _| query(conn)).state
    }

    /// `None` while the scope has no setup database in a marked store.
    pub fn setup(&self, scope: SetupScope<'_>) -> Option<SetupView> {
        if !marked(&self.location.data) {
            return None;
        }
        let dir = scope.dir(&self.location.data)?;
        let path = dir.join(DB);
        for (p, must_be_dir) in [(dir.parent()?, true), (&dir, true), (&path, false)] {
            match std::fs::symlink_metadata(p) {
                Ok(m) if !must_be_dir || m.is_dir() => {}
                Ok(_) => return None,
                Err(e) if e.kind() == ErrorKind::NotFound => return None,
                // Not examined is not absent: every query of the view says why it fails.
                Err(_) => break,
            }
        }
        Some(SetupView { path })
    }
}

/// Adds `path` when it is a directory (`dir`) or a regular file, and says whether it was; what is
/// there as something else goes to `wrong`, what cannot be examined to `unread`.
fn push(out: &mut Entries, path: &Path, dir: bool) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(m) if (dir && m.is_dir()) || (!dir && m.is_file()) => {
            out.files.push(StoreFile {
                path: path.to_owned(),
                mode: m.mode() & 0o7777,
                dir,
            });
            return true;
        }
        Ok(_) => out.wrong.push(path.to_owned()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => out.unread.push((path.to_owned(), StoreError::io(path, &e))),
    }
    false
}

/// Whether `name` is the store file `known` exactly as blindhunk or SQLite writes it: a database,
/// its migration backups and their temporary files (`migrate`), the copies that `cache repair`
/// moved aside, each also with a sidecar; the lock file alone. What a user moved aside is not one.
pub(super) fn is_store_name(name: &OsStr, known: &str) -> bool {
    let Some(rest) = name.as_bytes().strip_prefix(known.as_bytes()) else {
        return false;
    };
    if known == LOCK {
        return rest.is_empty();
    }
    let rest = [b"-wal".as_slice(), b"-shm", b"-journal"]
        .iter()
        .find_map(|&sidecar| rest.strip_suffix(sidecar))
        .unwrap_or(rest);
    let number = |n: &[u8]| !n.is_empty() && n.iter().all(u8::is_ascii_digit);
    if let Some(backup) = rest.strip_prefix(b".bak-v") {
        let digits = backup.iter().take_while(|b| b.is_ascii_digit()).count();
        let (version, temp) = backup.split_at(digits);
        let random = |hex: &[u8]| hex.len() == 16 && hex.iter().all(u8::is_ascii_hexdigit);
        return number(version)
            && (temp.is_empty() || temp.strip_prefix(b".tmp-").is_some_and(random));
    }
    // `.corrupt-<seconds>`, with `-<n>` where that name was taken.
    let moved = |stamp: &[u8]| stamp.split(|&b| b == b'-').all(number);
    rest.is_empty() || known == "cache.sqlite" && rest.strip_prefix(b".corrupt-").is_some_and(moved)
}

/// The regular files of `dir` that are one of the store files `known`.
fn push_named(out: &mut Entries, dir: &Path, known: &[&str]) {
    let all = std::fs::read_dir(dir).and_then(|all| all.collect::<std::io::Result<Vec<_>>>());
    let all = match all {
        Ok(all) => all,
        Err(e) => return out.unread.push((dir.to_owned(), StoreError::io(dir, &e))),
    };
    for entry in all {
        let name = entry.file_name();
        // Wider than what `purge` deletes: a copy that a user made there holds the same data.
        let of = |&k: &&str| {
            if k == LOCK {
                name == k
            } else {
                name.as_bytes().starts_with(k.as_bytes())
            }
        };
        if known.iter().any(of) {
            push(out, &entry.path(), false);
        }
    }
}

/// Which file a database was, and which were its sidecars.
#[derive(PartialEq, Eq)]
struct Files {
    wal: Option<(u64, u64)>,
    shm: Option<(u64, u64)>,
    main: (u64, u64),
    /// Length and modification time, when nothing may write the file while it is read.
    content: Option<(u64, i64, i64)>,
}

/// `None` when there is no database. The error says why the database or a sidecar is not a regular
/// file that can be examined.
fn examine(path: &Path) -> Result<Option<Files>, String> {
    let lstat = |p: &Path| match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_file() => Ok(Some(m)),
        Ok(_) => Err(format!("{} is not a regular file", p.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    };
    let sidecar = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        lstat(Path::new(&name)).map(|m| m.map(|m| (m.dev(), m.ino())))
    };
    let Some(main) = lstat(path)? else {
        return Ok(None);
    };
    let (wal, shm) = (sidecar("-wal")?, sidecar("-shm")?);
    Ok(Some(Files {
        wal,
        shm,
        main: (main.dev(), main.ino()),
        // With both sidecars a writer may checkpoint into the file under the reader's snapshot.
        content: (wal.is_none() || shm.is_none())
            .then(|| (main.len(), main.mtime(), main.mtime_nsec())),
    }))
}

/// SQLite gives an empty `-shm` it opens the mode of its database, and asks no VFS to do it.
fn shm_would_change(path: &Path) -> bool {
    let mut shm = path.as_os_str().to_owned();
    shm.push("-shm");
    let mode = |m: std::fs::Metadata| m.mode() & 0o777;
    std::fs::symlink_metadata(&shm).is_ok_and(|shm| {
        shm.len() == 0 && std::fs::symlink_metadata(path).is_ok_and(|db| mode(db) != mode(shm))
    })
}

pub(super) struct Probe<T> {
    pub state: DbState<T>,
    /// What failed, when `state` is `unreadable`.
    pub cause: Option<StoreError>,
    /// SQLite gives this failure also while another process opens or closes the database.
    pub passing: bool,
}

/// How often a database is looked at while its failure may be a passing one.
const LOOKS: u32 = 3;

struct Failed {
    cause: StoreError,
    passing: bool,
    /// The `DbState::Unverified` reason.
    reason: &'static str,
}

impl From<rusqlite::Error> for Failed {
    fn from(e: rusqlite::Error) -> Self {
        Self {
            passing: matches!(
                e.sqlite_error_code(),
                Some(ErrorCode::ReadOnly | ErrorCode::CannotOpen)
            ),
            // SQLite waits for a writer that restarted the `-wal` and died before the `-shm` knew.
            reason: match e.sqlite_error_code() {
                Some(ErrorCode::FileLockingProtocolFailed) => "unfinished_write",
                // Another process holds a lock: nothing is wrong with the file.
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => "busy",
                _ => "unreadable",
            },
            cause: e.into(),
        }
    }
}

impl From<StoreError> for Failed {
    fn from(cause: StoreError) -> Self {
        Self {
            cause,
            passing: false,
            reason: "unreadable",
        }
    }
}

/// Reads the database: `query` gets the connection and the `user_version`. `before_open` runs once,
/// between the look and the open, for tests. A passing failure is looked at again, `LOOKS` times in
/// all.
pub(super) fn probe<T>(
    path: &Path,
    latest: u32,
    before_open: impl FnOnce(),
    mut query: impl FnMut(&Connection, u32) -> rusqlite::Result<T>,
) -> Probe<T> {
    let mut before_open = Some(before_open);
    let mut looks = 1;
    loop {
        let once = || {
            if let Some(run) = before_open.take() {
                run();
            }
        };
        let seen = probe_once(path, latest, once, &mut query);
        if !seen.passing || looks == LOOKS {
            return seen;
        }
        looks += 1;
        sleep(Duration::from_millis(1));
    }
}

fn probe_once<T>(
    path: &Path,
    latest: u32,
    before_open: impl FnOnce(),
    query: &mut impl FnMut(&Connection, u32) -> rusqlite::Result<T>,
) -> Probe<T> {
    let done = |state| Probe {
        state,
        cause: None,
        passing: false,
    };
    let unverified = |reason| done(DbState::Unverified { reason });
    let unreadable = |failed: Failed| Probe {
        state: DbState::Unverified {
            reason: failed.reason,
        },
        cause: Some(failed.cause),
        passing: failed.passing,
    };
    let seen = match examine(path) {
        Ok(Some(seen)) => seen,
        Ok(None) => return done(DbState::Absent),
        Err(cause) => return unreadable(StoreError::Store(cause).into()),
    };
    if seen.wal.is_some() && seen.shm.is_none() {
        return unverified("wal_without_shm");
    }
    if seen.wal.is_some() && shm_would_change(path) {
        let why = format!(
            "{}-shm is empty and not of the database's mode",
            path.display()
        );
        return unreadable(StoreError::Store(why).into());
    }
    before_open();
    // The connection stays open until the check: no writer can remove a sidecar it holds.
    let read = connect(path, seen.wal.is_some()).and_then(|(conn, found)| {
        let state = if found > latest {
            DbState::Newer { found, latest }
        } else {
            DbState::Open(query(&conn, found)?)
        };
        Ok((state, conn))
    });
    if !matches!(examine(path), Ok(Some(now)) if now == seen) {
        return unverified("store_changed");
    }
    match read {
        Ok((state, _conn)) => done(state),
        Err(failed) => unreadable(failed),
    }
}

/// `live`: both sidecars are there, so the `-wal` is read (`mode=ro`); else the file alone, as it is
/// (`immutable=1`). `readonly_shm=1` and the VFS keep SQLite from creating a `-wal` or `-shm` that a
/// closing writer has just removed.
fn connect(path: &Path, live: bool) -> Result<(Connection, u32), Failed> {
    static REGISTERED: OnceLock<c_int> = OnceLock::new();
    let failed = |what: &str| StoreError::Store(what.to_owned());
    if *REGISTERED.get_or_init(register_vfs) != ffi::SQLITE_OK {
        return Err(failed("cannot register the read-only VFS").into());
    }
    let path = below_real_parent(path).map_err(|e| failed(&e.to_string()))?;
    let mut uri = String::from("file:");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/._-~".contains(&b) {
            uri.push(char::from(b));
        } else {
            // Writing into a `String` cannot fail.
            let _ = write!(uri, "%{b:02X}");
        }
    }
    uri.push_str(if live {
        "?mode=ro&readonly_shm=1"
    } else {
        "?immutable=1"
    });
    let mut conn = Connection::open_with_flags_and_vfs(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        VFS_NAME,
    )?;
    // The default handler sleeps through the VFS, whose sleeps are cut short.
    conn.busy_handler(Some(|tries| {
        sleep(Duration::from_millis(10));
        tries < 500
    }))?;
    let version = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    // Parses the schema, so a damaged one is reported now.
    conn.query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
        r.get::<_, i64>(0)
    })?;
    Ok((conn, version))
}

static BASE_VFS: AtomicPtr<ffi::sqlite3_vfs> = AtomicPtr::new(std::ptr::null_mut());

/// Registers the default VFS again under `VFS_NAME`, unable to create or delete a named file.
fn register_vfs() -> c_int {
    // SAFETY: a null name asks for the default VFS; the call initializes SQLite itself.
    let base = unsafe { ffi::sqlite3_vfs_find(std::ptr::null()) };
    if base.is_null() {
        return ffi::SQLITE_ERROR;
    }
    BASE_VFS.store(base, Ordering::Release);
    // SAFETY: `base` is a registered VFS, which SQLite never frees; the copy is a plain struct.
    let mut vfs = unsafe { std::ptr::read(base) };
    vfs.zName = VFS_CNAME.as_ptr();
    vfs.pNext = std::ptr::null_mut();
    vfs.xOpen = Some(open_existing);
    vfs.xDelete = Some(refuse_delete);
    vfs.xSleep = Some(short_sleep);
    // SAFETY: the VFS is leaked, so it outlives every connection; 0 keeps the default VFS.
    unsafe { ffi::sqlite3_vfs_register(Box::leak(Box::new(vfs)), 0) }
}

/// `xOpen` of the base VFS without `SQLITE_OPEN_CREATE`, except for unnamed temporary files.
///
/// An empty `-wal` or `-journal` is given the mode of its database when SQLite opens it; a
/// subjournal is opened the same way and keeps its own.
unsafe extern "C" fn open_existing(
    _vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    mut flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    if !name.is_null() {
        flags &= !ffi::SQLITE_OPEN_CREATE;
        let aligned = ffi::SQLITE_OPEN_WAL | ffi::SQLITE_OPEN_MAIN_JOURNAL;
        if flags & aligned != 0 {
            flags = (flags & !aligned) | ffi::SQLITE_OPEN_SUBJOURNAL;
        }
    }
    let base = BASE_VFS.load(Ordering::Acquire);
    // SAFETY: `register_vfs` stored the registered base VFS before this function could be called.
    match unsafe { (*base).xOpen } {
        // SAFETY: the arguments are SQLite's own, and `file` has the base VFS's `szOsFile` bytes.
        Some(open) => unsafe { open(base, name, file, flags, out_flags) },
        None => ffi::SQLITE_CANTOPEN,
    }
}

/// A reader that finds the `-wal` restarted tries a hundred times for a writer to finish, about ten
/// seconds in all; no wait of a read-only connection needs that long.
unsafe extern "C" fn short_sleep(_vfs: *mut ffi::sqlite3_vfs, micros: c_int) -> c_int {
    let micros = micros.clamp(0, 10_000);
    sleep(Duration::from_micros(u64::from(micros.unsigned_abs())));
    micros
}

/// SQLite deletes the `-wal` of an empty database even on a read-only connection.
unsafe extern "C" fn refuse_delete(
    _vfs: *mut ffi::sqlite3_vfs,
    _name: *const c_char,
    _sync_dir: c_int,
) -> c_int {
    ffi::SQLITE_IOERR_DELETE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut all: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        all.sort();
        all
    }

    fn look(path: &Path, before_open: impl FnOnce()) -> Probe<()> {
        probe(path, 1, before_open, |_, _| Ok(()))
    }

    fn writer(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS t (x)")
            .unwrap();
        conn
    }

    fn changed<T: std::fmt::Debug>(state: DbState<T>) {
        assert!(
            matches!(
                state,
                DbState::Unverified {
                    reason: "store_changed"
                }
            ),
            "{state:?}"
        );
    }

    #[test]
    fn a_value_read_while_a_writer_came_is_not_given_out() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.sqlite");
        drop(writer(&db));
        let read = ReadOnlyStore::open(&Location {
            data: dir.path().join("data"),
            cache: dir.path().join("cache"),
        })
        .unwrap();
        let count = |c: &Connection| c.query_row("SELECT count(*) FROM t", [], |r| r.get(0));
        assert!(matches!(read.db(&db, 1, count), DbState::Open(0_i64)));
        let failed = read.db(&db, 1, |c| c.execute_batch("SELECT * FROM none"));
        assert!(
            matches!(
                failed,
                DbState::Unverified {
                    reason: "unreadable"
                }
            ),
            "{failed:?}"
        );
        let mut late = None;
        changed(read.db(&db, 1, |c| {
            let old: i64 = count(c)?;
            let conn = writer(&db);
            conn.execute("INSERT INTO t VALUES (1)", [])?;
            late = Some(conn);
            Ok(old)
        }));
    }

    #[test]
    fn a_shm_removed_before_the_open_is_not_created_again() {
        let dir = tempfile::tempdir().unwrap();
        let (db, orphan) = (dir.path().join("a.sqlite"), dir.path().join("b.sqlite"));
        let open = writer(&db);
        for suffix in ["", "-wal", "-shm"] {
            let from = dir.path().join(format!("a.sqlite{suffix}"));
            std::fs::copy(from, dir.path().join(format!("b.sqlite{suffix}"))).unwrap();
        }
        drop(open);
        let shm = dir.path().join("b.sqlite-shm");
        changed(look(&orphan, || std::fs::remove_file(&shm).unwrap()).state);
        assert_eq!(names(dir.path()), ["a.sqlite", "b.sqlite", "b.sqlite-wal"]);
    }

    #[test]
    fn a_writer_that_comes_and_goes_before_the_open_is_store_changed() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.sqlite");
        drop(writer(&db));
        // A new table is a new page, so the file grows.
        let grow = || writer(&db).execute_batch("CREATE TABLE u (x)").unwrap();
        changed(look(&db, grow).state);
        assert_eq!(names(dir.path()), ["a.sqlite"]);
    }

    #[test]
    fn a_writer_that_comes_or_goes_before_the_open_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.sqlite");
        // Both sidecars seen, and gone at the open: `mode=ro` alone would create them again.
        let open = writer(&db);
        assert_eq!(names(dir.path()).len(), 3);
        changed(look(&db, || drop(open)).state);
        assert_eq!(names(dir.path()), ["a.sqlite"]);

        // Both sidecars stay, and the file between them is another one.
        let live = writer(&db);
        changed(
            look(&db, || {
                let other = dir.path().join("other");
                std::fs::write(&other, std::fs::read(&db).unwrap()).unwrap();
                std::fs::rename(other, &db).unwrap();
            })
            .state,
        );
        drop(live);
        std::fs::remove_file(&db).unwrap();
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(dir.path().join(format!("a.sqlite{suffix}")));
        }
        drop(writer(&db));

        // Neither seen, and a writer arrives.
        let mut late = None;
        changed(look(&db, || late = Some(writer(&db))).state);
        assert_eq!(names(dir.path()).len(), 3);
    }

    #[test]
    fn a_sidecar_replaced_before_the_open_is_store_changed() {
        for suffix in ["-wal", "-shm"] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("a.sqlite");
            let live = writer(&db);
            let sidecar = dir.path().join(format!("a.sqlite{suffix}"));
            changed(
                look(&db, || {
                    let other = dir.path().join("other");
                    std::fs::copy(&sidecar, &other).unwrap();
                    std::fs::rename(&other, &sidecar).unwrap();
                })
                .state,
            );
            drop(live);
        }
    }

    /// `probe` reads an error of `examine` as `unreadable`: the file is then said to be damaged.
    #[test]
    fn a_database_that_is_gone_is_not_a_damaged_one() {
        let dir = tempfile::tempdir().unwrap();
        let gone = examine(&dir.path().join("gone"));
        assert!(gone.is_ok(), "{:?}", gone.err());
    }

    #[test]
    #[ignore = "the reading process of a_read_changes_no_mode_and_no_ctime"]
    fn count_helper() {
        let (Some(db), Ok(rows)) = (std::env::var_os("BH_COUNT"), std::env::var("BH_ROWS")) else {
            return;
        };
        let count =
            |c: &Connection, _| c.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0));
        let seen = probe(Path::new(&db), 1, || (), count).state;
        assert!(
            matches!(seen, DbState::Open(n) if n.to_string() == rows),
            "{seen:?}"
        );
    }

    #[test]
    fn a_read_changes_no_mode_and_no_ctime() {
        use std::os::unix::fs::PermissionsExt;
        let set = |p: &Path, mode| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // The database, then what lies beside it: each more and each less open than the others.
        for (main, side) in [(0o644, 0o600), (0o600, 0o664)] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("a.sqlite");
            let live = writer(&db);
            live.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
            let beside = |s: &str| dir.path().join(format!("a.sqlite{s}"));
            std::fs::write(beside("-journal"), "").unwrap();
            let paths = ["", "-wal", "-shm", "-journal"].map(beside);
            for (i, path) in paths.iter().enumerate() {
                set(path, if i == 0 { main } else { side });
            }
            let look = || -> Vec<(u32, i64, i64)> {
                paths
                    .iter()
                    .map(|p| {
                        let m = std::fs::metadata(p).unwrap();
                        (m.mode(), m.ctime(), m.ctime_nsec())
                    })
                    .collect()
            };
            assert_eq!(std::fs::metadata(&paths[1]).unwrap().len(), 0);
            // Held to the end: closing any descriptor of the `-shm` here drops the writer's locks
            // on it, and the reader would meet no living writer.
            let shm = std::fs::File::open(&paths[2]).unwrap();
            for rows in [0, 1] {
                if rows == 1 {
                    // The writer's row is in the `-wal` alone.
                    live.execute("INSERT INTO t VALUES (1)", []).unwrap();
                }
                // A write to a page of the `-shm` shows in its ctime only after a write-back.
                shm.sync_all().unwrap();
                let before = look();
                // Past the coarse clock of the file system.
                std::thread::sleep(Duration::from_millis(20));
                // In this process the reader would get the writer's writable map of the `-shm`.
                let read = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "store::readonly::tests::count_helper",
                        "--ignored",
                    ])
                    .env("BH_COUNT", &db)
                    .env("BH_ROWS", rows.to_string())
                    .output()
                    .unwrap();
                let said = String::from_utf8_lossy(&read.stdout);
                assert!(read.status.success() && said.contains("1 passed"), "{said}");
                assert_eq!(look(), before, "{main:o} beside {side:o}, {rows} rows");
            }
        }
    }

    /// SQLite gives an empty `-shm` the mode of its database, and no VFS is asked to open it.
    #[test]
    fn an_empty_shm_of_another_mode_is_not_opened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.sqlite");
        drop(writer(&db));
        for suffix in ["-wal", "-shm"] {
            let path = dir.path().join(format!("a.sqlite{suffix}"));
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).unwrap();
        let seen = look(&db, || ()).state;
        assert!(
            matches!(
                seen,
                DbState::Unverified {
                    reason: "unreadable"
                }
            ),
            "{seen:?}"
        );
        for suffix in ["-wal", "-shm"] {
            let path = dir.path().join(format!("a.sqlite{suffix}"));
            assert_eq!(std::fs::metadata(path).unwrap().mode() & 0o777, 0o640);
        }
        // Alone, it is not read; of the database's mode, SQLite has nothing to change.
        std::fs::remove_file(dir.path().join("a.sqlite-wal")).unwrap();
        let seen = look(&db, || ()).state;
        assert!(matches!(seen, DbState::Open(())), "alone: {seen:?}");
        let shm = dir.path().join("a.sqlite-shm");
        std::fs::set_permissions(&shm, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(dir.path().join("a.sqlite-wal"), "").unwrap();
        let wal = dir.path().join("a.sqlite-wal");
        std::fs::set_permissions(wal, std::fs::Permissions::from_mode(0o600)).unwrap();
        let seen = look(&db, || ()).state;
        assert!(matches!(seen, DbState::Open(())), "same mode: {seen:?}");
    }

    /// A writer that restarted the `-wal` and died before the `-shm` knew: SQLite waits for one
    /// that will never come.
    #[test]
    fn an_unfinished_write_is_said_at_once_and_not_as_damage() {
        let dir = tempfile::tempdir().unwrap();
        let (db, copy) = (dir.path().join("a.sqlite"), dir.path().join("b.sqlite"));
        let live = writer(&db);
        live.execute("INSERT INTO t VALUES (1)", []).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let mut bytes = std::fs::read(dir.path().join(format!("a.sqlite{suffix}"))).unwrap();
            if suffix == "-wal" {
                bytes.truncate(32);
                bytes[16] ^= 1;
            }
            std::fs::write(dir.path().join(format!("b.sqlite{suffix}")), bytes).unwrap();
        }
        let start = std::time::Instant::now();
        let seen = look(&copy, || ()).state;
        assert!(
            matches!(
                seen,
                DbState::Unverified {
                    reason: "unfinished_write"
                }
            ),
            "{seen:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_database_that_another_process_holds_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.sqlite");
        let live = writer(&db);
        live.execute_batch("PRAGMA locking_mode=EXCLUSIVE; INSERT INTO t VALUES (1)")
            .unwrap();
        // On a thread of its own: a wait without a limit fails here instead of hanging.
        let (send, done) = std::sync::mpsc::channel();
        let path = db.clone();
        std::thread::spawn(move || send.send(look(&path, || ()).state));
        let seen = done
            .recv_timeout(Duration::from_secs(30))
            .expect("no limit");
        assert!(
            matches!(seen, DbState::Unverified { reason: "busy" }),
            "{seen:?}"
        );
        // The setup view still says that the store is busy.
        let refused = SetupView { path: db }.pending();
        assert!(matches!(refused, Err(StoreError::Busy(_))), "{refused:?}");
    }

    #[test]
    fn the_setup_view_names_the_cure_of_an_unfinished_write() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.sqlite");
        let live = writer(&db);
        live.execute("INSERT INTO t VALUES (1)", []).unwrap();
        for (scope, cure) in [
            (
                "BH-ROOT-0123456789abcdef",
                "`blindhunk install repair --yes`",
            ),
            (USER_DIR, "`blindhunk install repair --scope user --yes`"),
        ] {
            let held = dir.path().join(scope);
            std::fs::create_dir(&held).unwrap();
            let copy = held.join("b.sqlite");
            let refusal = |end| {
                for suffix in ["", "-wal", "-shm"] {
                    let from = dir.path().join(format!("a.sqlite{suffix}"));
                    let mut bytes = std::fs::read(from).unwrap();
                    if suffix == "-wal" {
                        bytes.truncate(32);
                        bytes[16] ^= 1;
                    }
                    std::fs::write(held.join(format!("b.sqlite{suffix}")), bytes).unwrap();
                }
                if end == "wal_without_shm" {
                    std::fs::remove_file(held.join("b.sqlite-shm")).unwrap();
                }
                let refused = SetupView { path: copy.clone() }.pending().unwrap_err();
                refused.to_string()
            };
            let finishes = format!(
                "run {cure}, which also ends an unfinished install and creates deleted blocks again"
            );
            assert_eq!(
                refusal("unfinished_write"),
                format!(
                    "{} cannot be read (unfinished_write): a write was not finished; {finishes}",
                    copy.display()
                )
            );
            assert_eq!(
                refusal("wal_without_shm"),
                format!(
                    "{} cannot be read without changing it (wal_without_shm); close other blindhunk processes, then retry; if none is running, {finishes}",
                    copy.display()
                )
            );
        }
    }

    #[test]
    fn a_writer_that_holds_the_lock_for_a_moment_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a.sqlite");
        let live = writer(&db);
        live.execute_batch("PRAGMA locking_mode=EXCLUSIVE; INSERT INTO t VALUES (1)")
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            live.execute_batch("PRAGMA locking_mode=NORMAL; INSERT INTO t VALUES (2)")
                .unwrap();
            live
        });
        let seen = look(&db, || ()).state;
        assert!(matches!(seen, DbState::Open(())), "{seen:?}");
        drop(release.join().unwrap());
    }
}
