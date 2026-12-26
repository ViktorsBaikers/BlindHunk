//! User-private store: layout, permissions, migrations, run history and redaction.
pub mod export;
pub mod fingerprint;
pub mod history;
pub mod location;
pub mod migrate;
pub mod observations;
pub mod purge;
pub mod readonly;
pub mod redact;
pub mod setup;

pub use history::{History, RunManifest, TaskEntry, TaskStart};
pub use location::Location;

use crate::cache::maintenance::RootRef;
use migrate::{CACHE_MIGRATIONS, MIGRATIONS, Migration, open_db};
use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior, ffi};
use std::collections::BTreeMap;
use std::ffi::c_int;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How the refusal of an alias selector starts: the way out of it is a root ID.
pub const ALIAS_REFUSED: &str = "cannot select by the alias";
const MARKER: &str = ".blindhunk-store";
const MARKER_CONTENT: &[u8] = b"blindhunk-store v1\n";

#[derive(Debug)]
pub enum StoreError {
    /// `store_error`: exit 3.
    Store(String),
    /// `store_busy`: exit 2, retryable.
    Busy(String),
}

impl StoreError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Store(_) => "store_error",
            Self::Busy(_) => "store_busy",
        }
    }

    /// What tells one `store_error` from another, where a caller has to.
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Store(m) if m.ends_with(migrate::NEWER_SCHEMA_END) => Some("schema_newer"),
            _ => None,
        }
    }

    pub(crate) fn io(path: &Path, e: &std::io::Error) -> Self {
        Self::Store(format!("{}: {e}", path.display()))
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Store(m) | Self::Busy(m)) = self;
        f.write_str(m)
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        match e.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Self::Busy(
                "the store is locked by another blindhunk process; retry when it finishes".into(),
            ),
            _ => Self::Store(e.to_string()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct StoreOptions {
    pub busy_timeout: Duration,
    /// Replaces the history migration list so tests exercise open, backup, migrate and error mapping.
    #[cfg(feature = "test-hooks")]
    pub migrations: Option<Vec<Migration>>,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            busy_timeout: Duration::from_secs(5),
            #[cfg(feature = "test-hooks")]
            migrations: None,
        }
    }
}

pub struct Store {
    location: Location,
    key: [u8; 32],
    options: StoreOptions,
}

/// Creates `dir` (and parents) as 0700 and tightens it when it already exists.
fn private_dir(dir: &Path) -> Result<(), StoreError> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .and_then(|()| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)))
        .map_err(|e| StoreError::io(dir, &e))
}

/// Refuses a link or another type in the place of the store file `path`: following it would change
/// the mode of a file outside the store.
fn refuse_unfit(path: &Path) -> Result<(), StoreError> {
    let what = match std::fs::symlink_metadata(path) {
        Ok(at) if at.is_symlink() => "a symlink",
        Ok(at) if !at.is_file() => "not a regular file",
        _ => return Ok(()),
    };
    // A new key would end the reuse of the cached results, so a linked one is brought back.
    let back =
        path.ends_with("key") && path.is_symlink() && path.metadata().is_ok_and(|to| to.is_file());
    let way = if back {
        "replace the link with the file that it leads to"
    } else {
        "move it aside"
    };
    Err(StoreError::Store(format!(
        "{} is {what}; {way}",
        path.display()
    )))
}

/// 16 lowercase hex characters from the OS RNG.
pub fn random_hex() -> Result<String, StoreError> {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).map_err(|e| StoreError::Store(format!("OS random failed: {e}")))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Drops group/other access from a pre-existing store file.
pub(crate) fn tighten(path: &Path) -> Result<(), StoreError> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| StoreError::io(path, &e))
}

/// Creates `path` with `content` at mode 0600 without ever replacing a file: a 0600 temp file in the
/// same directory, `sync_all`, then `hard_link` to the final name (`AlreadyExists` when it exists, a
/// dangling symlink included), then the temp is unlinked. A reader never sees a partial file.
/// Where hard links are unsupported (FAT/exFAT, CIFS, some FUSE) it falls back to an exclusive create
/// of `path` itself, written in place and removed again if the write fails: still never an overwrite,
/// but a reader can see a partial file while it is written.
pub fn publish_new(path: &Path, content: &[u8]) -> std::io::Result<()> {
    publish_with(path, content, |from, to| std::fs::hard_link(from, to))
}

