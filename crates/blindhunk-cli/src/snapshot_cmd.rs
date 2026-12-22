//! `blindhunk snapshot`: resolve a snapshot and print its record as text or JSON.

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use blindhunk_repo::classify::Class;
use blindhunk_repo::git::{DotGitFault, Git, GitError};
use blindhunk_repo::record::{ComparisonReason, SelectionMode, SnapshotRecord};
use blindhunk_repo::snapshot::{self, Query, Refusal, Selection, SnapshotError};
use blindhunk_repo::store::{Location, Store, StoreError};
use serde::Serialize;
use serde_json::json;

use crate::cli::{CliError, ErrorCode, Format, SnapshotArgs};
use crate::render::{cell, write_report};

impl From<Refusal> for CliError {
    fn from(r: Refusal) -> Self {
        let remedy = match &r {
            Refusal::DamagedHead(_) => Some(
                "run `git fsck` in the repository and repair the HEAD file, the branch ref or the file git names, then rerun `blindhunk snapshot`",
            ),
            // The list it names is empty: say what fills it.
            Refusal::UnknownTaskStart { known, .. } if known.is_empty() => Some(
                "no task start was captured here, so `details.task_start_ids` is empty: run `blindhunk snapshot --capture-task-start`, then use the ID it prints",
            ),
            _ => None,
        };
        let (code, details) = match &r {
            Refusal::Conflicting(a, b) => (
                ErrorCode::ConflictingArguments,
                Some(json!({"arguments": [a, b]})),
            ),
            Refusal::InvalidArgument(_) => (ErrorCode::InvalidArgument, None),
            Refusal::InvalidRevision(rev) => {
                (ErrorCode::InvalidRevision, Some(json!({"revision": rev})))
            }
            Refusal::DamagedHead(_) => (
                ErrorCode::InvalidRevision,
                Some(json!({"revision": "HEAD"})),
            ),
            Refusal::MissingMergeBase { base, head } => (
                ErrorCode::MissingMergeBase,
                Some(json!({"base": base, "head": head})),
            ),
            Refusal::ShallowHistory(rev) => {
                (ErrorCode::ShallowHistory, Some(json!({"revision": rev})))
            }
            Refusal::UnknownTaskStart { id, known } => (
                ErrorCode::UnknownTaskStart,
                Some(json!({"task_start_id": id, "task_start_ids": known})),
            ),
        };
        Self {
            details,
            remedy,
            ..Self::new(code, r.to_string())
        }
    }
}

impl From<StoreError> for CliError {
    fn from(e: StoreError) -> Self {
        let code = match e {
            StoreError::Busy(_) => ErrorCode::StoreBusy,
            StoreError::Store(_) => ErrorCode::StoreError,
        };
        Self::new(code, e.to_string())
    }
}

impl From<SnapshotError> for CliError {
    fn from(e: SnapshotError) -> Self {
        match e {
            SnapshotError::Io { .. } => Self::new(ErrorCode::IoError, e.to_string()),
            SnapshotError::Git(ref git) => Self {
                remedy: git_remedy(git),
                ..Self::new(ErrorCode::GitFailed, e.to_string())
            },
            SnapshotError::Refused(r) => r.into(),
            SnapshotError::Store(e) => e.into(),
        }
    }
}

/// The remedy of a Git failure with a cause of its own; a missing or old git, and any other
/// failure, takes the general one.
fn git_remedy(e: &GitError) -> Option<&'static str> {
    match e {
        // A `.git` may hold the only copy of a history: no remedy gives it up.
        GitError::UnusableDotGit { fault, .. } => Some(match fault {
            DotGitFault::Bare => {
                "run blindhunk in a linked worktree of this repository (`git worktree list` shows them), or, if the directory is meant to be its work tree, unset the flag with `git config core.bare false`"
            }
            DotGitFault::NoWorkTree => {
                "unset it with `git config --file <that config file> --unset core.worktree` (plain `git config` fails while it names nothing), then rerun `blindhunk snapshot`"
            }
            DotGitFault::TargetGone => {
                "restore the directory that the `.git` named in the message points to, or run `git worktree repair` in the main repository, then rerun `blindhunk snapshot`"
            }
            DotGitFault::Unreadable => {
                "make the `.git` named in the message readable by the user who runs blindhunk, then rerun `blindhunk snapshot`"
            }
            DotGitFault::Inside => "run `blindhunk snapshot` on a directory of the work tree",
            DotGitFault::Other => {
                "check `HEAD`, `objects`, `refs` and `config` of the repository named in the message and run `git fsck` there (use a newer git if it does not know the repository format), then rerun `blindhunk snapshot`"
            }
        }),
        GitError::ForeignWorkTree(_) => Some(
            "unset `core.worktree` (`git config --unset core.worktree`) in that repository, then rerun `blindhunk snapshot`",
        ),
        // Only Git's own message tells this cause.
        GitError::Failed { stderr, .. } if stderr.contains("detected dubious ownership") => Some(
            "run blindhunk as the owner of the checkout, or give the checkout to the user who runs it; blindhunk does not read `safe.directory`",
        ),
        _ => None,
    }
}

