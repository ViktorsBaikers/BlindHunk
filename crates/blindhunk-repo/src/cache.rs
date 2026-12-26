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
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::Arc;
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
    /// Shared by all keys of one [`keys`] call.
    #[serde(serialize_with = "<[Tuple]>::serialize")]
    pub unknown: Arc<[Tuple]>,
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
        /// Refusals of one [`keys`] call with the same paths beside its blocked ones share the list.
        paths: Arc<[String]>,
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

/// One file of one side, as every key sees it.
struct Scanned<'a> {
    side: Side,
    path: &'a str,
    mode: &'static str,
    class: Class,
    /// The content digest; `None` when the content cannot be told.
    digest: Option<&'a str>,
}

impl Scanned<'_> {
    fn tuple(&self, digest: &str) -> Tuple {
        Tuple {
            side: self.side,
            path: self.path.to_owned(),
            mode: self.mode.into(),
            digest: digest.to_owned(),
        }
    }
}

/// The list of a refusal that adds paths of its own to the blocked ones, by those paths.
type Merged = HashMap<Vec<String>, Arc<[String]>>;

/// What all keys over one snapshot share: each file is classified once.
struct Scan<'a> {
    record: &'a SnapshotRecord,
    /// The gitlinks and nested repositories of both sides.
    opaque: Vec<String>,
    files: Vec<Scanned<'a>>,
    by_path: HashMap<&'a str, Vec<usize>>,
    /// The `unknown`-class tuples, the same in every key that is not refused.
    unknown: Arc<[Tuple]>,
    /// Paths that block every key: not text, or `unknown`-class with nothing to stand for them.
    /// Sorted, each once.
    blocked: Arc<[String]>,
}

impl<'a> Scan<'a> {
    fn new(snapshot: &'a Snapshot) -> Self {
        let mut scan = Self {
            record: &snapshot.record,
            opaque: Vec::new(),
            files: Vec::new(),
            by_path: HashMap::new(),
            unknown: [].into(),
            blocked: [].into(),
        };
        let (mut unknown, mut blocked) = (Vec::new(), Vec::new());
        for side in [Side::Base, Side::Head] {
            let Some(files) = snapshot.files(side) else {
                continue;
            };
            for e in files.iter() {
                if e.mode == Mode::Gitlink
                    || matches!(
                        e.content,
                        Err(IncompleteReason::Submodule | IncompleteReason::NestedRepository)
                    )
                {
                    scan.opaque.push(e.path.clone());
                }
                if e.non_utf8 {
                    blocked.push(e.path.clone());
                    continue;
                }
                let opaque = e.content.as_ref().err().copied().or(files
                    .is_lfs_pointer(&e.path)
                    .then_some(IncompleteReason::LfsPointer));
                let (digest, stand_in) = match (opaque, &e.oid, &e.content) {
                    (None, _, Ok(d)) => (Some(d.digest.as_str()), None),
                    (Some(reason), Some(oid), _) => {
                        (None, Some(format!("incomplete:{}:{oid}", reason.as_str())))
                    }
                    _ => (None, None),
                };
                let file = Scanned {
                    side,
                    path: &e.path,
                    mode: e.mode.as_str(),
                    class: classify(&e.path),
                    digest,
                };
                // Unnamed, an `unknown` file may stand for its Git object id; a named one is
                // refused by `key` without its digest.
                if file.class == Class::Unknown {
                    match digest.or(stand_in.as_deref()) {
                        Some(digest) => unknown.push(file.tuple(digest)),
                        None => blocked.push(e.path.clone()),
                    }
                }
                scan.by_path
                    .entry(&e.path)
                    .or_default()
                    .push(scan.files.len());
                scan.files.push(file);
            }
        }
        scan.opaque.sort();
        scan.opaque.dedup();
        scan.unknown = sorted(unknown).into();
        blocked.sort();
        blocked.dedup();
        scan.blocked = blocked.into();
        scan
    }

    /// The files that `deps` name.
    fn matched(&self, deps: &[Dep]) -> HashSet<usize> {
        let mut out = HashSet::new();
        for dep in deps {
            match dep {
                Dep::Path(p) => out.extend(self.by_path.get(p.as_str()).into_iter().flatten()),
                Dep::Class { class, glob } => {
                    let pattern = Pattern::new(glob);
                    out.extend((0..self.files.len()).filter(|&at| {
                        let file = &self.files[at];
                        file.class == *class && pattern.matches(file.path)
                    }));
                }
            }
        }
        out
    }