/// `link(2)` failures that mean the filesystem cannot hard-link, not that the name is taken.
fn link_unsupported(e: &std::io::Error) -> bool {
    e.kind() == ErrorKind::Unsupported
        || e.raw_os_error()
            .is_some_and(|c| c == libc::EPERM || c == libc::ENOTSUP || c == libc::EOPNOTSUPP)
}

/// `publish_new` with the hard-link step injectable, so a filesystem without links can be simulated.
fn publish_with(
    path: &Path,
    content: &[u8],
    link: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".tmp-{}",
        random_hex().map_err(std::io::Error::other)?
    ));
    let tmp = path.with_file_name(name);
    let result = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(content).and_then(|()| f.sync_all()))
        .map(|()| link(&tmp, path));
    let _ = std::fs::remove_file(&tmp);
    match result {
        Ok(Err(e)) if link_unsupported(&e) => {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            let written = f.write_all(content).and_then(|()| f.sync_all());
            if written.is_err() {
                drop(f);
                let _ = std::fs::remove_file(path);
            }
            written
        }
        Ok(linked) => linked,
        Err(e) => Err(e),
    }
}

/// Publishes `content()` at `path` with mode 0600 unless it exists; an existing file is tightened
/// to 0600 instead. `content` runs only once creation is decided.
fn create_once(
    path: &Path,
    content: impl FnOnce() -> Result<Vec<u8>, StoreError>,
) -> Result<(), StoreError> {
    if path.exists() {
        return tighten(path);
    }
    match publish_new(path, &content()?) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => tighten(path),
        r => r.map_err(|e| StoreError::io(path, &e)),
    }
}

