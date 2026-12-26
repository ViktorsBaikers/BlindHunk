//! `export.v1`: a sanitized JSON archive of private run history.
//!
//! Only run manifests, task-start digests and runtime observations leave the store. The per-store
//! key, cache payloads, canonical root paths and the host paths of a mounted model never do, and
//! every string passes through the history redaction again.
//!
//! No file digest leaves as the plain BLAKE3, which anyone could confirm for a guessable file such
//! as `.env`: a task-start entry `digest`, every `digest`, `key` and `policy`/`requirements`
//! class identity of a run's component proofs, and the two file digests of an observation, is
//! `BLAKE3-keyed(store key, "task-start\0" || stored value)` in hex. Equal values stay equal, but
//! can be checked only with the key.

use super::redact::{redact_argv, redact_json};
use super::{
    Location, RootError, StoreError, db_err, discover_in, observations, open_readonly, select,
};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{Value, json};
use std::io::ErrorKind;
use std::path::Path;

pub const SCHEMA_VERSION: &str = "export.v1";

#[derive(Debug, Serialize)]
pub struct ExportArchive {
    pub schema_version: &'static str,
    pub exported_at: String,
    pub roots: Vec<ExportRoot>,
}

#[derive(Debug, Serialize)]
pub struct ExportRoot {
    pub root_id: String,
    pub root_alias: Option<String>,
    pub runs: Vec<Value>,
    pub task_starts: Vec<Value>,
    pub observations: Vec<Value>,
}

/// Archive of every root, or of the one `selector` (root ID or unique alias) names. Looks only at
/// the data directory and reads only `history.sqlite` files: the cache directory is never listed or
/// opened, so a damaged cache cannot block an export. It creates no store files, though a read-only
/// SQLite open may leave empty `-shm`/`-wal` side files next to a WAL database. A data directory
/// that is a symlink or lacks the marker is a `store_error`, not an empty archive; so is a history
/// that cannot be examined or is no regular file, and a `roots` or `roots/<ROOT_ID>` entry that is
/// not a real directory, unless a root ID names another root.
pub fn export(
    location: &Location,
    selector: Option<&str>,
    exported_at: &str,
) -> Result<ExportArchive, RootError> {
    let discovered = discover_in(location, true, false)?;
    discovered.require_marked()?;
    let mut found = discovered.roots;
    let by_id = found
        .iter()
        .any(|f| selector == Some(f.root.root_id.as_str()));
    if !by_id && !discovered.hidden.is_empty() {
        return Err(StoreError::Store(format!(
            "cannot export: {}, so what it holds would be left out; move it aside, or pass the ID of another root",
            discovered.hidden.join("; ")
        ))
        .into());
    }
    if let Some(selector) = selector {
        found = select(found, selector)?;
    }
    let mut roots = Vec::with_capacity(found.len());
    for f in found {
        let Exported {
            runs,
            task_starts,
            observations,
        } = match &f.data {
            Some(dir) => read_history(&dir.join("history.sqlite"), location)?,
            None => Default::default(),
        };
        roots.push(ExportRoot {
            root_id: f.root.root_id,
            root_alias: f.root.root_alias,
            runs,
            task_starts,
            observations,
        });
    }
    Ok(ExportArchive {
        schema_version: SCHEMA_VERSION,
        exported_at: exported_at.to_owned(),
        roots,
    })
}

/// What one history holds, as it leaves the store.
#[derive(Default)]
struct Exported {
    runs: Vec<Value>,
    task_starts: Vec<Value>,
    observations: Vec<Value>,
}

/// Nothing only while there is no history: one that cannot be examined, or is no regular file,
/// fails, so that an archive never leaves runs out without saying so.
fn read_history(db: &Path, location: &Location) -> Result<Exported, StoreError> {
    let Some(conn) = open_readonly(db)? else {
        return match std::fs::symlink_metadata(db) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Default::default()),
            Err(e) => Err(StoreError::io(db, &e)),
            Ok(_) => Err(StoreError::Store(format!(
                "{}: not a regular file",
                db.display()
            ))),
        };
    };
    Ok(Exported {
        runs: runs(&conn, db, location)?,
        task_starts: task_starts(&conn, db, location)?,
        observations: observed(&conn, db, location)?,
    })
}

fn store_key(location: &Location) -> Result<[u8; 32], StoreError> {
    let path = location.data.join("key");
    std::fs::read(&path)
        .map_err(|e| StoreError::io(&path, &e))?
        .try_into()
        .map_err(|_| StoreError::Store(format!("{} is not a 32-byte key", path.display())))
}

/// Fields that are a file digest, or are hashed from file digests without a key.
const DIGEST_FIELDS: [&str; 6] = [
    "digest",
    "key",
    "policy",
    "requirements",
    "caller_digest",
    "callee_digest",
];