    fn key(
        &self,
        component: &Component,
        inputs: &KeyInputs,
        merged: &mut Merged,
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
        let record = self.record;
        let mut missed = uncovered(deps, &record.inclusion.paths);
        missed.extend(unseen(deps, record, &self.opaque));
        if !record.inclusion.paths.is_empty() {
            missed.push(UNSCOPED_UNKNOWN.to_owned());
        }
        if !missed.is_empty() {
            return Err(Refusal::IdentityUnavailable {
                paths: missed.into(),
            });
        }

        // `own`: the unavailable paths that the blocked ones lack.
        let (mut matched, mut own) = (vec![], vec![]);
        for at in self.matched(deps) {
            let file = &self.files[at];
            match file.digest {
                Some(digest) => matched.push(file.tuple(digest)),
                None => {
                    let blocked = |p: &String| p.as_str().cmp(file.path);
                    if self.blocked.binary_search_by(blocked).is_err() {
                        own.push(file.path.to_owned());
                    }
                }
            }
        }
        if !own.is_empty() {
            own.sort();
            own.dedup();
            let paths = merged.entry(own).or_insert_with_key(|own| {
                let mut all = [&self.blocked[..], own].concat();
                all.sort();
                all.into()
            });
            let paths = Arc::clone(paths);
            return Err(Refusal::IdentityUnavailable { paths });
        }
        if !self.blocked.is_empty() {
            let paths = Arc::clone(&self.blocked);
            return Err(Refusal::IdentityUnavailable { paths });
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
            unknown: Arc::clone(&self.unknown),
        };
        let json = serde_json::to_vec(&material).expect("key material serializes");
        Ok(CacheKey {
            id: blake3::hash(&json).to_hex().to_string(),
            material,
        })
    }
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
    Scan::new(snapshot).key(component, inputs, &mut Merged::new())
}

/// [`key`] of every component over one snapshot, in order, which is read through once for all.
pub fn keys(
    components: &[(Component, KeyInputs)],
    snapshot: &Snapshot,
) -> Vec<Result<CacheKey, Refusal>> {
    let scan = Scan::new(snapshot);
    let mut merged = Merged::new();
    components
        .iter()
        .map(|(component, inputs)| scan.key(component, inputs, &mut merged))
        .collect()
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
        let found = self.read(key)?;
        if matches!(found, Lookup::Hit { .. }) {
            self.touch(&[key])?;
        }
        Ok(found)
    }

    /// [`Cache::lookup`] of every key, in order; the hits are marked as used in one transaction.
    pub fn lookup_many(&self, keys: &[CacheKey]) -> Result<Vec<Lookup>, StoreError> {
        let found = keys
            .iter()
            .map(|key| self.read(key))
            .collect::<Result<Vec<_>, _>>()?;
        let hits: Vec<&CacheKey> = keys
            .iter()
            .zip(&found)
            .filter_map(|(key, l)| matches!(l, Lookup::Hit { .. }).then_some(key))
            .collect();
        self.touch(&hits)?;
        Ok(found)
    }

    fn read(&self, key: &CacheKey) -> Result<Lookup, StoreError> {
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

    /// Recency is advisory: a busy store must not turn a proven hit into a miss.
    fn touch(&self, keys: &[&CacheKey]) -> Result<(), StoreError> {
        if keys.is_empty() {
            return Ok(());
        }
        let bump = || -> rusqlite::Result<()> {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            let at = now();
            for key in keys {
                tx.execute(
                    "UPDATE entries SET used_at = ?1 WHERE key = ?2",
                    params![at, key.as_str()],
                )?;
            }
            tx.commit()
        };
        match bump().map_err(StoreError::from) {
            Err(busy @ StoreError::Busy(_)) => {
                (self.warn)(&format!("cache used_at not updated: {busy}"));
                Ok(())
            }
            other => other,
        }
    }

    /// Stores `payload` under `key` in one `BEGIN IMMEDIATE` transaction, replacing any entry.
    pub fn put(
        &mut self,
        key: &CacheKey,
        worktree_id: &str,
        source_run_id: &str,
        payload: &[u8],
    ) -> Result<(), StoreError> {
        self.write([(key, payload)], worktree_id, source_run_id)
    }

    /// [`Cache::put`] of every entry in one transaction: all are stored or none.
    pub fn put_many(
        &mut self,
        entries: &[(CacheKey, Vec<u8>)],
        worktree_id: &str,
        source_run_id: &str,
    ) -> Result<(), StoreError> {
        if entries.is_empty() {
            return Ok(());
        }
        let entries = entries
            .iter()
            .map(|(key, payload)| (key, payload.as_slice()));
        self.write(entries, worktree_id, source_run_id)
    }

    fn write<'a>(
        &mut self,
        entries: impl IntoIterator<Item = (&'a CacheKey, &'a [u8])>,
        worktree_id: &str,
        source_run_id: &str,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let at = now();
        for (key, payload) in entries {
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
        }
        #[cfg(feature = "test-hooks")]
        kill_point();
        tx.commit()?;
        Ok(())
    }
}