fn valid_root_id(id: &str) -> bool {
    id.strip_prefix("BH-ROOT-")
        .is_some_and(|h| h.len() == 16 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

impl Store {
    pub fn open(location: &Location) -> Result<Self, StoreError> {
        Self::open_with(location, StoreOptions::default())
    }

    pub fn open_with(location: &Location, options: StoreOptions) -> Result<Self, StoreError> {
        let key_path = location.data.join("key");
        Self::refuse_unfit_files(location)?;
        for dir in [&location.data, &location.cache] {
            private_dir(dir)?;
            private_dir(&dir.join("roots"))?;
            create_once(&dir.join(MARKER), || Ok(MARKER_CONTENT.to_vec()))?;
        }
        create_once(&key_path, || {
            let mut fresh = [0u8; 32];
            getrandom::fill(&mut fresh)
                .map_err(|e| StoreError::Store(format!("OS random failed: {e}")))?;
            Ok(fresh.to_vec())
        })?;
        let key = std::fs::read(&key_path)
            .map_err(|e| StoreError::io(&key_path, &e))?
            .try_into()
            .map_err(|_| {
                StoreError::Store(format!("{} is not a 32-byte key", key_path.display()))
            })?;
        Ok(Self {
            location: location.clone(),
            key,
            options,
        })
    }

    /// What [`Store::open`] refuses before it changes anything: a link or another type in the
    /// place of the key or of a marker file.
    pub fn refuse_unfit_files(location: &Location) -> Result<(), StoreError> {
        let markers = [&location.data, &location.cache].map(|dir| dir.join(MARKER));
        let key = location.data.join("key");
        markers
            .iter()
            .chain([&key])
            .try_for_each(|path| refuse_unfit(path))
    }

    /// The per-store key for `env_fingerprint`; never exported.
    pub fn key(&self) -> &[u8; 32] {
        &self.key
    }

    fn root_dir(&self, base: &Path, root_id: &str) -> Result<PathBuf, StoreError> {
        if !valid_root_id(root_id) {
            return Err(StoreError::Store(format!(
                "invalid root id {root_id:?}; expected BH-ROOT-<16 hex>"
            )));
        }
        let dir = base.join("roots").join(root_id);
        private_dir(&dir)?;
        Ok(dir)
    }

    pub fn history(
        &self,
        root_id: &str,
        alias: &str,
        root_path: &Path,
    ) -> Result<History, StoreError> {
        let dir = self.root_dir(&self.location.data, root_id)?;
        #[cfg(feature = "test-hooks")]
        let migrations: &[Migration] = self.options.migrations.as_deref().unwrap_or(&MIGRATIONS);
        #[cfg(not(feature = "test-hooks"))]
        let migrations: &[Migration] = &MIGRATIONS;
        let conn = open_db(
            &dir.join("history.sqlite"),
            migrations,
            self.options.busy_timeout,
        )?;
        let history = History::new(conn, dir.join("history.sqlite"), self.key);
        ensure_meta(&history.conn, root_id, alias, root_path, |put| {
            history.write(put)
        })?;
        Ok(history)
    }

    pub fn cache_db(
        &self,
        root_id: &str,
        alias: &str,
        root_path: &Path,
    ) -> Result<Connection, StoreError> {
        let dir = self.root_dir(&self.location.cache, root_id)?;
        let conn = open_db(
            &dir.join("cache.sqlite"),
            &CACHE_MIGRATIONS,
            self.options.busy_timeout,
        )?;
        ensure_meta(&conn, root_id, alias, root_path, |put| {
            let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
            put(&tx)?;
            Ok(tx.commit()?)
        })?;
        Ok(conn)
    }
}

/// Writes `root_id`, `root_alias` and the canonical `root_path` only when they differ (no write per open).
fn ensure_meta(
    conn: &Connection,
    root_id: &str,
    alias: &str,
    root_path: &Path,
    write: impl FnOnce(&dyn Fn(&Transaction) -> rusqlite::Result<()>) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    let want = [
        ("root_id", root_id.to_string()),
        ("root_alias", alias.to_string()),
        ("root_path", root_path.to_string_lossy().into_owned()),
    ];
    let mut current = Vec::new();
    let mut stmt = conn.prepare("SELECT key, value FROM meta ORDER BY key")?;
    for r in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        current.push(r?);
    }
    drop(stmt);
    if want
        .iter()
        .all(|(k, v)| current.iter().any(|(ck, cv)| ck == k && cv == v))
    {
        return Ok(());
    }
    write(&|tx| {
        for (k, v) in &want {
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                [*k, v.as_str()],
            )?;
        }
        Ok(())
    })
}

/// A root selector that names no root or several; the roots are listed so the caller can show them.
#[derive(Debug)]
pub enum RootError {
    Store(StoreError),
    NoRoot {
        selector: String,
        known: Vec<RootRef>,
    },
    Ambiguous {
        selector: String,
        roots: Vec<RootRef>,
    },
}

impl std::fmt::Display for RootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(e) => e.fmt(f),
            Self::NoRoot { selector, .. } => write!(f, "no root matches `{selector}`"),
            Self::Ambiguous { selector, roots } => write!(
                f,
                "the alias `{selector}` names {} roots; pass a full root ID",
                roots.len()
            ),
        }
    }
}

impl std::error::Error for RootError {}

impl From<StoreError> for RootError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<rusqlite::Error> for RootError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Store(e.into())
    }
}

/// A root with the directories it owns under each marked store directory.
pub(crate) struct Found {
    pub root: RootRef,
    pub data: Option<PathBuf>,
    pub cache: Option<PathBuf>,
    /// A database that may hold the alias could not be read: the alias is not known.
    alias_unread: bool,
    /// Each database that could not be read, with why.
    unread: Vec<String>,
    /// Every alias a database of this root records.
    aliases: Vec<String>,
}

/// A store directory blindhunk will not enter, and why.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Unmarked {
    pub path: String,
    pub reason: &'static str,
}

pub(crate) struct Discovered {
    pub roots: Vec<Found>,
    /// Directories an interrupted purge left behind (no marker, only empty `roots/<id>` and `user`),
    /// deepest first: a rerun removes them.
    pub leftovers: Vec<PathBuf>,
    /// Existing store directories that are not a real directory with a valid marker: never entered.
    pub unmarked: Vec<Unmarked>,
    /// `roots` and `roots/<ROOT_ID>` entries of marked store directories that are not a real
    /// directory, each with why: never entered, so what they record is not known.
    pub hidden: Vec<String>,
}