/// Replaces every non-empty string under a digest field with its keyed form (see the module note).
fn rekey_digests(value: &mut Value, key: &[u8; 32]) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|v| rekey_digests(v, key)),
        Value::Object(fields) => {
            for (name, v) in fields {
                match v {
                    Value::String(plain) if DIGEST_FIELDS.contains(&name.as_str()) => {
                        if !plain.is_empty() {
                            let mut h = blake3::Hasher::new_keyed(key);
                            h.update(b"task-start\0").update(plain.as_bytes());
                            *plain = h.finalize().to_hex().to_string();
                        }
                    }
                    v => rekey_digests(v, key),
                }
            }
        }
        _ => {}
    }
}

/// Where a mounted model lay on this host stays in the store (DEC-040 (4)).
fn drop_mount_paths(components: &mut Value) {
    for component in components.as_array_mut().into_iter().flatten() {
        if component["kind"] == "model-mount"
            && let Some(mount) = component.as_object_mut()
        {
            mount.remove("source");
            mount.remove("blob");
        }
    }
}

fn parse(db: &Path, what: &str, id: &str, text: &str) -> Result<Value, StoreError> {
    serde_json::from_str(text)
        .map_err(|e| StoreError::Store(format!("{}: corrupt {what} {id}: {e}", db.display())))
}

/// `{name: string, hash: 64 hex digits}` and nothing else.
fn is_env_hash(v: &Value) -> bool {
    v.as_object().is_some_and(|o| {
        o.len() == 2
            && o.get("name").is_some_and(Value::is_string)
            && o.get("hash")
                .and_then(Value::as_str)
                .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

fn runs(conn: &Connection, db: &Path, location: &Location) -> Result<Vec<Value>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT run_id, worktree_id, session, command, started_at, manifest FROM runs ORDER BY rowid",
        )
        .map_err(|e| db_err(db, e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })
        .map_err(|e| db_err(db, e))?;
    let mut out = Vec::new();
    let mut key = None;
    for row in rows {
        let (run_id, worktree_id, session, command, started_at, manifest) =
            row.map_err(|e| db_err(db, e))?;
        let mut manifest = parse(db, "run record", &run_id, &manifest)?;
        if let Some(components) = manifest.get_mut("components") {
            let key = match key {
                Some(key) => key,
                None => *key.insert(store_key(location)?),
            };
            rekey_digests(components, &key);
            drop_mount_paths(components);
        }
        // Only `{name, hash}` entries are keyed fingerprints; a legacy `[name, value]` pair or a map
        // could hold a raw value, so anything else is dropped.
        match manifest.get_mut("env") {
            Some(Value::Array(env)) => env.retain(is_env_hash),
            Some(other) => *other = Value::Array(Vec::new()),
            None => {}
        }
        if let Some(Value::Array(argv)) = manifest.get_mut("argv") {
            let plain: Vec<String> = argv
                .iter()
                .map(|a| a.as_str().unwrap_or_default().to_owned())
                .collect();
            *argv = redact_argv(&plain).into_iter().map(Value::from).collect();
        }
        let mut run = json!({
            "run_id": run_id,
            "worktree_id": worktree_id,
            "session": session,
            "command": command,
            "started_at": started_at,
            "manifest": manifest,
        });
        redact_json(&mut run);
        out.push(run);
    }
    Ok(out)
}

fn task_starts(
    conn: &Connection,
    db: &Path,
    location: &Location,
) -> Result<Vec<Value>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT task_start_id, worktree_id, captured_at, classification_version, entries \
             FROM task_starts ORDER BY rowid",
        )
        .map_err(|e| db_err(db, e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| db_err(db, e))?;
    let mut out = Vec::new();
    let mut key = None;
    for row in rows {
        let (id, worktree_id, captured_at, classification_version, entries) =
            row.map_err(|e| db_err(db, e))?;
        let mut entries = parse(db, "task-start record", &id, &entries)?;
        let key = match key {
            Some(key) => key,
            None => *key.insert(store_key(location)?),
        };
        rekey_digests(&mut entries, &key);
        let mut ts = json!({
            "task_start_id": id,
            "worktree_id": worktree_id,
            "captured_at": captured_at,
            "classification_version": classification_version,
            "entries": entries,
        });
        redact_json(&mut ts);
        out.push(ts);
    }
    Ok(out)
}

fn observed(conn: &Connection, db: &Path, location: &Location) -> Result<Vec<Value>, StoreError> {
    let rows = observations::read(conn).map_err(|e| db_err(db, e))?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let key = store_key(location)?;
    rows.into_iter()
        .map(|row| {
            let mut row =
                serde_json::to_value(row).map_err(|e| StoreError::Store(e.to_string()))?;
            rekey_digests(&mut row, &key);
            redact_json(&mut row);
            Ok(row)
        })
        .collect()
}
