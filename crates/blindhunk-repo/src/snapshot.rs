//! Snapshot resolution: plain directories, and a Git work tree or index against HEAD.

use crate::classify::classify;
use crate::git::{Git, GitError};
use crate::identity::{self, Content, FileEntry, root_id, worktree_id};
use crate::record::{
    CLASSIFICATION_VERSION, Comparison, ComparisonReason, ComparisonStatus, Dirty, Entry,
    EntryStatus, IGNORED_LISTED_NOT_HASHED, Identities, Inclusion, IncompleteEntry, Mode,
    RENAME_DETECTION, RevisionRef, Root, RootKind, SCHEMA_VERSION, Selection as RecordSelection,
    SelectionMode, Side, SnapshotRecord,
};
use crate::store::Store;
use crate::walk::{self, ReadOutcome};
use changes::ChangeSet;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub mod changes;
pub mod select;
pub mod side;

pub use select::Selection;

#[derive(Debug)]
pub enum SnapshotError {
    Io { path: PathBuf, source: io::Error },
    Git(GitError),
}

impl From<GitError> for SnapshotError {
    fn from(e: GitError) -> Self {
        Self::Git(e)
    }
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "cannot read `{}`: {source}", path.display()),
            Self::Git(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SnapshotError {}

#[derive(Debug)]
pub struct Snapshot {
    pub record: SnapshotRecord,
    root: PathBuf,
    observed: BTreeMap<String, ReadOutcome>,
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
        incomplete: outcome.content.as_ref().err().copied(),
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
fn directory(root: PathBuf, reason: ComparisonReason) -> Result<Snapshot, SnapshotError> {
    let observed = walk::read_tree(&root).map_err(|source| SnapshotError::Io {
        path: root.clone(),
        source,
    })?;
    let files: Vec<FileEntry<'_>> = observed
        .iter()
        .map(|(path, o)| FileEntry {
            path,
            mode: o.mode.unwrap_or(Mode::File),
            content: match &o.content {
                Ok(d) => Content::Digest(&d.digest),
                Err(reason) => Content::Incomplete(*reason),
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
    Ok(Snapshot {
        record,
        root,
        observed,
    })
}

fn canonical(path: &Path) -> Result<PathBuf, SnapshotError> {
    path.canonicalize().map_err(|source| SnapshotError::Io {
        path: path.to_owned(),
        source,
    })
}

/// HEAD against the worktree or the index. `Ok(Err(reason))` means there is nothing to compare
/// (not a repository, no usable `git`) and the caller falls back to a directory snapshot.
fn git_snapshot(
    dir: &Path,
    selection: Selection,
) -> Result<Result<Snapshot, ComparisonReason>, SnapshotError> {
    let git = Git::new(dir)?;
    let top = match git.toplevel() {
        Ok(Some(top)) => canonical(&top)?,
        Ok(None) => return Ok(Err(ComparisonReason::NotAGitRepository)),
        Err(GitError::Unavailable) => return Ok(Err(ComparisonReason::GitUnavailable)),
        Err(e) => return Err(e.into()),
    };
    let git = git.with_dir(top.clone());
    let common = canonical(&git.common_dir()?)?;
    let head = git.rev_parse_commit("HEAD")?;
    let base = match &head {
        Some(commit) => side::read_tree(&git, commit)?,
        None => side::Side::default(),
    };
    // One index listing feeds both sides, so they cannot disagree about which paths are tracked.
    let stages = git.ls_files_stage()?;
    let index = side::read_index_from(&git, stages.clone())?;
    let worktree = side::read_worktree_from(&git, stages, false)?;
    let staged = selection == Selection::Staged;
    let compared = if staged { &index } else { &worktree };

    let mut record = skeleton(
        Root {
            root_id: root_id(&common),
            root_alias: alias(&top),
            worktree_id: worktree_id(&top),
            kind: RootKind::Git,
        },
        Comparison {
            status: ComparisonStatus::Available,
            reason: None,
        },
        RecordSelection {
            mode: if staged {
                SelectionMode::Staged
            } else {
                SelectionMode::Worktree
            },
            base: head.map(|commit| RevisionRef {
                spec: "HEAD".into(),
                commit,
            }),
            head: None,
            task_start_id: None,
        },
    );
    let changes = changes::detect(&base, compared);
    let paths = |set: ChangeSet| set.entries.into_iter().map(|e| e.path).collect();
    record.dirty = Dirty {
        staged: paths(changes::detect(&base, &index)),
        unstaged: paths(changes::detect(&index, &worktree)),
        untracked: git
            .ls_files_untracked()?
            .iter()
            .map(|p| side::display_path(p))
            .collect(),
    };
    record.identities = Identities {
        base: Some(base.identities()),
        head: Some(compared.identities()),
        staged: Some(index.identities()),
        unstaged: Some(worktree.identities()),
    };
    record.entries = changes.entries;
    record.incomplete = changes.incomplete;
    record.ignored_paths = git
        .ls_files_ignored()?
        .iter()
        .map(|p| side::display_path(p))
        .collect();
    Ok(Ok(Snapshot {
        record,
        root: top,
        observed: worktree.observed(),
    }))
}

/// Snapshots `dir`. `Directory` hashes the tree in place and never discovers Git; `Worktree` and
/// `Staged` compare against HEAD inside a Git work tree (the whole repository, from its top
/// level) and otherwise fall back to a directory snapshot whose comparison says why.
pub fn resolve(
    dir: &Path,
    selection: &Selection,
    _store: Option<&Store>,
) -> Result<Snapshot, SnapshotError> {
    let root = canonical(dir)?;
    if !root.is_dir() {
        return Err(SnapshotError::Io {
            path: root,
            source: io::ErrorKind::NotADirectory.into(),
        });
    }
    match selection {
        Selection::Directory => directory(root, ComparisonReason::NotAGitRepository),
        Selection::Worktree | Selection::Staged => match git_snapshot(&root, *selection)? {
            Ok(snapshot) => Ok(snapshot),
            Err(reason) => directory(root, reason),
        },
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