impl Discovered {
    /// A `store_error` naming every directory that is not ours: an export or purge on a store it
    /// cannot read would silently do nothing.
    pub(crate) fn require_marked(&self) -> Result<(), StoreError> {
        if self.unmarked.is_empty() {
            return Ok(());
        }
        let list: Vec<String> = self
            .unmarked
            .iter()
            .map(|u| format!("`{}` {}", u.path, u.reason))
            .collect();
        Err(StoreError::Store(format!(
            "cannot read the store: {}; fix BLINDHUNK_HOME or the named path (a symlinked store directory is never followed)",
            list.join("; ")
        )))
    }
}

/// Why `dir` is not a store directory of ours; `None` for a real directory (not a symlink) holding a
/// regular, non-symlink marker file with the exact marker content.
fn unmarked_reason(dir: &Path) -> Option<&'static str> {
    let kind = |p: &Path| std::fs::symlink_metadata(p).ok();
    let Some(md) = kind(dir) else {
        return Some("cannot be read");
    };
    if md.is_symlink() {
        return Some("is a symlink");
    }
    if !md.is_dir() {
        return Some("is not a directory");
    }
    let marker = dir.join(MARKER);
    // A marker that cannot be examined or read says nothing about what it holds.
    match std::fs::symlink_metadata(&marker) {
        Err(e) if e.kind() == ErrorKind::NotFound => Some("has no .blindhunk-store marker"),
        Err(_) => Some("cannot be read"),
        Ok(m) if !m.is_file() => Some("has a .blindhunk-store marker that is not a regular file"),
        Ok(_) => match std::fs::read(&marker) {
            Ok(content) if content == MARKER_CONTENT => None,
            Ok(_) => Some("has a .blindhunk-store marker with other content"),
            Err(_) => Some("cannot be read"),
        },
    }
}

/// `dir`, its empty `roots/<id>` directories and an empty `user` when a purge was interrupted after it
/// deleted every file, marker included; `None` when anything else is there (files, symlinks, other
/// names). The runner's crash journal and the config directory, real `journal` and `config` directories
/// in the data directory, are not anything else: they are never listed, and then neither is `dir`,
/// which holds them.
fn leftover_dirs(dir: &Path, data: bool) -> Option<Vec<PathBuf>> {
    let real = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    if !real(dir) || std::fs::symlink_metadata(dir.join(MARKER)).is_ok() {
        return None;
    }
    let roots = dir.join("roots");
    let mut out = Vec::new();
    let mut kept = false;
    for e in std::fs::read_dir(dir).ok()? {
        let name = e.ok()?.file_name();
        let path = dir.join(&name);
        if data && (name == "journal" || name == "config") && real(&path) {
            kept = true;
        } else if data && name == "user" && real(&path) {
            if std::fs::read_dir(&path).ok()?.next().is_some() {
                return None;
            }
            out.push(path);
        } else if name != "roots" {
            return None;
        }
    }
    if real(&roots) {
        for e in std::fs::read_dir(&roots).ok()? {
            let e = e.ok()?;
            let id = e.file_name().into_string().ok()?;
            if !valid_root_id(&id) || !e.file_type().ok()?.is_dir() {
                return None;
            }
            if std::fs::read_dir(e.path()).ok()?.next().is_some() {
                return None;
            }
            out.push(e.path());
        }
        out.push(roots);
    } else if std::fs::symlink_metadata(&roots).is_ok() {
        return None;
    }
    if !kept {
        out.push(dir.to_path_buf());
    }
    Some(out)
}

pub(crate) fn marked(dir: &Path) -> bool {
    unmarked_reason(dir).is_none()
}

/// `roots/<ROOT_ID>` directories of a marked store directory; symlinks and odd names are skipped.
fn list_roots(base: &Path) -> Result<Vec<(String, PathBuf)>, StoreError> {
    let entries = root_entries(base)?.into_iter();
    Ok(entries
        .filter_map(|(id, path, dir)| dir.then_some((id, path)))
        .collect())
}

