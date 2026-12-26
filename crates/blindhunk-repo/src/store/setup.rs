//! The setup database of one scope (approvals and the install journal) and its install lock.
//! `<data>/roots/<ROOT_ID>/` holds the project scope, `<data>/user/` the user scope (DEC-013).

use super::migrate::{Migration, open_db};
use super::purge;
use super::readonly::{DbState, probe};
use super::{Store, StoreError, db_err, private_dir, random_hex, valid_root_id, write_unmoved};
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::fs::{File, OpenOptions, Permissions};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const DB: &str = "setup.sqlite";
pub(super) const LOCK: &str = "install.lock";
pub(super) const USER_DIR: &str = "user";

pub static SETUP_MIGRATIONS: [Migration; 1] = [Migration {
    version: 1,
    statements: &[
        "CREATE TABLE approvals (path TEXT PRIMARY KEY, digest TEXT NOT NULL, approved_at INTEGER NOT NULL)",
        "CREATE TABLE transactions (id TEXT PRIMARY KEY, kind TEXT NOT NULL, scope TEXT NOT NULL, \
         state TEXT NOT NULL, rollback_of TEXT, created_at INTEGER NOT NULL)",
        "CREATE TABLE files (txn TEXT NOT NULL, adapter TEXT NOT NULL, adapter_version INTEGER NOT NULL, \
         block TEXT NOT NULL, path TEXT NOT NULL, mode INTEGER NOT NULL, pre_digest TEXT, post_digest TEXT, \
         prev_region BLOB, new_region BLOB, created INTEGER NOT NULL, temp TEXT)",
    ],
}];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupScope<'a> {
    /// The root ID of the repository.
    Project(&'a str),
    User,
}

