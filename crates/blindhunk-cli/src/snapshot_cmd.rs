//! `blindhunk snapshot`: resolve a snapshot and print its record as text or JSON.

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use blindhunk_repo::classify::Class;
use blindhunk_repo::git::{DotGitFault, Git, GitError};
use blindhunk_repo::record::{ComparisonReason, SelectionMode, SnapshotRecord};
use blindhunk_repo::snapshot::{self, Query, Refusal, Selection, SnapshotError, names_a_path};
use blindhunk_repo::store::{Location, Store, StoreError};
use serde::Serialize;
use serde_json::json;

use crate::cli::{CliError, ErrorCode, Format, SnapshotArgs};
use crate::render::{cell, write_report};

impl From<Refusal> for CliError {
    fn from(r: Refusal) -> Self {
        let remedy = match &r {
            Refusal::DamagedHead(_) => Some(
                "run `git fsck` in the repository and repair the HEAD file, the branch ref or the file git names, then rerun {run}",
            ),
            Refusal::InvalidRevision(rev) if rev.starts_with(":/") => Some(
                "search from a revision instead, as `<revision>^{/text}` (`HEAD^{/text}`), then rerun {run}",
            ),
            Refusal::InvalidRevision(rev) if names_a_path(rev) => Some(
                "give the revision alone, without `:<path>` (`--paths <path>`, relative to the repository root, {paths_effect}); for the index (`:<path>`) use `--staged`; in a `^{/text}` search write `.` for a `{` or `}` of the text; then rerun {run}",
            ),
            Refusal::WarnedRevision { .. } => Some(
                "give the ref by its full name (`refs/heads/<name>`, `refs/tags/<name>`, `refs/remotes/<remote>/<name>`), or give the full commit ID you mean, which works whatever the warning is about (a reflog, `<ref>@{…}`, for example); then rerun {run}",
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
            Refusal::InvalidRevision(rev) | Refusal::WarnedRevision { rev, .. } => {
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
            details: details.map(Box::new),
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

/// Git refuses a checkout of another user; the setup commands give the same remedy.
pub(crate) const DUBIOUS_OWNERSHIP_REMEDY: &str = "run blindhunk as the owner of the checkout, or give the checkout to the user who runs it; blindhunk does not read `safe.directory`";

/// The remedy of a Git failure with a cause of its own; a missing or old git, and any other
/// failure, takes the general one.
fn git_remedy(e: &GitError) -> Option<&'static str> {
    match e {
        // A `.git` may hold the only copy of a history: no remedy gives it up.
        GitError::UnusableDotGit { fault, .. } => Some(match fault {
            DotGitFault::Bare => {
                "run blindhunk in a linked worktree of this repository (`git worktree list` shows them), or, if the directory is meant to be its work tree, set `core.bare` to false in the file that `git config --show-origin --get core.bare` names"
            }
            DotGitFault::Inside => "run {run} on a directory of the work tree",
            DotGitFault::Other => {
                "check that what the message names is readable and, if it is a file, a regular one and not a link; a `.git` file (not a link to one) holds `gitdir: <path>` of an existing directory; in the repository check `HEAD`, `objects`, `refs` and `config`, also `core.worktree` (if it names nothing, run, from outside the repository, `git config --file <config> --unset core.worktree`), and run `git fsck`; an extension git does not know needs a newer git; then rerun {run}"
            }
        }),
        // HEAD's tree is read whatever is compared, so a HEAD that holds the path has to move.
        GitError::Repeated { tree: Some(_), .. } => Some(
            "`git fsck` reports such a tree; compare commits that do not hold it. If HEAD holds it: name a detached HEAD first (`git branch <keep> HEAD`), then run `git branch <new> <commit>` for a commit that does not and `git symbolic-ref HEAD refs/heads/<new>` (files and staged changes stay, and HEAD is then on `<new>`), then rerun {run}",
        ),
        GitError::Repeated { tree: None, .. } => Some(
            "keep a copy of the index (`cp \"$(git rev-parse --git-path index)\" <copy>`), then run `git -c core.fsmonitor=false --literal-pathspecs reset -- '<path>'` for that path from the top of the work tree (write a `'` of the path as `'\\''`): what is staged for it goes back to HEAD's version, other staged changes and all files stay; stage it again with `git -c core.fsmonitor=false --literal-pathspecs add -- '<path>'`, then rerun {run}",
        ),
        // A commit cannot be edited: only what it names can come back.
        GitError::ParentNotACommit { .. } => Some(
            "restore the object if it is missing, or compare two commits with `blindhunk {command} --base <A> --head <B>`",
        ),
        GitError::ForeignWorkTree(_) => Some(
            "unset `core.worktree` (`git config --unset core.worktree`) in that repository, then rerun {run}",
        ),
        // Only Git's own message tells this cause.
        GitError::Failed { stderr, .. } if stderr.contains("detected dubious ownership") => {
            Some(DUBIOUS_OWNERSHIP_REMEDY)
        }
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

/// Any other failure is left for the snapshot to report; after a time-out it would wait again.
fn in_work_tree(dir: &Path) -> Result<bool, SnapshotError> {
    match Git::new(dir).and_then(|git| git.toplevel()) {
        Err(e @ GitError::TimedOut(_)) => Err(e.into()),
        top => Ok(top.is_ok_and(|top| top.is_some())),
    }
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
    let task_start = query.capture_task_start || query.task_start.is_some();
    let store = (task_start && in_work_tree(dir)?)
        .then(|| Store::open(&Location::from_env()?))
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use blindhunk_repo::git::{DotGitFault, GitError};
    use blindhunk_repo::snapshot::{Refusal, SnapshotError};

    use crate::cli::CliError;

    fn failures() -> Vec<(CliError, &'static str)> {
        let git = |e: GitError| CliError::from(SnapshotError::Git(e));
        let dot_git = |fault| {
            git(GitError::UnusableDotGit {
                path: PathBuf::from("/r/.git"),
                fault,
                why: "w".into(),
            })
        };
        let repeated = |tree: Option<&str>| {
            git(GitError::Repeated {
                tree: tree.map(str::to_owned),
                path: b"p".to_vec(),
            })
        };
        vec![
            (
                Refusal::DamagedHead(None).into(),
                "run `git fsck` in the repository and repair the HEAD file, the branch ref or the file git names, then rerun `blindhunk snapshot`",
            ),
            (
                Refusal::InvalidRevision(":/x".into()).into(),
                "search from a revision instead, as `<revision>^{/text}` (`HEAD^{/text}`), then rerun `blindhunk snapshot`",
            ),
            (
                Refusal::InvalidRevision("HEAD:dir".into()).into(),
                "give the revision alone, without `:<path>` (`--paths <path>`, relative to the repository root, limits the result to it); for the index (`:<path>`) use `--staged`; in a `^{/text}` search write `.` for a `{` or `}` of the text; then rerun `blindhunk snapshot`",
            ),
            (
                Refusal::WarnedRevision {
                    rev: "v1".into(),
                    said: "ambiguous".into(),
                }
                .into(),
                "give the ref by its full name (`refs/heads/<name>`, `refs/tags/<name>`, `refs/remotes/<remote>/<name>`), or give the full commit ID you mean, which works whatever the warning is about (a reflog, `<ref>@{…}`, for example); then rerun `blindhunk snapshot`",
            ),
            (
                dot_git(DotGitFault::Inside),
                "run `blindhunk snapshot` on a directory of the work tree",
            ),
            (
                dot_git(DotGitFault::Other),
                "check that what the message names is readable and, if it is a file, a regular one and not a link; a `.git` file (not a link to one) holds `gitdir: <path>` of an existing directory; in the repository check `HEAD`, `objects`, `refs` and `config`, also `core.worktree` (if it names nothing, run, from outside the repository, `git config --file <config> --unset core.worktree`), and run `git fsck`; an extension git does not know needs a newer git; then rerun `blindhunk snapshot`",
            ),
            (
                repeated(Some("t")),
                "`git fsck` reports such a tree; compare commits that do not hold it. If HEAD holds it: name a detached HEAD first (`git branch <keep> HEAD`), then run `git branch <new> <commit>` for a commit that does not and `git symbolic-ref HEAD refs/heads/<new>` (files and staged changes stay, and HEAD is then on `<new>`), then rerun `blindhunk snapshot`",
            ),
            (
                repeated(None),
                "keep a copy of the index (`cp \"$(git rev-parse --git-path index)\" <copy>`), then run `git -c core.fsmonitor=false --literal-pathspecs reset -- '<path>'` for that path from the top of the work tree (write a `'` of the path as `'\\''`): what is staged for it goes back to HEAD's version, other staged changes and all files stay; stage it again with `git -c core.fsmonitor=false --literal-pathspecs add -- '<path>'`, then rerun `blindhunk snapshot`",
            ),
            (
                git(GitError::ParentNotACommit {
                    commit: "c".into(),
                    parent: "p".into(),
                }),
                "restore the object if it is missing, or compare two commits with `blindhunk snapshot --base <A> --head <B>`",
            ),
            (
                git(GitError::ForeignWorkTree(PathBuf::from("/e"))),
                "unset `core.worktree` (`git config --unset core.worktree`) in that repository, then rerun `blindhunk snapshot`",
            ),
        ]
    }

    #[test]
    fn remedies_name_the_command_that_failed() {
        for (error, printed) in failures() {
            let snapshot = error.in_command("snapshot");
            assert_eq!(snapshot.resolved_remedy(), printed, "{snapshot:?}");
        }
        for (error, printed) in failures() {
            let impact = error.in_command("impact");
            // Under `impact`, `--paths` picks targets and limits nothing.
            let printed = printed
                .replace("blindhunk snapshot", "blindhunk impact")
                .replace(
                    "limits the result to it",
                    "selects the symbols in it as targets",
                );
            assert_eq!(impact.resolved_remedy(), printed, "{impact:?}");
        }
    }
}
