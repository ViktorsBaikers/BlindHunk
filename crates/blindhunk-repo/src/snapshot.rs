//! Snapshot resolution. Only directory mode exists so far; Git selections arrive with the git slice.

use crate::classify::classify;
use crate::identity::{self, Content, FileEntry, root_id, worktree_id};
use crate::record::{
    CLASSIFICATION_VERSION, Comparison, ComparisonReason, ComparisonStatus, Dirty, Entry,
    EntryStatus, IGNORED_LISTED_NOT_HASHED, Identities, Inclusion, IncompleteEntry, Mode,
    RENAME_DETECTION, Root, RootKind, SCHEMA_VERSION, Selection as RecordSelection, SelectionMode,
    Side, SnapshotRecord,
};
use crate::walk::{self, ReadOutcome};
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Which sides to compare. Directory mode hashes one tree and never discovers Git.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    Directory,
}

#[derive(Debug)]
pub enum SnapshotError {
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::Io { path, source } = self;
        write!(f, "cannot read `{}`: {source}", path.display())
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

/// Snapshots the tree at `dir` without following symlinks or opening special files.
pub fn resolve(dir: &Path, selection: &Selection) -> Result<Snapshot, SnapshotError> {
    let Selection::Directory = selection;
    let io = |source| SnapshotError::Io {
        path: dir.to_owned(),
        source,
    };
    let root = dir.canonicalize().map_err(io)?;
    let observed = walk::read_tree(&root).map_err(io)?;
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
    let entries: Vec<Entry> = observed.iter().map(|(p, o)| entry(p, o)).collect();
    let incomplete = entries
        .iter()
        .filter_map(|e| {
            Some(IncompleteEntry {
                side: Side::Head,
                path: e.path.clone(),
                reason: e.incomplete?,
            })
        })
        .collect();
    let record = SnapshotRecord {
        schema_version: SCHEMA_VERSION.into(),
        tool_version: env!("CARGO_PKG_VERSION").into(),
        created_at: rfc3339(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        ),
        root: Root {
            root_id: root_id(&root),
            root_alias: root
                .file_name()
                .map_or_else(|| "/".into(), |name| name.to_string_lossy().into_owned()),
            worktree_id: worktree_id(&root),
            kind: RootKind::Directory,
        },
        comparison: Comparison {
            status: ComparisonStatus::Unavailable,
            reason: Some(ComparisonReason::NotAGitRepository),
        },
        selection: RecordSelection {
            mode: SelectionMode::Directory,
            base: None,
            head: None,
            task_start_id: None,
        },
        inclusion: Inclusion {
            untracked: false,
            paths: Vec::new(),
            ignored: IGNORED_LISTED_NOT_HASHED.into(),
        },
        classification_version: CLASSIFICATION_VERSION.into(),
        rename_detection: RENAME_DETECTION.into(),
        identities: Identities {
            base: None,
            head: Some(identity::class_identities(&files)),
            staged: None,
            unstaged: None,
        },
        entries,
        dirty: Dirty {
            staged: Vec::new(),
            unstaged: Vec::new(),
            untracked: Vec::new(),
        },
        ignored_paths: Vec::new(),
        incomplete,
    };
    Ok(Snapshot {
        record,
        root,
        observed,
    })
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
        let snap = resolve(tmp.path(), &Selection::Directory).unwrap();
        fs::write(tmp.path().join("a"), "changed").unwrap();
        fs::remove_file(tmp.path().join("b")).unwrap();
        fs::write(tmp.path().join("new"), "n").unwrap();
        let asked: Vec<String> = ["a", "b", "c", "new"].map(String::from).into();
        assert_eq!(verify(&snap, &asked), ["a", "b", "new"]);
        assert!(verify(&snap, &["c".into()]).is_empty());
    }
}