impl SetupScope<'_> {
    fn as_str(self) -> &'static str {
        match self {
            Self::Project(_) => "project",
            Self::User => "user",
        }
    }

    /// The scope's directory below the data directory; `None` for a malformed root ID.
    pub(super) fn dir(self, data: &Path) -> Option<PathBuf> {
        match self {
            Self::Project(id) => valid_root_id(id).then(|| data.join("roots").join(id)),
            Self::User => Some(data.join(USER_DIR)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnKind {
    Install,
    Update,
    Rollback,
    Repair,
    Uninstall,
}

impl TxnKind {
    const ALL: [Self; 5] = [
        Self::Install,
        Self::Update,
        Self::Rollback,
        Self::Repair,
        Self::Uninstall,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Update => "update",
            Self::Rollback => "rollback",
            Self::Repair => "repair",
            Self::Uninstall => "uninstall",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnState {
    Pending,
    Committed,
    Aborted,
}

impl TxnState {
    const ALL: [Self; 3] = [Self::Pending, Self::Committed, Self::Aborted];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Committed => "committed",
            Self::Aborted => "aborted",
        }
    }
}

impl FromSql for TxnKind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        Self::ALL
            .into_iter()
            .find(|k| k.as_str() == text)
            .ok_or(FromSqlError::InvalidType)
    }
}

impl FromSql for TxnState {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        Self::ALL
            .into_iter()
            .find(|s| s.as_str() == text)
            .ok_or(FromSqlError::InvalidType)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Txn {
    pub id: String,
    pub kind: TxnKind,
    pub state: TxnState,
    /// The transaction a rollback reverts.
    pub rollback_of: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
}

/// One block or file of a transaction: digests and managed-region bytes, never a whole file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRow {
    pub adapter: String,
    pub adapter_version: u32,
    /// Empty for a separate file.
    pub block: String,
    pub path: String,
    pub mode: u32,
    pub pre_digest: Option<String>,
    pub post_digest: Option<String>,
    pub prev_region: Option<Vec<u8>>,
    pub new_region: Option<Vec<u8>>,
    pub created: bool,
    pub temp: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approval {
    pub path: String,
    pub digest: String,
    /// Unix seconds.
    pub approved_at: i64,
}

fn approval(conn: &Connection, path: &str) -> rusqlite::Result<Option<Approval>> {
    conn.query_row(
        "SELECT path, digest, approved_at FROM approvals WHERE path = ?1",
        [path],
        |r| {
            Ok(Approval {
                path: r.get(0)?,
                digest: r.get(1)?,
                approved_at: r.get(2)?,
            })
        },
    )
    .optional()
}

/// In the order they began; only `state` ones when it is given.
fn transactions(conn: &Connection, state: Option<TxnState>) -> rusqlite::Result<Vec<Txn>> {
    conn.prepare(
        "SELECT id, kind, state, rollback_of, created_at FROM transactions \
         WHERE ?1 IS NULL OR state = ?1 ORDER BY rowid",
    )?
    .query_map([state.map(TxnState::as_str)], |r| {
        Ok(Txn {
            id: r.get(0)?,
            kind: r.get(1)?,
            state: r.get(2)?,
            rollback_of: r.get(3)?,
            created_at: r.get(4)?,
        })
    })?
    .collect()
}

fn files(conn: &Connection, txn: &str) -> rusqlite::Result<Vec<FileRow>> {
    conn.prepare(
        "SELECT adapter, adapter_version, block, path, mode, pre_digest, post_digest, prev_region, \
         new_region, created, temp FROM files WHERE txn = ?1 ORDER BY rowid",
    )?
    .query_map([txn], |r| {
        Ok(FileRow {
            adapter: r.get(0)?,
            adapter_version: r.get(1)?,
            block: r.get(2)?,
            path: r.get(3)?,
            mode: r.get(4)?,
            pre_digest: r.get(5)?,
            post_digest: r.get(6)?,
            prev_region: r.get(7)?,
            new_region: r.get(8)?,
            created: r.get(9)?,
            temp: r.get(10)?,
        })
    })?
    .collect()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn file_id(path: &Path) -> std::io::Result<(u64, u64)> {
    std::fs::symlink_metadata(path).map(|m| (m.dev(), m.ino()))
}

/// The writable setup database of one scope.
#[derive(Debug)]
pub struct SetupDb {
    conn: Connection,
    path: PathBuf,
    scope: &'static str,
}

impl SetupDb {
    fn read<T>(
        &self,
        query: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, StoreError> {
        query(&self.conn).map_err(|e| db_err(&self.path, e))
    }

    /// One write transaction, refused as busy once the database was purged or moved since the open.
    fn write<T>(
        &self,
        statements: impl FnOnce(&Transaction) -> rusqlite::Result<T>,
    ) -> Result<T, StoreError> {
        write_unmoved(
            &self.conn,
            &self.path,
            |e| db_err(&self.path, e),
            statements,
        )
    }

    pub fn approval(&self, path: &str) -> Result<Option<Approval>, StoreError> {
        self.read(|c| approval(c, path))
    }

    /// Records `digest` as the approved one of `path`, replacing an earlier approval.
    pub fn approve(&self, path: &str, digest: &str) -> Result<(), StoreError> {
        self.write(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO approvals (path, digest, approved_at) VALUES (?1, ?2, ?3)",
                params![path, digest, now()],
            )
            .map(drop)
        })
    }

    /// Writes the intent, durable when it returns, and gives the id of the pending transaction.
    pub fn begin(
        &self,
        kind: TxnKind,
        rollback_of: Option<&str>,
        rows: &[FileRow],
    ) -> Result<String, StoreError> {
        let id = format!("BH-TXN-{}", random_hex()?);
        self.write(|tx| {
            tx.execute(
                "INSERT INTO transactions (id, kind, scope, state, rollback_of, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    id,
                    kind.as_str(),
                    self.scope,
                    TxnState::Pending.as_str(),
                    rollback_of,
                    now()
                ],
            )?;
            let mut insert = tx.prepare(
                "INSERT INTO files (txn, adapter, adapter_version, block, path, mode, pre_digest, \
                 post_digest, prev_region, new_region, created, temp) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            for row in rows {
                insert.execute(params![
                    id,
                    row.adapter,
                    row.adapter_version,
                    row.block,
                    row.path,
                    row.mode,
                    row.pre_digest,
                    row.post_digest,
                    row.prev_region,
                    row.new_region,
                    row.created,
                    row.temp
                ])?;
            }
            Ok(())
        })?;
        Ok(id)
    }

    fn finish(&self, txn: &str, state: TxnState) -> Result<(), StoreError> {
        let changed = self.write(|tx| {
            tx.execute(
                "UPDATE transactions SET state = ?2 WHERE id = ?1 AND state = ?3",
                [txn, state.as_str(), TxnState::Pending.as_str()],
            )
        })?;
        if changed == 0 {
            return Err(StoreError::Store(format!(
                "{}: no pending transaction {txn}",
                self.path.display()
            )));
        }
        Ok(())
    }

    pub fn commit(&self, txn: &str) -> Result<(), StoreError> {
        self.finish(txn, TxnState::Committed)
    }

    pub fn abort(&self, txn: &str) -> Result<(), StoreError> {
        self.finish(txn, TxnState::Aborted)
    }

    pub fn pending(&self) -> Result<Vec<Txn>, StoreError> {
        self.read(|c| transactions(c, Some(TxnState::Pending)))
    }

    pub fn transactions(&self) -> Result<Vec<Txn>, StoreError> {
        self.read(|c| transactions(c, None))
    }

    pub fn files(&self, txn: &str) -> Result<Vec<FileRow>, StoreError> {
        self.read(|c| files(c, txn))
    }
}

/// The read-only twin of `SetupDb`. Every query opens the database anew under the DEC-014 rule, and
/// fails with a `store_error` when `state` is `Newer` or `Unverified` (`store_busy` while SQLite
/// reports the database locked).
#[derive(Debug)]
pub struct SetupView {
    pub(super) path: PathBuf,
}

impl SetupView {
    pub(super) fn latest() -> u32 {
        SETUP_MIGRATIONS.last().map_or(0, |m| m.version)
    }

    pub fn state(&self) -> DbState {
        probe(&self.path, Self::latest(), || (), |_, _| Ok(())).state
    }

    /// The writer that finishes what a killed one left: only a write heals it. It is the repair, as
    /// for `doctor`: never a command that trusts the repository's configuration.
    fn cure(&self) -> String {
        // Opening an emptied database for writing drops what the log holds, and the repair
        // refuses it too.
        if purge::lost_log(&self.path).unwrap_or(false) {
            let log = self.path.display();
            return format!("move `{log}-wal` aside and keep it, out of this directory");
        }
        let user = self.path.parent().is_some_and(|d| d.ends_with(USER_DIR));
        let scope = if user { " --scope user" } else { "" };
        format!(
            "run `blindhunk install repair{scope} --yes`, which also ends an unfinished install and creates deleted blocks again"
        )
    }

    fn read<T: Default>(
        &self,
        mut query: impl FnMut(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, StoreError> {
        let shown = self.path.display();
        let seen = probe(
            &self.path,
            Self::latest(),
            || (),
            // Version 0 was created and never migrated: there are no tables to ask.
            |conn, version| {
                if version == 0 {
                    Ok(T::default())
                } else {
                    query(conn)
                }
            },
        );
        match seen.state {
            DbState::Absent => Ok(T::default()),
            DbState::Open(value) => Ok(value),
            DbState::Newer { found, latest } => Err(StoreError::Store(format!(
                "{shown} has schema v{found}, newer than this blindhunk (v{latest}); upgrade blindhunk"
            ))),
            DbState::Unverified { reason } => Err(match seen.cause {
                Some(busy @ StoreError::Busy(_)) => busy,
                Some(StoreError::Store(_)) if reason == "unfinished_write" => {
                    StoreError::Store(format!(
                        "{shown} cannot be read ({reason}): a write was not finished; {}",
                        self.cure()
                    ))
                }
                Some(StoreError::Store(cause)) => {
                    let why = if seen.passing {
                        "the file is damaged, not permitted, or in use by another blindhunk process"
                    } else {
                        "the file is damaged or access to it is not permitted"
                    };
                    let emptied = if purge::lost_log(&self.path).unwrap_or(false) {
                        format!("; it is empty beside a log: {}", self.cure())
                    } else {
                        String::new()
                    };
                    StoreError::Store(format!(
                        "{shown} cannot be read ({reason}): {why}: {cause}{emptied}"
                    ))
                }
                // A `-wal` without its `-shm` may also be what a killed process left.
                None if reason == "wal_without_shm" => StoreError::Store(format!(
                    "{shown} cannot be read without changing it ({reason}); close other blindhunk processes, then retry; if none is running, {}",
                    self.cure()
                )),
                // The store changed: a later try can succeed.
                None => StoreError::Store(format!(
                    "{shown} cannot be read without changing it ({reason}); close other blindhunk processes, then retry"
                )),
            }),
        }
    }

    pub fn approval(&self, path: &str) -> Result<Option<Approval>, StoreError> {
        self.read(|c| approval(c, path))
    }

    pub fn pending(&self) -> Result<Vec<Txn>, StoreError> {
        self.read(|c| transactions(c, Some(TxnState::Pending)))
    }

    pub fn transactions(&self) -> Result<Vec<Txn>, StoreError> {
        self.read(|c| transactions(c, None))
    }

    pub fn files(&self, txn: &str) -> Result<Vec<FileRow>, StoreError> {
        self.read(|c| files(c, txn))
    }
}

/// Held until it is dropped: the `flock` goes with the descriptor.
#[derive(Debug)]
pub struct InstallLock {
    _file: File,
}

/// Takes `flock(LOCK_EX|LOCK_NB)` on `path`, `None` when it is absent and `create` is false. A purge
/// unlinks lock files, so the locked file must still be the one at the path, else it opens again.
/// `locked` runs between the two, for the test of that.
pub(super) fn lock_file(
    path: &Path,
    create: bool,
    mut locked: impl FnMut(),
) -> Result<Option<File>, StoreError> {
    loop {
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path);
        let file = match opened {
            Ok(file) => file,
            Err(e) if !create && e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(StoreError::io(path, &e)),
        };
        // SAFETY: `flock` takes no pointer and `file` owns an open descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let e = std::io::Error::last_os_error();
            return Err(if e.kind() == ErrorKind::WouldBlock {
                StoreError::Busy(format!(
                    "{} is held by another blindhunk process; retry when it finishes",
                    path.display()
                ))
            } else {
                StoreError::io(path, &e)
            });
        }
        locked();
        let held = file.metadata().map_err(|e| StoreError::io(path, &e))?;
        match file_id(path) {
            Ok(id) if id == (held.dev(), held.ino()) => return Ok(Some(file)),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::io(path, &e)),
        }
    }
}