/// The `roots/<ROOT_ID>` entries of a marked store directory, each with whether it is a real
/// directory; none while `roots` itself is not one, and odd names are skipped.
fn root_entries(base: &Path) -> Result<Vec<(String, PathBuf, bool)>, StoreError> {
    let roots = base.join("roots");
    if !std::fs::symlink_metadata(&roots).is_ok_and(|m| m.is_dir()) {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for e in std::fs::read_dir(&roots).map_err(|e| StoreError::io(&roots, &e))? {
        let e = e.map_err(|e| StoreError::io(&roots, &e))?;
        let Ok(id) = e.file_name().into_string() else {
            continue;
        };
        if valid_root_id(&id) {
            out.push((id, e.path(), e.file_type().is_ok_and(|t| t.is_dir())));
        }
    }
    Ok(out)
}

/// Names the database in a store error; a busy error passes through.
pub(crate) fn db_err(db: &Path, e: rusqlite::Error) -> StoreError {
    match StoreError::from(e) {
        StoreError::Store(m) => StoreError::Store(format!("{}: {m}", db.display())),
        busy => busy,
    }
}

/// Whether the file that `conn` holds open is no longer the one at its path: renamed, replaced or
/// unlinked. Not being able to ask counts as moved.
fn has_moved(conn: &Connection) -> bool {
    let mut moved: c_int = 1;
    // SAFETY: the handle lives while `conn` is borrowed, `main` is NUL-terminated, and this file
    // control writes one `int` through the pointer.
    let asked = unsafe {
        ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_HAS_MOVED,
            (&raw mut moved).cast(),
        )
    };
    asked != ffi::SQLITE_OK || moved != 0
}

/// One write transaction on the database at `path`, refused as busy when `conn` no longer holds that
/// file: a purge unlinks only while it holds the write lock, so nothing is written to an unlinked one.
fn write_unmoved<T>(
    conn: &Connection,
    path: &Path,
    failed: impl Fn(rusqlite::Error) -> StoreError,
    statements: impl FnOnce(&Transaction) -> rusqlite::Result<T>,
) -> Result<T, StoreError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).map_err(&failed)?;
    if has_moved(conn) {
        return Err(StoreError::Busy(format!(
            "{} was removed by another blindhunk process; retry when it finishes",
            path.display()
        )));
    }
    let value = statements(&tx).map_err(&failed)?;
    tx.commit().map_err(&failed)?;
    Ok(value)
}

/// `db` below its resolved parent directory, for an open with `SQLITE_OPEN_NOFOLLOW`, which refuses
/// a symlink anywhere in the path: a symlinked parent is followed, the database itself never.
fn below_real_parent(db: &Path) -> std::io::Result<PathBuf> {
    match (db.parent(), db.file_name()) {
        (Some(parent), Some(name)) => Ok(parent.canonicalize()?.join(name)),
        _ => Err(ErrorKind::InvalidInput.into()),
    }
}

/// Opens a database file read-only without following a symlink; `None` for anything but a regular file.
pub(crate) fn open_readonly(db: &Path) -> Result<Option<Connection>, StoreError> {
    if !std::fs::symlink_metadata(db).is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }
    let real = below_real_parent(db).map_err(|e| StoreError::io(db, &e))?;
    let conn = Connection::open_with_flags(
        real,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| db_err(db, e))?;
    conn.busy_timeout(StoreOptions::default().busy_timeout)
        .map_err(|e| db_err(db, e))?;
    Ok(Some(conn))
}

/// The rows of the `meta` table; none for a database that was never migrated.
fn meta_rows(conn: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    let tables: i64 = conn.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))?;
    if tables == 0 {
        return Ok(Vec::new());
    }
    conn.prepare("SELECT key, value FROM meta")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

/// `(root_alias, root_path)`.
type Meta = (Option<String>, Option<String>);

