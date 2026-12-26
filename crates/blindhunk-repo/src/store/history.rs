use super::fingerprint::{EnvHash, env_fingerprint};
use super::migrate::{MIGRATIONS, newer_schema};
use super::redact::{redact_argv, redact_json, redact_url};
use super::{StoreError, random_hex, write_unmoved};
use crate::classify::Class;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Raw run input: argv and env are redacted/hashed inside `History::record_run` before any write.
#[derive(Clone, Debug)]
pub struct RunManifest {
    pub run_id: String,
    pub worktree_id: String,
    pub session: String,
    /// Subcommand name, stored as given.
    pub command: String,
    pub started_at: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Generated component records (keys, proofs); never file content.
    pub components: Vec<serde_json::Value>,
}

#[derive(Serialize)]
struct StoredRun<'a> {
    run_id: &'a str,
    worktree_id: &'a str,
    session: &'a str,
    command: &'a str,
    started_at: &'a str,
    argv: Vec<String>,
    env: Vec<EnvHash>,
    components: &'a [serde_json::Value],
}

/// One captured path: digest, mode and class only, never bytes (INV-006).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskEntry {
    pub path: String,
    pub mode: String,
    pub digest: Option<String>,
    pub incomplete: Option<String>,
    pub class: Class,
    /// The captured bytes are a Git LFS pointer; written only when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lfs: bool,
    /// `linguist-generated` at capture time; written only when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub generated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskStart {
    pub worktree_id: String,
    pub captured_at: String,
    pub classification_version: String,
    pub entries: Vec<TaskEntry>,
}

pub struct History {
    pub(super) conn: Connection,
    path: PathBuf,
    key: [u8; 32],
}

impl History {
    pub(super) fn new(conn: Connection, path: PathBuf, key: [u8; 32]) -> Self {
        Self { conn, path, key }
    }

    /// One write transaction, refused as busy once the database was purged or moved since the open,
    /// and as `schema_newer` once a newer blindhunk stamped it. Every write after the migration
    /// passes here.
    pub(super) fn write<T>(
        &self,
        f: impl FnOnce(&Transaction) -> rusqlite::Result<T>,
    ) -> Result<T, StoreError> {
        let latest = MIGRATIONS.last().map_or(0, |m| m.version);
        let written = write_unmoved(&self.conn, &self.path, StoreError::from, |tx| {
            let found: u32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if found > latest {
                return Ok(Err(found));
            }
            f(tx).map(Ok)
        })?;
        match written {
            Ok(value) => Ok(value),
            Err(found) => {
                // Closing must not move the newer build's log into the database.
                self.conn
                    .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
                Err(newer_schema(&self.path, found, latest))
            }
        }
    }

    pub fn record_run(&self, mut m: RunManifest) -> Result<(), StoreError> {
        m.command = redact_url(&m.command);
        m.components.iter_mut().for_each(redact_json);
        let stored = serde_json::to_string(&StoredRun {
            run_id: &m.run_id,
            worktree_id: &m.worktree_id,
            session: &m.session,
            command: &m.command,
            started_at: &m.started_at,
            argv: redact_argv(&m.argv),
            env: env_fingerprint(&self.key, &m.env).entries,
            components: &m.components,
        })
        .map_err(|e| StoreError::Store(e.to_string()))?;
        self.write(|tx| {
            tx.execute(
                "INSERT INTO runs (run_id, worktree_id, session, command, started_at, manifest) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    m.run_id,
                    m.worktree_id,
                    m.session,
                    m.command,
                    m.started_at,
                    stored
                ],
            )
            .map(drop)
        })
    }

    pub fn record_task_start(&self, ts: TaskStart) -> Result<String, StoreError> {
        let id = format!("BH-TASK-{}", random_hex()?);
        let entries =
            serde_json::to_string(&ts.entries).map_err(|e| StoreError::Store(e.to_string()))?;
        self.write(|tx| {
            tx.execute(
                "INSERT INTO task_starts (task_start_id, worktree_id, captured_at, classification_version, entries) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, ts.worktree_id, ts.captured_at, ts.classification_version, entries],
            )
            .map(drop)
        })?;
        Ok(id)
    }

    pub fn load_task_start(&self, id: &str) -> Result<Option<TaskStart>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT worktree_id, captured_at, classification_version, entries FROM task_starts \
                 WHERE task_start_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?)),
            )
            .optional()?;
        row.map(
            |(worktree_id, captured_at, classification_version, entries)| {
                Ok(TaskStart {
                    worktree_id,
                    captured_at,
                    classification_version,
                    entries: serde_json::from_str(&entries).map_err(|e| {
                        StoreError::Store(format!("corrupt task-start record {id}: {e}"))
                    })?,
                })
            },
        )
        .transpose()
    }

    /// Newest first, for the `unknown_task_start` remedy.
    pub fn recent_task_start_ids(
        &self,
        worktree_id: &str,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT task_start_id FROM task_starts WHERE worktree_id = ?1 ORDER BY rowid DESC LIMIT ?2",
        )?;
        let ids = stmt
            .query_map(
                params![worktree_id, i64::try_from(limit).unwrap_or(i64::MAX)],
                |r| r.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }
}