impl Store {
    /// Creates (0700) the scope's directory. A symlink is refused: nothing else would see or purge
    /// what is written through it.
    fn setup_dir(&self, scope: SetupScope<'_>) -> Result<PathBuf, StoreError> {
        let dir = scope.dir(&self.location.data).ok_or_else(|| {
            StoreError::Store(format!(
                "invalid root id in {scope:?}; expected BH-ROOT-<16 hex>"
            ))
        })?;
        let roots = matches!(scope, SetupScope::Project(_)).then(|| dir.parent());
        for path in roots
            .flatten()
            .into_iter()
            .chain([dir.as_path(), &dir.join(DB)])
        {
            if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) {
                return Err(StoreError::Store(format!(
                    "{} is a symlink; move it aside",
                    path.display()
                )));
            }
        }
        private_dir(&dir)?;
        Ok(dir)
    }

    pub fn setup(&self, scope: SetupScope<'_>) -> Result<SetupDb, StoreError> {
        self.setup_with(scope, || ())
    }

    /// `opened` runs right after the open, for the test of a database replaced there.
    fn setup_with(
        &self,
        scope: SetupScope<'_>,
        opened: impl FnOnce(),
    ) -> Result<SetupDb, StoreError> {
        let path = self.setup_dir(scope)?.join(DB);
        let conn = open_db(&path, &SETUP_MIGRATIONS, self.options.busy_timeout)?;
        // The journal intent must be on disk before the first target changes.
        conn.execute_batch("PRAGMA synchronous=FULL")
            .map_err(|e| db_err(&path, e))?;
        opened();
        Ok(SetupDb {
            conn,
            path,
            scope: scope.as_str(),
        })
    }

    /// The one installer of `scope`: fails with `store_busy` at once while another holds it.
    pub fn lock(&self, scope: SetupScope<'_>) -> Result<InstallLock, StoreError> {
        let path = self.setup_dir(scope)?.join(LOCK);
        let file = lock_file(&path, true, || ())?
            .ok_or_else(|| StoreError::Store(format!("{}: cannot create", path.display())))?;
        file.set_permissions(Permissions::from_mode(0o600))
            .map_err(|e| StoreError::io(&path, &e))?;
        Ok(InstallLock { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Location;

    const ROOT: &str = "BH-ROOT-0123456789abcdef";

    fn store() -> (tempfile::TempDir, Store) {
        let tmp = tempfile::tempdir().unwrap();
        let at = Location {
            data: tmp.path().join("data"),
            cache: tmp.path().join("cache"),
        };
        let store = Store::open(&at).unwrap();
        (tmp, store)
    }

    #[test]
    fn a_database_replaced_right_after_the_open_is_never_written() {
        let (tmp, store) = store();
        let scope = SetupScope::Project(ROOT);
        let path = tmp.path().join("data/roots").join(ROOT).join(DB);
        let db = store
            .setup_with(scope, || {
                for suffix in ["", "-wal", "-shm"] {
                    let mut name = path.clone().into_os_string();
                    name.push(suffix);
                    let _ = std::fs::remove_file(name);
                }
                store.setup(scope).unwrap();
            })
            .unwrap();
        let written = db.approve("p", "d");
        assert!(matches!(written, Err(StoreError::Busy(_))), "{written:?}");
    }

    #[test]
    fn a_writer_during_a_view_query_is_store_changed() {
        let (tmp, store) = store();
        let scope = SetupScope::Project(ROOT);
        store.setup(scope).unwrap().approve("p", "old").unwrap();
        let view = SetupView {
            path: tmp.path().join("data/roots").join(ROOT).join(DB),
        };
        let mut late = None;
        let read = view.read(|c| {
            let old = approval(c, "p")?;
            let writer = store.setup(scope).unwrap();
            writer.approve("p", "new").unwrap();
            late = Some(writer);
            Ok(old)
        });
        let error = read.unwrap_err().to_string();
        assert!(error.contains("(store_changed)"), "{error}");
    }

    /// A locked database is a busy store (exit 2), not a damaged one.
    #[test]
    fn a_busy_view_query_is_store_busy() {
        let (tmp, store) = store();
        store.setup(SetupScope::User).unwrap();
        let view = SetupView {
            path: tmp.path().join("data").join(USER_DIR).join(DB),
        };
        let busy = view.read::<()>(|_| {
            let code = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY);
            Err(rusqlite::Error::SqliteFailure(code, None))
        });
        assert!(matches!(busy, Err(StoreError::Busy(_))), "{busy:?}");
    }

    /// An open can fail for a moment while another process opens or closes the database: the look is
    /// repeated, and only a failure that stays is reported.
    #[test]
    fn a_passing_open_failure_is_looked_at_again() {
        use rusqlite::ffi;
        let (tmp, store) = store();
        store.setup(SetupScope::User).unwrap();
        let view = SetupView {
            path: tmp.path().join("data").join(USER_DIR).join(DB),
        };
        let fail = |code| rusqlite::Error::SqliteFailure(ffi::Error::new(code), None);
        let either = "damaged, not permitted, or in use by another blindhunk process";
        for code in [
            ffi::SQLITE_CANTOPEN,
            ffi::SQLITE_READONLY,
            ffi::SQLITE_READONLY_RECOVERY,
        ] {
            let mut looks = 0;
            let read = view.read(|_| {
                looks += 1;
                if looks < 3 {
                    Err(fail(code))
                } else {
                    Ok(looks)
                }
            });
            assert_eq!(read.map_err(|e| e.to_string()), Ok(3), "{code}");
            let mut looks = 0;
            let error = view.read::<()>(|_| {
                looks += 1;
                Err(fail(code))
            });
            let error = error.unwrap_err().to_string();
            assert!(error.contains(either), "{code}: {error}");
            assert_eq!(looks, 3, "{code}");
        }
        for code in [
            ffi::SQLITE_NOTADB,
            ffi::SQLITE_CORRUPT,
            ffi::SQLITE_PERM,
            ffi::SQLITE_IOERR,
        ] {
            let mut looks = 0;
            let error = view.read::<()>(|_| {
                looks += 1;
                Err(fail(code))
            });
            let error = error.unwrap_err().to_string();
            assert!(!error.contains("in use"), "{code}: {error}");
            assert_eq!(looks, 1, "{code}");
        }
        // The open itself: a database that may not be read fails before any query.
        let chmod = |mode| std::fs::set_permissions(&view.path, Permissions::from_mode(mode));
        chmod(0).unwrap();
        if File::open(&view.path).is_ok() {
            std::io::Write::write_all(
                &mut std::io::stderr(),
                b"NOT-RUN: a file of mode 000 still opens for reading (root?)\n",
            )
            .unwrap();
        } else {
            let error = view.approval("p").unwrap_err().to_string();
            assert!(error.contains(either), "{error}");
        }
        chmod(0o600).unwrap();
    }

    #[test]
    fn the_journal_connection_syncs_fully() {
        let (_tmp, store) = store();
        let db = store.setup(SetupScope::User).unwrap();
        let synchronous: i64 = db
            .conn
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .unwrap();
        assert_eq!(synchronous, 2);
    }

    #[test]
    fn a_lock_file_replaced_while_it_is_taken_is_taken_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOCK);
        let mut tries = 0;
        let held = lock_file(&path, true, || {
            tries += 1;
            if tries == 1 {
                std::fs::remove_file(&path).unwrap();
            }
        })
        .unwrap()
        .unwrap();
        let meta = held.metadata().unwrap();
        assert_eq!(
            (tries, (meta.dev(), meta.ino())),
            (2, file_id(&path).unwrap())
        );
        assert!(matches!(
            lock_file(&path, false, || ()),
            Err(StoreError::Busy(_))
        ));
        assert!(
            lock_file(&dir.path().join("none"), false, || ())
                .unwrap()
                .is_none()
        );
    }
}
