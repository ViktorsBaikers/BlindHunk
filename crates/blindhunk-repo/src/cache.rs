//! Component cache: declarations, REQ-008 keys, lookup, put and dependency proofs.
//!
//! A result is reused only on exact key equality. Whatever cannot be proved (undeclared
//! dependencies, opaque files) refuses reuse instead of guessing.

pub mod maintenance;

use crate::classify::{Class, Pattern, classify};
use crate::record::{
    ComparisonStatus, IncompleteReason, Mode, SelectionMode, Side, SnapshotRecord,
};
use crate::snapshot::Snapshot;
use crate::snapshot::select::in_scope;
use crate::store::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use std::fmt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Named in an `identity_unavailable` refusal when `--paths` hides the `unknown`-class files that
/// REQ-008 keys.
pub const UNSCOPED_UNKNOWN: &str = "<unknown-class files outside --paths>";

const KEY_SCHEMA: &str = "blindhunk.cache.key.v1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dep {
    /// Files of `class` whose path matches `glob` (`classify::Pattern` syntax).
    Class { class: Class, glob: String },
    /// One exact workspace-relative path, whatever its class.
    Path(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Deps {
    Declared(Vec<Dep>),
    /// Never reused.
    Undeclared,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Component {
    pub kind: String,
    pub version: u32,
    pub deps: Deps,
}

/// Everything a key needs that is not in the snapshot. `policy` and `requirements` are the digests
/// the caller resolved as effective for the component (DEC-023): a byte change in a policy file
/// must not touch components that do not declare the `policy` class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyInputs {
    pub runner_version: String,
    pub analyzer_version: String,
    pub command_template: String,
    pub env_fingerprint: String,
    pub policy: String,
    pub requirements: String,
    pub seed: u64,
    pub coverage_mapping: String,
    /// `(role, path)` of every input the component read through a variant overlay.
    pub variant_binding: Vec<(String, String)>,
}

/// One file as a snapshot side saw it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Tuple {
    pub side: Side,
    pub path: String,
    pub mode: String,
    pub digest: String,
}

/// The snapshot's inclusion rules: they decide which files can be in a key at all.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Inclusion {
    pub untracked: bool,
    pub paths: Vec<String>,
    pub ignored: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ComponentId {
    pub kind: String,
    pub version: u32,
}

/// The canonical-JSON preimage of a key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeyMaterial {
    pub schema: &'static str,
    pub component: ComponentId,
    pub runner_version: String,
    pub analyzer_version: String,
    pub command_template: String,
    pub env_fingerprint: String,
    pub platform: String,
    /// How files were assigned their classes: another version can move a file between classes.
    pub classification_version: String,
    pub policy: String,
    pub requirements: String,
    pub seed: u64,
    pub coverage_mapping: String,
    pub variant_binding: Vec<(String, String)>,
    pub selection: SelectionMode,
    pub inclusion: Inclusion,
    pub comparison: bool,
    pub matched: Vec<Tuple>,
    pub unknown: Vec<Tuple>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheKey {
    id: String,
    pub material: KeyMaterial,
}

impl CacheKey {
    pub fn as_str(&self) -> &str {
        &self.id
    }
}

/// Why a component cannot be reused at all, however the cache looks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    Undeclared,
    IdentityUnavailable {
        paths: Vec<String>,
    },
    /// A `Dep::Path` that is not a normalised workspace-relative path.
    InvalidDependency(String),
}

impl Refusal {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Undeclared => "undeclared",
            Self::IdentityUnavailable { .. } => "identity_unavailable",
            Self::InvalidDependency(_) => "invalid_dependency",
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Undeclared => f.write_str("undeclared: the component declares no dependencies"),
            Self::InvalidDependency(p) => write!(
                f,
                "invalid_dependency: `{p}` is not a normalised workspace-relative path"
            ),
            Self::IdentityUnavailable { paths } => write!(
                f,
                "identity_unavailable: no content identity for {}",
                paths.join(", ")
            ),
        }
    }
}

impl std::error::Error for Refusal {}

fn matches_dep(deps: &[Dep], path: &str) -> bool {
    let class = classify(path);
    deps.iter().any(|d| match d {
        Dep::Path(p) => p == path,
        Dep::Class { class: c, glob } => *c == class && Pattern::new(glob).matches(path),
    })
}

fn side_rank(side: Side) -> u8 {
    match side {
        Side::Base => 0,
        Side::Head => 1,
    }
}

fn sorted(mut tuples: Vec<Tuple>) -> Vec<Tuple> {
    tuples.sort_by(|a, b| {
        (side_rank(a.side), a.path.as_bytes(), &a.mode, &a.digest).cmp(&(
            side_rank(b.side),
            b.path.as_bytes(),
            &b.mode,
            &b.digest,
        ))
    });
    tuples.dedup();
    tuples
}

