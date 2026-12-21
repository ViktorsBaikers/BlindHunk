//! User-private store: layout, permissions, migrations, run history and redaction.
pub mod fingerprint;
pub mod history;
pub mod location;
pub mod migrate;
pub mod redact;

pub use history::{History, RunManifest, TaskEntry, TaskStart};
pub use location::Location;

use migrate::{CACHE_MIGRATIONS, MIGRATIONS, Migration, open_db};
use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use std::fs::{DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// 16 lowercase hex characters from the OS RNG.
pub(crate) fn random_hex() -> Result<String, StoreError> {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).map_err(|e| StoreError::Store(format!("OS random failed: {e}")))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Drops group/other access from a pre-existing store file.
pub(crate) fn tighten(path: &Path) -> Result<(), StoreError> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| StoreError::io(path, &e))
}

/// Atomically publishes `content()` at `path` with mode 0600 unless it exists (temp file + hard link);
/// an existing file is tightened to 0600 instead. `content` runs only once creation is decided.
fn create_once(
    path: &Path,
    content: impl FnOnce() -> Result<Vec<u8>, StoreError>,
) -> Result<(), StoreError> {
    if path.exists() {
        return tighten(path);
    }
    let content = content()?;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp-{}", random_hex()?));
    let tmp = path.with_file_name(name);
    let result = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(&content).and_then(|()| f.sync_all()))
        .map_err(|e| StoreError::io(path, &e))
        .and_then(|()| match std::fs::hard_link(&tmp, path) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => tighten(path),
            r => r.map_err(|e| StoreError::io(path, &e)),
        });
    let _ = std::fs::remove_file(&tmp);
    result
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
        for dir in [&location.data, &location.cache] {
            private_dir(dir)?;
            private_dir(&dir.join("roots"))?;
            create_once(&dir.join(MARKER), || Ok(MARKER_CONTENT.to_vec()))?;
        }
        let key_path = location.data.join("key");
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
        let mut conn = open_db(
            &dir.join("history.sqlite"),
            migrations,
            self.options.busy_timeout,
        )?;
        ensure_meta(&mut conn, root_id, alias, root_path)?;
        Ok(History::new(conn, self.key))
    }

    pub fn cache_db(
        &self,
        root_id: &str,
        alias: &str,
        root_path: &Path,
    ) -> Result<Connection, StoreError> {
        let dir = self.root_dir(&self.location.cache, root_id)?;
        let mut conn = open_db(
            &dir.join("cache.sqlite"),
            &CACHE_MIGRATIONS,
            self.options.busy_timeout,
        )?;
        ensure_meta(&mut conn, root_id, alias, root_path)?;
        Ok(conn)
    }
}

/// Writes `root_id`, `root_alias` and the canonical `root_path` only when they differ (no write per open).
fn ensure_meta(
    conn: &mut Connection,
    root_id: &str,
    alias: &str,
    root_path: &Path,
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
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (k, v) in &want {
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            [*k, v.as_str()],
        )?;
    }
    tx.commit()?;
    Ok(())
}
