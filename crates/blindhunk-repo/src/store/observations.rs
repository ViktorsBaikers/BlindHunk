//! Runtime observations of the run history (schema v2): one row for each observed call pair.

use super::{History, StoreError};
use rusqlite::{Connection, params};
use serde::Serialize;

/// The schema version that brought the table.
const SINCE: u32 = 2;

/// One observed (caller, callee) pair with the digests of both files at the time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Observation {
    pub observation_id: String,
    pub run_id: String,
    pub worktree_id: String,
    pub tier: String,
    pub caller_path: String,
    pub caller_symbol: String,
    pub caller_digest: String,
    pub callee_path: String,
    pub callee_symbol: String,
    pub callee_digest: String,
    pub recorded_at: String,
}

/// Every observation, oldest first; none in a database from before the table, which a reader
/// leaves as it is.
pub(super) fn read(conn: &Connection) -> rusqlite::Result<Vec<Observation>> {
    let version: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version < SINCE {
        return Ok(Vec::new());
    }
    conn.prepare(
        "SELECT observation_id, run_id, worktree_id, tier, caller_path, caller_symbol, \
         caller_digest, callee_path, callee_symbol, callee_digest, recorded_at \
         FROM observations ORDER BY rowid",
    )?
    .query_map([], |r| {
        Ok(Observation {
            observation_id: r.get(0)?,
            run_id: r.get(1)?,
            worktree_id: r.get(2)?,
            tier: r.get(3)?,
            caller_path: r.get(4)?,
            caller_symbol: r.get(5)?,
            caller_digest: r.get(6)?,
            callee_path: r.get(7)?,
            callee_symbol: r.get(8)?,
            callee_digest: r.get(9)?,
            recorded_at: r.get(10)?,
        })
    })?
    .collect()
}

impl History {
    /// Stores the observations in one transaction, all or none. A stored one never changes.
    pub fn record_observations(&self, observations: &[Observation]) -> Result<(), StoreError> {
        self.write(|tx| {
            for o in observations {
                tx.execute(
                    "INSERT INTO observations (observation_id, run_id, worktree_id, tier, \
                     caller_path, caller_symbol, caller_digest, callee_path, callee_symbol, \
                     callee_digest, recorded_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        o.observation_id,
                        o.run_id,
                        o.worktree_id,
                        o.tier,
                        o.caller_path,
                        o.caller_symbol,
                        o.caller_digest,
                        o.callee_path,
                        o.callee_symbol,
                        o.callee_digest,
                        o.recorded_at
                    ],
                )?;
            }
            Ok(())
        })
    }

    /// Every observation, oldest first.
    pub fn observations(&self) -> Result<Vec<Observation>, StoreError> {
        Ok(read(&self.conn)?)
    }
}