/// A path is normalised when it is workspace-relative with no `.`, `..` or empty segment.
fn normalised(path: &str) -> bool {
    !path.is_empty() && path.split('/').all(|s| !matches!(s, "" | "." | ".."))
}

/// The literal directory or file prefix of a rooted glob; `None` for a glob that can match at any
/// depth.
fn glob_prefix(glob: &str) -> Option<String> {
    let rooted = glob.strip_prefix('/')?;
    let literal: Vec<&str> = rooted
        .split('/')
        .take_while(|s| !s.contains(['*', '?']))
        .collect();
    Some(literal.join("/"))
}

/// What `deps` name that the snapshot's `--paths` scope leaves out.
fn uncovered(deps: &[Dep], scope: &[String]) -> Vec<String> {
    if scope.is_empty() {
        return vec![];
    }
    let mut out: Vec<String> = deps
        .iter()
        .filter_map(|d| match d {
            Dep::Path(p) => (!in_scope(scope, p)).then(|| p.clone()),
            Dep::Class { glob, .. } => {
                let covered =
                    glob_prefix(glob).is_some_and(|p| !p.is_empty() && in_scope(scope, &p));
                (!covered).then(|| glob.clone())
            }
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Declared dependencies that match a file the snapshot lists but never reads: ignored files and
/// directories (listed with `--directory`, so a trailing `/` marks a whole subtree) and, unless they
/// are included, untracked files. `opaque` lists the gitlinks and nested repositories of both sides
/// (no trailing `/`): their contents are never read, so a dependency reaching below one is unseen
/// too, a prefix-less glob included. Named by the dependency (path or glob).
fn unseen(deps: &[Dep], record: &SnapshotRecord, opaque: &[String]) -> Vec<String> {
    let untracked: &[String] = if record.inclusion.untracked {
        &[]
    } else {
        &record.dirty.untracked
    };
    let overlaps = |prefix: &str, dir: &str| {
        let dir = dir.trim_end_matches('/');
        prefix == dir
            || prefix.starts_with(&format!("{dir}/"))
            || dir.starts_with(&format!("{prefix}/"))
    };
    let mut out = vec![];
    for d in deps {
        let one = std::slice::from_ref(d);
        let (name, mut hit) = match d {
            Dep::Path(p) => (
                p,
                record
                    .ignored_paths
                    .iter()
                    .chain(untracked)
                    .any(|i| i == p || (i.ends_with('/') && p.starts_with(i.as_str()))),
            ),
            Dep::Class { glob, .. } => {
                let prefix = glob_prefix(glob).unwrap_or_default();
                let ignored = record.ignored_paths.iter().any(|i| {
                    if i.ends_with('/') {
                        !prefix.is_empty() && overlaps(&prefix, i)
                    } else {
                        matches_dep(one, i)
                    }
                });
                // Untracked, unignored directories are project state: a glob with no literal
                // prefix may reach into them.
                let untracked_hit = untracked.iter().any(|u| {
                    if u.ends_with('/') {
                        prefix.is_empty() || overlaps(&prefix, u)
                    } else {
                        matches_dep(one, u)
                    }
                });
                (glob, ignored || untracked_hit)
            }
        };
        hit |= opaque.iter().any(|dir| match d {
            Dep::Path(p) => p.starts_with(&format!("{dir}/")),
            Dep::Class { glob, .. } => {
                let prefix = glob_prefix(glob).unwrap_or_default();
                prefix.is_empty() || overlaps(&prefix, dir)
            }
        });
        if hit {
            out.push(name.clone());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The REQ-008 key of `component` over `snapshot`, or the reason it can never be reused.
///
/// Keys are built from every file of both sides (not the changed ones), so a moved base or head
/// cannot hide a change. A matched or `unknown`-class file without a content identity refuses
/// reuse, changed or not.
pub fn key(
    component: &Component,
    inputs: &KeyInputs,
    snapshot: &Snapshot,
) -> Result<CacheKey, Refusal> {
    let Deps::Declared(deps) = &component.deps else {
        return Err(Refusal::Undeclared);
    };
    if let Some(bad) = deps.iter().find_map(|d| match d {
        Dep::Path(p) if !normalised(p) => Some(p),
        _ => None,
    }) {
        return Err(Refusal::InvalidDependency(bad.clone()));
    }
    let record = &snapshot.record;
    let mut missed = uncovered(deps, &record.inclusion.paths);
    let mut opaque: Vec<String> = [Side::Base, Side::Head]
        .into_iter()
        .filter_map(|side| snapshot.files(side))
        .flat_map(|files| files.iter())
        .filter(|e| {
            e.mode == Mode::Gitlink
                || matches!(
                    e.content,
                    Err(IncompleteReason::Submodule | IncompleteReason::NestedRepository)
                )
        })
        .map(|e| e.path.clone())
        .collect();
    opaque.sort();
    opaque.dedup();
    missed.extend(unseen(deps, record, &opaque));
    if !record.inclusion.paths.is_empty() {
        missed.push(UNSCOPED_UNKNOWN.to_owned());
    }
    if !missed.is_empty() {
        return Err(Refusal::IdentityUnavailable { paths: missed });
    }

    let (mut matched, mut unknown, mut unavailable) = (vec![], vec![], vec![]);
    for side in [Side::Base, Side::Head] {
        let Some(files) = snapshot.files(side) else {
            continue;
        };
        for e in files.iter() {
            let is_unknown = classify(&e.path) == Class::Unknown;
            let is_matched = matches_dep(deps, &e.path);
            // A name that is not text cannot be matched against anything: it blocks every key.
            let opaque = if e.non_utf8 {
                Some(IncompleteReason::NonUtf8Path)
            } else {
                e.content.as_ref().err().copied().or(files
                    .is_lfs_pointer(&e.path)
                    .then_some(IncompleteReason::LfsPointer))
            };
            if !(is_matched || is_unknown || e.non_utf8) {
                continue;
            }
            // A matched file must be readable; an `unknown` one may stand for its Git object id.
            let digest = match (opaque, &e.oid, &e.content) {
                (None, _, Ok(d)) => d.digest.clone(),
                (Some(reason), Some(oid), _) if !is_matched && !e.non_utf8 => {
                    format!("incomplete:{}:{oid}", reason.as_str())
                }
                _ => {
                    unavailable.push(e.path.clone());
                    continue;
                }
            };
            let tuple = Tuple {
                side,
                path: e.path.clone(),
                mode: e.mode.as_str().into(),
                digest,
            };
            if is_unknown {
                unknown.push(tuple.clone());
            }
            if is_matched {
                matched.push(tuple);
            }
        }
    }
    unavailable.sort();
    unavailable.dedup();
    if !unavailable.is_empty() {
        return Err(Refusal::IdentityUnavailable { paths: unavailable });
    }

    let mut variant_binding = inputs.variant_binding.clone();
    variant_binding.sort();
    let material = KeyMaterial {
        schema: KEY_SCHEMA,
        component: ComponentId {
            kind: component.kind.clone(),
            version: component.version,
        },
        runner_version: inputs.runner_version.clone(),
        analyzer_version: inputs.analyzer_version.clone(),
        command_template: inputs.command_template.clone(),
        env_fingerprint: inputs.env_fingerprint.clone(),
        platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        classification_version: record.classification_version.clone(),
        policy: inputs.policy.clone(),
        requirements: inputs.requirements.clone(),
        seed: inputs.seed,
        coverage_mapping: inputs.coverage_mapping.clone(),
        variant_binding,
        selection: record.selection.mode,
        inclusion: Inclusion {
            untracked: record.inclusion.untracked,
            paths: {
                let mut p = record.inclusion.paths.clone();
                p.sort();
                p
            },
            ignored: record.inclusion.ignored.clone(),
        },
        comparison: record.comparison.status == ComparisonStatus::Available,
        matched: sorted(matched),
        unknown: sorted(unknown),
    };
    let json = serde_json::to_vec(&material).expect("key material serializes");
    Ok(CacheKey {
        id: blake3::hash(&json).to_hex().to_string(),
        material,
    })
}

/// What a reuse rests on; goes into the new run manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DependencyProof {
    pub component: String,
    pub key: String,
    pub key_material: KeyMaterial,
    pub matched: Vec<Tuple>,
    pub source_run_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissReason {
    NotFound,
    CorruptEntry,
}

impl MissReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::CorruptEntry => "corrupt_entry",
        }
    }
}

#[derive(Debug)]
pub enum Lookup {
    Hit {
        payload: Vec<u8>,
        proof: Box<DependencyProof>,
    },
    Miss {
        reason: MissReason,
    },
}

pub struct Cache {
    conn: Connection,
    warn: Box<dyn Fn(&str)>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn checksum(payload: &[u8]) -> String {
    blake3::hash(payload).to_hex().to_string()
}

/// A stored row; any column of the wrong type or missing is `None`.
struct Row {
    payload: Option<Vec<u8>>,
    checksum: Option<String>,
    bytes: Option<i64>,
    source_run_id: Option<String>,
}

impl Row {
    /// Why this row cannot be reused, or `None` when payload, checksum, length and run ID agree.
    /// `lookup` (a miss) and `cache repair` (quarantine) share this one rule.
    fn fault(&self) -> Option<&'static str> {
        let (Some(payload), Some(sum), Some(bytes), Some(_)) = (
            &self.payload,
            &self.checksum,
            self.bytes,
            &self.source_run_id,
        ) else {
            return Some("malformed_row");
        };
        if checksum(payload) != *sum {
            Some("checksum_mismatch")
        } else if usize::try_from(bytes) != Ok(payload.len()) {
            Some("length_mismatch")
        } else {
            None
        }
    }
}

/// Test hook: signals `in-write` while the `put` transaction is
/// open and uncommitted, then waits up to 30 s so a test can SIGKILL the process mid-write.
#[cfg(feature = "test-hooks")]
fn kill_point() {
    if let Some(dir) = std::env::var_os("BLINDHUNK_TEST_KILL_POINT_DIR")
        && std::fs::write(Path::new(&dir).join("in-write"), b"").is_ok()
    {
        std::thread::sleep(Duration::from_secs(30));
    }
}

impl Cache {
    pub fn open(
        store: &Store,
        root_id: &str,
        alias: &str,
        root_path: &Path,
    ) -> Result<Self, StoreError> {
        Ok(Self::from_connection(
            store.cache_db(root_id, alias, root_path)?,
        ))
    }

    /// Wraps an already migrated cache connection. Warnings go to stderr.
    pub fn from_connection(conn: Connection) -> Self {
        Self {
            conn,
            warn: Box::new(|w| eprintln!("warning: {w}")),
        }
    }

    pub fn set_warning_sink(&mut self, sink: Box<dyn Fn(&str)>) {
        self.warn = sink;
    }

    pub fn set_busy_timeout(&self, timeout: Duration) -> Result<(), StoreError> {
        Ok(self.conn.busy_timeout(timeout)?)
    }

    /// A stored result only when its payload still matches its checksum and length; anything
    /// else is a miss (`cache repair` quarantines it).
    pub fn lookup(&self, key: &CacheKey) -> Result<Lookup, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT payload, checksum, bytes, source_run_id FROM entries WHERE key = ?1",
                params![key.as_str()],
                |r| {
                    Ok(Row {
                        payload: r.get(0).ok(),
                        checksum: r.get(1).ok(),
                        bytes: r.get(2).ok(),
                        source_run_id: r.get(3).ok(),
                    })
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(Lookup::Miss {
                reason: MissReason::NotFound,
            });
        };
        let sound = if row.fault().is_none() {
            row.payload.zip(row.source_run_id)
        } else {
            None
        };
        let Some((payload, source_run_id)) = sound else {
            (self.warn)(&format!(
                "cache entry {} is corrupt and was treated as a miss; run `blindhunk cache repair`",
                key.as_str()
            ));
            return Ok(Lookup::Miss {
                reason: MissReason::CorruptEntry,
            });
        };
        // Recency is advisory: a busy store must not turn a proven hit into a miss.
        if let Err(e) = self.conn.execute(
            "UPDATE entries SET used_at = ?1 WHERE key = ?2",
            params![now(), key.as_str()],
        ) {
            match StoreError::from(e) {
                busy @ StoreError::Busy(_) => {
                    (self.warn)(&format!("cache used_at not updated: {busy}"));
                }
                other => return Err(other),
            }
        }
        Ok(Lookup::Hit {
            payload,
            proof: Box::new(DependencyProof {
                component: key.material.component.kind.clone(),
                key: key.as_str().to_owned(),
                key_material: key.material.clone(),
                matched: key.material.matched.clone(),
                source_run_id,
            }),
        })
    }

    /// Stores `payload` under `key` in one `BEGIN IMMEDIATE` transaction, replacing any entry.
    pub fn put(
        &mut self,
        key: &CacheKey,
        worktree_id: &str,
        source_run_id: &str,
        payload: &[u8],
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let at = now();
        tx.execute(
            "INSERT OR REPLACE INTO entries \
             (key, component, worktree_id, created_at, used_at, bytes, payload, checksum, source_run_id) \
             VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8)",
            params![
                key.as_str(),
                key.material.component.kind,
                worktree_id,
                at,
                i64::try_from(payload.len()).unwrap_or(i64::MAX),
                payload,
                checksum(payload),
                source_run_id,
            ],
        )?;
        #[cfg(feature = "test-hooks")]
        kill_point();
        tx.commit()?;
        Ok(())
    }
}