/// From a database `meta` table, `None`s when there is no database or it holds none. The inner
/// error names a database that cannot be examined, opened or read, and why; busy fails.
fn read_meta(db: &Path) -> Result<Result<Meta, String>, StoreError> {
    let tolerate = |e: StoreError| match e {
        busy @ StoreError::Busy(_) => Err(busy),
        StoreError::Store(cause) => Ok(Err(cause)),
    };
    let irregular = || Ok(Err(format!("{}: not a regular file", db.display())));
    match std::fs::symlink_metadata(db) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Ok((None, None))),
        Err(e) => return tolerate(StoreError::io(db, &e)),
        Ok(_) => {}
    }
    let conn = match open_readonly(db) {
        Ok(Some(c)) => c,
        Ok(None) => return irregular(),
        Err(e) => return tolerate(e),
    };
    match meta_rows(&conn) {
        Ok(rows) => {
            let get = |k: &str| {
                rows.iter()
                    .find(|(key, _)| key == k)
                    .map(|(_, v)| v.clone())
            };
            Ok(Ok((get("root_alias"), get("root_path"))))
        }
        Err(e) => tolerate(db_err(db, e)),
    }
}

/// Every root under a marked data or cache directory, in ID order, without creating anything.
pub(crate) fn discover(location: &Location) -> Result<Discovered, StoreError> {
    discover_in(location, true, true)
}

/// `discover` limited to the data and/or cache directory; the other is never looked at.
pub(crate) fn discover_in(
    location: &Location,
    data: bool,
    cache: bool,
) -> Result<Discovered, StoreError> {
    let mut by_id: BTreeMap<String, Found> = BTreeMap::new();
    let mut unmarked = Vec::new();
    let mut leftovers = Vec::new();
    let mut hidden = Vec::new();
    for (base, is_data) in [(&location.data, true), (&location.cache, false)] {
        if is_data && !data || !is_data && !cache {
            continue;
        }
        match std::fs::symlink_metadata(base) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(StoreError::io(base, &e)),
            Ok(_) => {}
        }
        if let Some(reason) = unmarked_reason(base) {
            if let Some(dirs) = leftover_dirs(base, is_data) {
                leftovers.extend(dirs);
                continue;
            }
            unmarked.push(Unmarked {
                path: base.to_string_lossy().into_owned(),
                reason,
            });
            continue;
        }
        let not_entered = |p: &Path| format!("`{}` is not a real directory", p.display());
        let roots = base.join("roots");
        match std::fs::symlink_metadata(&roots) {
            Ok(m) if !m.is_dir() => hidden.push(not_entered(&roots)),
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(StoreError::io(&roots, &e));
            }
            _ => {}
        }
        for (id, dir, real) in root_entries(base)? {
            if !real {
                hidden.push(not_entered(&dir));
                continue;
            }
            let found = by_id.entry(id.clone()).or_insert_with(|| Found {
                root: RootRef {
                    root_id: id,
                    root_alias: None,
                    root_path: None,
                },
                data: None,
                cache: None,
                alias_unread: false,
                unread: Vec::new(),
                aliases: Vec::new(),
            });
            if is_data {
                found.data = Some(dir);
            } else {
                found.cache = Some(dir);
            }
        }
    }
    for found in by_id.values_mut() {
        let dbs = [
            found.data.as_ref().map(|d| d.join("history.sqlite")),
            found.cache.as_ref().map(|d| d.join("cache.sqlite")),
        ];
        for db in dbs.into_iter().flatten() {
            match read_meta(&db)? {
                Ok((alias, path)) => {
                    found.aliases.extend(alias.clone());
                    found.root.root_alias = found.root.root_alias.take().or(alias);
                    found.root.root_path = found.root.root_path.take().or(path);
                }
                // The history's alias stands before the cache's, which may be another one.
                Err(cause) => {
                    found.alias_unread |= found.root.root_alias.is_none();
                    found.unread.push(cause);
                }
            }
        }
    }
    Ok(Discovered {
        roots: by_id.into_values().collect(),
        leftovers,
        unmarked,
        hidden,
    })
}

/// Keeps the root `selector` names: an exact root ID, else a unique alias. While the alias of a root
/// cannot be read, it may be that one, and no alias is selected (DEC-041). For export and the cache
/// commands.
pub(crate) fn select(found: Vec<Found>, selector: &str) -> Result<Vec<Found>, RootError> {
    pick(found, selector, None)
}

