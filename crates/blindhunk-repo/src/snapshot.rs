//! Snapshot resolution: plain directories, and a Git work tree or index against HEAD.

use crate::classify::classify;
use crate::git::{Git, GitError, read_regular};
use crate::identity::{self, Content, FileEntry, root_id, worktree_id};
use crate::record::{
    CLASSIFICATION_VERSION, Comparison, ComparisonReason, ComparisonStatus, Dirty, Entry,
    EntryStatus, IGNORED_LISTED_NOT_HASHED, Identities, Inclusion, IncompleteEntry,
    IncompleteReason, Mode, RENAME_DETECTION, RevisionRef, Root, RootKind, SCHEMA_VERSION,
    Selection as RecordSelection, SelectionMode, Side, SnapshotRecord,
};
use crate::store::{History, Store, StoreError, TaskEntry, TaskStart};
use crate::walk::{self, Digested, ReadOutcome};
use changes::ChangeSet;
use side::Side as Files;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub mod changes;
pub mod select;
pub mod side;

pub use select::{Query, Refusal, Selection};

#[derive(Debug)]
pub enum SnapshotError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Git(GitError),
    /// The selection rules refuse the request; nothing was snapshotted.
    Refused(Refusal),
    Store(StoreError),
}

impl From<GitError> for SnapshotError {
    fn from(e: GitError) -> Self {
        Self::Git(e)
    }
}