/// The serde tag of a unit enum value (`directory`, `present`, ...).
fn tag<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => s,
        _ => String::new(),
    }
}

/// The resolved base and head, one line each (`head` is `worktree` or `index` when no commit).
fn revisions(record: &SnapshotRecord) -> String {
    let selection = &record.selection;
    let side = |rev: &Option<blindhunk_repo::record::RevisionRef>| {
        rev.as_ref()
            .map(|r| format!("{} {}", cell(&r.spec), r.commit))
    };
    let head = side(&selection.head).unwrap_or_else(|| {
        match selection.mode {
            SelectionMode::Staged => "index",
            _ => "worktree",
        }
        .into()
    });
    let mut out = format!(
        "base {}\nhead {head}",
        side(&selection.base).unwrap_or_else(|| "-".into())
    );
    if let Some(id) = &selection.task_start_id {
        let _ = write!(out, "\ntask-start {id}");
    }
    out
}

pub fn text(record: &SnapshotRecord) -> String {
    let root = &record.root;
    let mut out = format!(
        "root {} {} {} worktree {}\ncomparison {}",
        root.root_id,
        cell(&root.root_alias),
        tag(&root.kind),
        root.worktree_id,
        tag(&record.comparison.status),
    );
    if let Some(reason) = &record.comparison.reason {
        let _ = write!(out, ": {}", tag(reason));
    }
    if record.selection.mode != SelectionMode::Directory {
        let _ = write!(out, "\n{}", revisions(record));
    }
    out.push_str("\nstatus\tmode\tpath\tincomplete\n");
    for e in &record.entries {
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}",
            tag(&e.status),
            e.new_mode.or(e.old_mode).map_or("-", |m| m.as_str()),
            cell(&e.path),
            e.incomplete.map_or("-", |r| r.as_str()),
        );
    }
    let sides = [
        ("base", &record.identities.base),
        ("head", &record.identities.head),
        ("staged", &record.identities.staged),
        ("unstaged", &record.identities.unstaged),
    ];
    for (side, identities) in sides {
        for class in Class::ALL {
            if let Some(id) = identities.as_ref().and_then(|i| i.0.get(&class)) {
                let _ = writeln!(out, "identity {side} {} {id}", class.as_str());
            }
        }
    }
    out
}

fn in_work_tree(dir: &Path) -> bool {
    Git::new(dir)
        .and_then(|git| git.toplevel())
        .is_ok_and(|top| top.is_some())
}

pub fn execute(args: &SnapshotArgs, out: &mut dyn Write) -> Result<u8, CliError> {
    let cwd;
    let dir = match &args.path {
        Some(path) => path.as_path(),
        None => {
            cwd = std::env::current_dir().map_err(|e| {
                CliError::new(
                    ErrorCode::IoError,
                    format!("cannot read the current directory: {e}"),
                )
            })?;
            Path::new(&cwd)
        }
    };
    let query = Query {
        staged: args.staged,
        base: args.base.clone(),
        head: args.head.clone(),
        merge_base: args.merge_base,
        commit: args.commit.clone(),
        task_start: args.task_start.clone(),
        capture_task_start: args.capture_task_start,
        include_untracked: args.include_untracked,
        paths: args.paths.clone(),
    }
    // Refuse before anything touches the store.
    .validate()
    .map_err(CliError::from)?;
    // Only the task-start modes read or write the store, and only inside a Git work tree: a
    // refusal for anything else creates nothing.
    let store = (query.capture_task_start || query.task_start.is_some())
        .then(|| in_work_tree(dir))
        .filter(|inside| *inside)
        .map(|_| Store::open(&Location::from_env()?))
        .transpose()?;
    let snapshot = snapshot::resolve(dir, &Selection::Query(query), store.as_ref())?;
    let body = match args.format() {
        Format::Json => {
            let mut json =
                serde_json::to_string_pretty(&snapshot.record).expect("record serializes");
            json.push('\n');
            json
        }
        Format::Text => text(&snapshot.record),
    };
    // The directory identities are still printed when git is missing; the comparison is not.
    let code = if snapshot.record.comparison.reason == Some(ComparisonReason::GitUnavailable) {
        2
    } else {
        0
    };
    write_report(out, &body, "snapshot", code)
}