/// `select` for `data purge`, which cannot be undone: an alias selects a root only when every other
/// stored root is known to have another one. `hidden` is `Discovered::hidden` (DEC-041).
pub(crate) fn select_for_purge(
    found: Vec<Found>,
    hidden: Vec<String>,
    selector: &str,
) -> Result<Vec<Found>, RootError> {
    pick(found, selector, Some(hidden))
}

fn pick(
    found: Vec<Found>,
    selector: &str,
    purge: Option<Vec<String>>,
) -> Result<Vec<Found>, RootError> {
    if found.iter().any(|f| f.root.root_id == selector) {
        return Ok(found
            .into_iter()
            .filter(|f| f.root.root_id == selector)
            .collect());
    }
    let shown = |f: &Found| f.root.root_alias.as_deref() == Some(selector);
    let records = |f: &Found| f.aliases.iter().any(|a| a == selector);
    let strict = purge.is_some();
    let mut doubts = purge.unwrap_or_default();
    for f in &found {
        let id = &f.root.root_id;
        // A purge also asks every database of the other roots: any may record this alias.
        if f.alias_unread || (strict && !shown(f) && !f.unread.is_empty()) {
            doubts.push(format!(
                "the alias of root {id} cannot be read ({})",
                f.unread.join("; ")
            ));
        } else if strict && f.aliases.is_empty() {
            doubts.push(format!("root {id} has no recorded alias"));
        }
    }
    // A root ID that no root has, and that is no alias either, is answered as before.
    let may_be_alias = !valid_root_id(selector) || found.iter().any(records);
    if !doubts.is_empty() && may_be_alias {
        return Err(StoreError::Store(format!(
            "{ALIAS_REFUSED} `{}`: {}, so it may not name one root alone; pass a root ID",
            selector.escape_debug(),
            doubts.join("; ")
        ))
        .into());
    }
    let refs = |all: &[Found]| all.iter().map(|f| f.root.clone()).collect::<Vec<_>>();
    if !found.iter().any(shown) {
        return Err(RootError::NoRoot {
            selector: selector.to_owned(),
            known: refs(&found),
        });
    }
    // Export and the cache commands read one database a root, so there this is the shown alias.
    let hit: Vec<Found> = found.into_iter().filter(records).collect();
    match hit.len() {
        1 => Ok(hit),
        _ => Err(RootError::Ambiguous {
            selector: selector.to_owned(),
            roots: refs(&hit),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Error;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn publish_falls_back_when_the_filesystem_cannot_hard_link() {
        for code in [libc::EPERM, libc::ENOTSUP, libc::EOPNOTSUPP] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("out.json");
            publish_with(&path, b"body", |_, _| Err(Error::from_raw_os_error(code))).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"body", "errno {code}");
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            assert_eq!(names(dir.path()), ["out.json"], "no temp file is left");
        }
    }

    #[test]
    fn fallback_never_replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.json");
        std::fs::write(&path, b"old").unwrap();
        let e = publish_with(&path, b"new", |_, _| {
            Err(Error::from_raw_os_error(libc::EPERM))
        })
        .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        // A dangling symlink holds the name too.
        let link = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
        let e = publish_with(&link, b"new", |_, _| {
            Err(Error::from_raw_os_error(libc::EPERM))
        })
        .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::AlreadyExists);
        assert!(!dir.path().join("gone").exists());
    }

    #[test]
    fn other_link_errors_do_not_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.json");
        let e = publish_with(&path, b"body", |_, _| {
            Err(Error::from_raw_os_error(libc::EIO))
        })
        .unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EIO));
        assert_eq!(names(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn publish_refuses_an_existing_name_with_real_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.json");
        publish_new(&path, b"first").unwrap();
        let e = publish_new(&path, b"second").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        assert_eq!(names(dir.path()), ["out.json"]);
    }

    #[test]
    fn publish_new_refuses_an_existing_file_and_a_dangling_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.json");
        std::fs::write(&file, b"keep").unwrap();
        let e = publish_new(&file, b"new").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&file).unwrap(), b"keep");

        let target = dir.path().join("target.json");
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let e = publish_new(&link, b"new").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::AlreadyExists);
        assert!(!target.exists(), "a symlink is never written through");
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(names(dir.path()), ["file.json", "link.json"]);
    }
}