impl From<Refusal> for SnapshotError {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

impl From<StoreError> for SnapshotError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "cannot read `{}`: {source}", path.display()),
            Self::Git(e) => e.fmt(f),
            Self::Refused(r) => r.fmt(f),
            Self::Store(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SnapshotError {}

#[derive(Debug)]
pub struct Snapshot {
    pub record: SnapshotRecord,
    root: PathBuf,
    observed: BTreeMap<String, ReadOutcome>,
    /// Every file of each side after `--paths` scoping; a directory snapshot has only a head.
    base: Option<Files>,
    head: Option<Files>,
}

impl Snapshot {
    /// All files of one side of the comparison, not only the changed ones.
    pub fn files(&self, side: Side) -> Option<&Files> {
        match side {
            Side::Base => self.base.as_ref(),
            Side::Head => self.head.as_ref(),
        }
    }
}

/// A directory tree as a side; paths that hold an LFS pointer are marked.
fn observed_side(observed: &BTreeMap<String, ReadOutcome>) -> Files {
    let entries = observed
        .iter()
        .map(|(path, o)| side::SideEntry {
            path: path.clone(),
            mode: o.mode.unwrap_or(Mode::File),
            content: o.content.clone(),
            oid: None,
            non_utf8: o.content == Err(IncompleteReason::NonUtf8Path),
        })
        .collect();
    let lfs = observed
        .iter()
        .filter(|(_, o)| o.lfs)
        .map(|(p, _)| p.clone());
    Files::from_entries(entries).with_marks(lfs, [])
}

/// RFC 3339 UTC, whole seconds.
fn rfc3339(secs: u64) -> String {
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Days since 1970-01-01 to a proleptic Gregorian date (Hinnant's civil_from_days).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

fn entry(path: &str, outcome: &ReadOutcome) -> Entry {
    let digested = outcome.content.as_ref().ok();
    Entry {
        path: path.to_owned(),
        old_path: None,
        status: EntryStatus::Present,
        class: classify(path),
        old_mode: None,
        new_mode: outcome.mode,
        binary: digested.map(|d| d.binary),
        old_digest: None,
        new_digest: digested.map(|d| d.digest.clone()),
        generated: false,
        // An LFS pointer keeps its digest but stands for bytes that were never read.
        incomplete: outcome
            .content
            .as_ref()
            .err()
            .copied()
            .or(outcome.lfs.then_some(IncompleteReason::LfsPointer)),
    }
}

/// The record around everything that does not depend on the sides.
fn skeleton(root: Root, comparison: Comparison, selection: RecordSelection) -> SnapshotRecord {
    SnapshotRecord {
        schema_version: SCHEMA_VERSION.into(),
        tool_version: env!("CARGO_PKG_VERSION").into(),
        created_at: rfc3339(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        ),
        root,
        comparison,
        selection,
        inclusion: Inclusion {
            untracked: false,
            paths: Vec::new(),
            ignored: IGNORED_LISTED_NOT_HASHED.into(),
        },
        classification_version: CLASSIFICATION_VERSION.into(),
        rename_detection: RENAME_DETECTION.into(),
        identities: Identities {
            base: None,
            head: None,
            staged: None,
            unstaged: None,
        },
        entries: Vec::new(),
        dirty: Dirty {
            staged: Vec::new(),
            unstaged: Vec::new(),
            untracked: Vec::new(),
        },
        ignored_paths: Vec::new(),
        incomplete: Vec::new(),
    }
}

fn alias(root: &Path) -> String {
    root.file_name()
        .map_or_else(|| "/".into(), |name| name.to_string_lossy().into_owned())
}

/// Hashes the tree at the canonical `root` in place; `reason` says why no comparison exists.
fn directory(
    root: PathBuf,
    reason: ComparisonReason,
    query: &Query,
) -> Result<Snapshot, SnapshotError> {
    let mut observed = walk::read_tree(&root).map_err(|source| SnapshotError::Io {
        path: root.clone(),
        source,
    })?;
    observed.retain(|path, _| select::in_scope(&query.paths, path));
    let files: Vec<FileEntry<'_>> = observed
        .iter()
        .map(|(path, o)| FileEntry {
            path,
            mode: o.mode.unwrap_or(Mode::File),
            content: match &o.content {
                Ok(d) => Content::Digest(&d.digest),
                Err(reason) => Content::Incomplete(*reason, None),
            },
        })
        .collect();
    let mut record = skeleton(
        Root {
            root_id: root_id(&root),
            root_alias: alias(&root),
            worktree_id: worktree_id(&root),
            kind: RootKind::Directory,
        },
        Comparison {
            status: ComparisonStatus::Unavailable,
            reason: Some(reason),
        },
        RecordSelection {
            mode: SelectionMode::Directory,
            base: None,
            head: None,
            task_start_id: None,
        },
    );
    record.inclusion.paths = query.paths.clone();
    record.inclusion.untracked = query.include_untracked;
    record.identities.head = Some(identity::class_identities(&files));
    record.entries = observed.iter().map(|(p, o)| entry(p, o)).collect();
    record.incomplete = record
        .entries
        .iter()
        .filter_map(|e| {
            Some(IncompleteEntry {
                side: Side::Head,
                path: e.path.clone(),
                reason: e.incomplete?,
            })
        })
        .collect();
    let head = Some(observed_side(&observed));
    Ok(Snapshot {
        record,
        root,
        observed,
        base: None,
        head,
    })
}

fn canonical(path: &Path) -> Result<PathBuf, SnapshotError> {
    path.canonicalize().map_err(|source| SnapshotError::Io {
        path: path.to_owned(),
        source,
    })
}

/// Whether `spec` holds a `:` outside the braces of `@{…}` and `^{…}`, where git would read a path
/// (`<rev>:<path>`, `:<path>`, `:/text`). Git versions differ on whether another `{` hides a `:`,
/// so here it never does.
pub fn names_a_path(spec: &str) -> bool {
    let (mut depth, mut last) = (0usize, 0u8);
    spec.bytes().any(|b| {
        match b {
            b'{' if matches!(last, b'@' | b'^') => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        last = b;
        b == b':' && depth == 0
    })
}

/// The commit `spec` names, or the refusal that says why it does not: a shallow clone may simply
/// lack it.
fn commit_of(git: &Git, spec: &str) -> Result<String, SnapshotError> {
    // Refused unasked: `^x` excludes, `<rev>:<path>` names something inside a revision (`./` even
    // from the directory git runs in), and `:/text` searches whatever refs a clone happens to have.
    if spec.starts_with('^') || names_a_path(spec) {
        return Err(Refusal::InvalidRevision(spec.to_owned()).into());
    }
    // A search through history answers with what is there, and a shallow clone lacks some.
    if spec.contains("^{/") && git.is_shallow()? {
        return Err(Refusal::ShallowHistory(spec.to_owned()).into());
    }
    let commit = match git.rev_parse_commit(spec)? {
        Some(commit) => commit,
        None if git.is_shallow()? => {
            return Err(Refusal::ShallowHistory(spec.to_owned()).into());
        }
        None => return Err(Refusal::InvalidRevision(spec.to_owned()).into()),
    };
    // A full object ID is itself the answer, whatever ref shares its name.
    if spec.len() == commit.len() && spec.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(commit);
    }
    match git.rev_parse_warning(spec)? {
        None => Ok(commit),
        Some(said) => Err(Refusal::WarnedRevision {
            rev: spec.to_owned(),
            said,
        }
        .into()),
    }
}

fn rev_ref(git: &Git, spec: &str) -> Result<RevisionRef, SnapshotError> {
    Ok(RevisionRef {
        spec: spec.to_owned(),
        commit: commit_of(git, spec)?,
    })
}

/// Longest `shallow` list read; one line per cut-off commit.
const MAX_SHALLOW_BYTES: u64 = 16 * 1024 * 1024;

/// Whether a shallow clone's answer `base` for the merge base of `a` and `b` can be trusted: none
/// of their commits above it is a shallow boundary, behind which a better base could hide.
/// `shallow` is read as Git reads it, by the object ID that leads each line; unreadable or over
/// the limit counts as not certain.
fn merge_base_is_certain(
    git: &Git,
    common: &Path,
    a: &str,
    b: &str,
    base: &str,
) -> Result<bool, SnapshotError> {
    let Ok(Some(list)) = read_regular(&common.join("shallow"), MAX_SHALLOW_BYTES, 0) else {
        return Ok(false);
    };
    // Git reads with `fgets` into 1024 bytes: a longer line holds further entries.
    let cut: HashSet<Vec<u8>> = list
        .split(|byte| *byte == b'\n')
        .flat_map(|line| line.chunks(1023))
        .filter_map(|line| line.get(..base.len()))
        .map(<[u8]>::to_ascii_lowercase)
        .collect();
    let above = git.commits_outside(a, b, base)?;
    Ok(!above.iter().any(|commit| cut.contains(commit.as_bytes())))
}

/// The two sides to compare and how the record names them.
struct Plan {
    mode: SelectionMode,
    base: Files,
    base_ref: Option<RevisionRef>,
    head_ref: Option<RevisionRef>,
    /// The head side when it is a tree; `None` for the index or the worktree.
    head_tree: Option<Files>,
}

fn corrupt(id: &str, why: &str) -> SnapshotError {
    StoreError::Store(format!("corrupt task-start record {id}: {why}")).into()
}

/// The captured worktree as a side. Anything whose bytes were not captured compares as modified:
/// there is no object id to vouch for it.
fn recorded_side(id: &str, ts: &TaskStart) -> Result<Files, SnapshotError> {
    let mut seen = HashSet::new();
    if let Some(dup) = ts.entries.iter().find(|e| !seen.insert(e.path.as_str())) {
        return Err(corrupt(id, &format!("duplicate path {}", dup.path)));
    }
    if ts.classification_version != CLASSIFICATION_VERSION {
        return Err(corrupt(
            id,
            &format!("classification {}", ts.classification_version),
        ));
    }
    let mut entries = Vec::with_capacity(ts.entries.len());
    let marked = |keep: fn(&TaskEntry) -> bool| {
        let paths = ts.entries.iter().filter(move |e| keep(e));
        paths.map(|e| e.path.clone())
    };
    for e in &ts.entries {
        let mode = Mode::ALL
            .into_iter()
            .find(|m| m.as_str() == e.mode)
            .ok_or_else(|| corrupt(id, &format!("mode {}", e.mode)))?;
        let content = match (&e.digest, &e.incomplete) {
            (Some(digest), None) => Ok(Digested {
                digest: digest.clone(),
                binary: false,
            }),
            (None, Some(reason)) => Err(IncompleteReason::ALL
                .into_iter()
                .find(|r| r.as_str() == reason)
                .ok_or_else(|| corrupt(id, &format!("reason {reason}")))?),
            _ => Err(IncompleteReason::Unreadable),
        };
        entries.push(side::SideEntry {
            path: e.path.clone(),
            mode,
            non_utf8: content == Err(IncompleteReason::NonUtf8Path),
            content,
            oid: None,
        });
    }
    Ok(Files::from_entries(entries).with_marks(marked(|e| e.lfs), marked(|e| e.generated)))
}

/// Digests, modes and reasons only (INV-006): never file bytes.
fn task_entries(worktree: &Files) -> Vec<TaskEntry> {
    worktree
        .iter()
        .map(|e| TaskEntry {
            path: e.path.clone(),
            mode: e.mode.as_str().into(),
            digest: e.content.as_ref().ok().map(|d| d.digest.clone()),
            incomplete: e.content.as_ref().err().map(|r| r.as_str().into()),
            class: classify(&e.path),
            lfs: worktree.is_lfs_pointer(&e.path),
            generated: worktree.is_generated(&e.path),
        })
        .collect()
}

fn plan(
    git: &Git,
    common: &Path,
    q: &Query,
    head_commit: Option<&str>,
    head_tree: &Files,
    history: Option<&History>,
    worktree_id: &str,
) -> Result<Plan, SnapshotError> {
    let tree = |commit: &str| side::read_tree(git, commit);
    if let Some(spec) = &q.commit {
        let head = rev_ref(git, spec)?;
        let parent = git.first_parent(&head.commit)?;
        // A commit may name a tag or a tree as its parent: git would peel the one, list the other.
        if let Some(parent) = &parent {
            match git.rev_parse_commit(parent)? {
                Some(id) if id == *parent => {}
                // A shallow clone names the parents it was cut off from, without holding them.
                None if git.is_shallow()? => {
                    return Err(Refusal::ShallowHistory(spec.clone()).into());
                }
                _ => {
                    return Err(GitError::ParentNotACommit {
                        commit: head.commit.clone(),
                        parent: parent.clone(),
                    }
                    .into());
                }
            }
        }
        return Ok(Plan {
            mode: SelectionMode::Commit,
            base: parent
                .as_deref()
                .map_or_else(|| Ok(Files::default()), tree)?,
            base_ref: parent.map(|commit| RevisionRef {
                spec: format!("{spec}^"),
                commit,
            }),
            head_tree: Some(tree(&head.commit)?),
            head_ref: Some(head),
        });
    }
    if let (Some(id), Some(history)) = (&q.task_start, history) {
        let known = history
            .load_task_start(id)?
            .filter(|ts| ts.worktree_id == worktree_id);
        let Some(ts) = known else {
            return Err(Refusal::UnknownTaskStart {
                id: id.clone(),
                known: history.recent_task_start_ids(worktree_id, 10)?,
            }
            .into());
        };
        return Ok(Plan {
            mode: SelectionMode::TaskStart,
            base: recorded_side(id, &ts)?,
            base_ref: None,
            head_ref: None,
            head_tree: None,
        });
    }
    let Some(spec) = &q.base else {
        return Ok(Plan {
            mode: if q.staged {
                SelectionMode::Staged
            } else {
                SelectionMode::Worktree
            },
            base: head_tree.clone(),
            base_ref: head_commit.map(|commit| RevisionRef {
                spec: "HEAD".into(),
                commit: commit.to_owned(),
            }),
            head_ref: None,
            head_tree: None,
        });
    };
    let mut base_ref = rev_ref(git, spec)?;
    let head_ref = q.head.as_deref().map(|h| rev_ref(git, h)).transpose()?;
    let mut mode = if head_ref.is_some() {
        SelectionMode::Revisions
    } else {
        SelectionMode::Worktree
    };
    if q.merge_base {
        let other = match (&head_ref, head_commit) {
            (Some(h), _) => h.commit.clone(),
            (None, Some(commit)) => commit.to_owned(),
            (None, None) => {
                return Err(
                    Refusal::InvalidArgument("HEAD has no commit yet; pass --head".into()).into(),
                );
            }
        };
        let other_spec = q.head.as_deref().unwrap_or("HEAD");
        let Some(commit) = git.merge_base(&base_ref.commit, &other)? else {
            return Err(if git.is_shallow()? {
                Refusal::ShallowHistory(spec.clone())
            } else {
                Refusal::MissingMergeBase {
                    base: spec.clone(),
                    head: other_spec.to_owned(),
                }
            }
            .into());
        };
        // One of the two commits themselves is certain: nothing hidden can be a better base.
        if commit != base_ref.commit
            && commit != other
            && git.is_shallow()?
            && !merge_base_is_certain(git, common, &base_ref.commit, &other, &commit)?
        {
            return Err(Refusal::ShallowHistory(spec.clone()).into());
        }
        base_ref = RevisionRef {
            spec: format!("merge-base({spec},{other_spec})"),
            commit,
        };
        mode = SelectionMode::MergeBase;
    }
    if q.staged {
        mode = SelectionMode::Staged;
    }
    Ok(Plan {
        mode,
        base: tree(&base_ref.commit)?,
        head_tree: head_ref.as_ref().map(|h| tree(&h.commit)).transpose()?,
        base_ref: Some(base_ref),
        head_ref,
    })
}

/// `side` limited to the `--paths` prefixes (all of it when there are none).
fn restrict(side: &Files, paths: &[String]) -> Files {
    let mut side = side.clone();
    side.retain(|path| select::in_scope(paths, path));
    side
}

/// The query's sides inside a Git work tree. `Ok(Err(reason))` means there is nothing to compare
/// (not a repository, no usable `git`) and the caller falls back to a directory snapshot.
fn git_snapshot(
    root: &Path,
    given: &Path,
    q: &Query,
    store: Option<&Store>,
) -> Result<Result<Snapshot, ComparisonReason>, SnapshotError> {
    let git = match Git::new(root) {
        Err(GitError::Unavailable) => return Ok(Err(ComparisonReason::GitUnavailable)),
        git => git?.asked_as(given),
    };
    let top = match git.toplevel() {
        Ok(Some(top)) => top,
        Ok(None) => return Ok(Err(ComparisonReason::NotAGitRepository)),
        Err(GitError::Unavailable) => return Ok(Err(ComparisonReason::GitUnavailable)),
        Err(e) => return Err(e.into()),
    };
    let git = git.with_dir(top.clone());
    let common = canonical(&git.common_dir()?)?;
    let root = Root {
        root_id: root_id(&common),
        root_alias: alias(&top),
        worktree_id: worktree_id(&top),
        kind: RootKind::Git,
    };
    let history = if q.capture_task_start || q.task_start.is_some() {
        let store = store.ok_or_else(|| {
            Refusal::InvalidArgument(
                "task starts need the blindhunk store, which is not open".into(),
            )
        })?;
        Some(store.history(&root.root_id, &root.root_alias, &common)?)
    } else {
        None
    };
    let head_commit = match git.rev_parse_commit("HEAD") {
        Ok(Some(commit)) => Some(commit),
        // A time-out, no spawn, a signal or a broken protocol says nothing about the revision.
        Err(e) if !matches!(e, GitError::Failed { code: Some(_), .. }) => return Err(e.into()),
        // Unborn only when the branch does not exist: never an empty base for a damaged HEAD.
        answer => {
            if !git.head_is_unborn()? {
                return Err(Refusal::DamagedHead(answer.err().map(|e| e.to_string())).into());
            }
            None
        }
    };
    let head_tree = match &head_commit {
        Some(commit) => side::read_tree(&git, commit)?,
        None => Files::default(),
    };
    let plan = plan(
        &git,
        &common,
        q,
        head_commit.as_deref(),
        &head_tree,
        history.as_ref(),
        &root.worktree_id,
    )?;
    // One index listing feeds both sides, so they cannot disagree about which paths are tracked.
    let stages = git.ls_files_stage()?;
    let index = side::read_index_from(&git, stages.clone())?;
    let untracked = q.include_untracked || q.capture_task_start || q.task_start.is_some();
    let worktree = side::read_worktree_from(&git, stages, untracked)?;
    let compared = match plan.head_tree {
        Some(tree) => tree,
        None if q.staged => index.clone(),
        None => worktree.clone(),
    };
    let head_relative = q.base.is_none() && q.commit.is_none() && q.task_start.is_none();
    let scoped = |side: &Files| restrict(side, &q.paths);

    let mut record = skeleton(
        root,
        Comparison {
            status: ComparisonStatus::Available,
            reason: None,
        },
        RecordSelection {
            mode: plan.mode,
            base: plan.base_ref,
            head: plan.head_ref,
            task_start_id: None,
        },
    );
    record.inclusion.untracked = untracked;
    record.inclusion.paths = q.paths.clone();
    let mut changes = changes::detect(&scoped(&plan.base), &scoped(&compared));
    if plan.mode == SelectionMode::TaskStart {
        // The capture keeps no binary flag: a path gone since then is not claimed to be text.
        for e in &mut changes.entries {
            if e.status == EntryStatus::Deleted {
                e.binary = None;
            }
        }
    }
    // A rename touched both paths; a copy only its destination.
    let paths = |set: ChangeSet| {
        let mut paths: Vec<String> = set
            .entries
            .into_iter()
            .flat_map(|e| {
                let source = (e.status == EntryStatus::Renamed).then_some(e.old_path);
                [Some(e.path), source.flatten()]
            })
            .flatten()
            .collect();
        paths.sort();
        paths.dedup();
        paths
    };
    record.dirty = Dirty {
        staged: paths(changes::detect(&head_tree, &index)),
        unstaged: paths(changes::detect(&index, &worktree)),
        untracked: git
            .ls_files_untracked()?
            .iter()
            .map(|p| side::display_path(p))
            .collect(),
    };
    record.identities = Identities {
        base: Some(scoped(&plan.base).identities()),
        head: Some(scoped(&compared).identities()),
        staged: head_relative.then(|| scoped(&index).identities()),
        unstaged: head_relative.then(|| scoped(&worktree).identities()),
    };
    record.entries = changes.entries;
    record.incomplete = changes.incomplete;
    record.ignored_paths = git
        .ls_files_ignored()?
        .iter()
        .map(|p| side::display_path(p))
        .collect();
    if let (true, Some(history)) = (q.capture_task_start, &history) {
        // Last, so a failed read never leaves a record behind.
        let id = history.record_task_start(TaskStart {
            worktree_id: record.root.worktree_id.clone(),
            captured_at: rfc3339(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
            ),
            classification_version: CLASSIFICATION_VERSION.into(),
            entries: task_entries(&worktree),
        })?;
        record.selection.task_start_id = Some(id);
    }
    if let Some(id) = &q.task_start {
        record.selection.task_start_id = Some(id.clone());
    }
    Ok(Ok(Snapshot {
        record,
        root: top,
        observed: worktree.observed(),
        base: Some(scoped(&plan.base)),
        head: Some(scoped(&compared)),
    }))
}

/// Snapshots `dir`. `Directory` hashes the tree in place and never discovers Git; every other
/// selection compares sides inside a Git work tree (the whole repository, from its top level) and
/// otherwise falls back to a directory snapshot whose comparison says why. A request that names
/// revisions or task starts is never answered from a plain directory.
pub fn resolve(
    dir: &Path,
    selection: &Selection,
    store: Option<&Store>,
) -> Result<Snapshot, SnapshotError> {
    let query = selection.query()?;
    let root = canonical(dir)?;
    if !root.is_dir() {
        return Err(SnapshotError::Io {
            path: root,
            source: io::ErrorKind::NotADirectory.into(),
        });
    }
    let Some(query) = query else {
        return directory(root, ComparisonReason::NotAGitRepository, &Query::default());
    };
    // Git and the reads get this one resolution; `dir` only shows a link into a `.git`.
    match (
        git_snapshot(&root, dir, &query, store)?,
        query.git_only_flag(),
    ) {
        (Ok(snapshot), _) => Ok(snapshot),
        // Never answer a revision or task-start request from a plain directory.
        (Err(reason), Some(flag)) => Err(match reason {
            ComparisonReason::GitUnavailable => SnapshotError::Git(GitError::NeededBy(flag)),
            ComparisonReason::NotAGitRepository => Refusal::InvalidArgument(format!(
                "`{}` is not a Git work tree; revisions and task starts need one",
                root.display()
            ))
            .into(),
        }),
        (Err(reason), None) => directory(root, reason, &query),
    }
}

/// Staleness check: the subset of `paths` whose content or mode now differs from the snapshot
/// (a path that vanished or was never recorded counts as changed).
pub fn verify(snapshot: &Snapshot, paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter(|path| {
            let now = walk::read_file(&snapshot.root, path);
            !matches!((&now, snapshot.observed.get(*path)), (Ok(now), Some(was)) if now == was)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rfc3339_formats_known_instants() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_000_000_000), "2001-09-09T01:46:40Z");
        assert_eq!(rfc3339(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_709_251_200), "2024-03-01T00:00:00Z");
    }

    #[test]
    fn a_colon_hides_only_in_the_braces_git_always_reads() {
        for spec in [
            ":a",
            "a:b",
            "HEAD^{tree}:a",
            "HEAD@{0}:a",
            "x{y:a",
            "x{y}:a",
            "HEAD^{/a{b}: c}",
        ] {
            assert!(names_a_path(spec), "{spec}");
        }
        for spec in ["HEAD", "HEAD^{/fix: x}", "main@{10:00}", "HEAD^{/a{b:c}"] {
            assert!(!names_a_path(spec), "{spec}");
        }
    }

    #[test]
    fn verify_reports_only_changed_paths() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            fs::write(tmp.path().join(name), name).unwrap();
        }
        let snap = resolve(tmp.path(), &Selection::Directory, None).unwrap();
        fs::write(tmp.path().join("a"), "changed").unwrap();
        fs::remove_file(tmp.path().join("b")).unwrap();
        fs::write(tmp.path().join("new"), "n").unwrap();
        let asked: Vec<String> = ["a", "b", "c", "new"].map(String::from).into();
        assert_eq!(verify(&snap, &asked), ["a", "b", "new"]);
        assert!(verify(&snap, &["c".into()]).is_empty());
    }
}
