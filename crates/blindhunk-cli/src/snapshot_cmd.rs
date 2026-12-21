//! `blindhunk snapshot`: resolve a snapshot and print its record as text or JSON.

use std::fmt::Write as _;
use std::io::{ErrorKind, Write};
use std::path::Path;

use blindhunk_repo::classify::Class;
use blindhunk_repo::record::{ComparisonReason, SelectionMode, SnapshotRecord};
use blindhunk_repo::snapshot::{self, Selection, SnapshotError};
use serde::Serialize;

use crate::cli::{CliError, ErrorCode, Format, SnapshotArgs};
use crate::render::escape;

impl From<SnapshotError> for CliError {
    fn from(e: SnapshotError) -> Self {
        match e {
            SnapshotError::Io { .. } => Self::new(ErrorCode::IoError, e.to_string()),
            SnapshotError::Git(_) => Self::new(ErrorCode::GitFailed, e.to_string()),
        }
    }
}

/// The serde tag of a unit enum value (`directory`, `present`, ...).
fn tag<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => s,
        _ => String::new(),
    }
}

/// Escapes control characters and bidi marks, newlines included, so one record stays one line.
fn cell(s: &str) -> String {
    escape(s).replace('\n', "\\u{a}")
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
    format!(
        "base {}\nhead {head}",
        side(&selection.base).unwrap_or_else(|| "-".into())
    )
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
    let selection = if args.staged {
        Selection::Staged
    } else {
        Selection::Worktree
    };
    let snapshot = snapshot::resolve(dir, &selection, None)?;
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
    match out.write_all(body.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(code),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(code),
        Err(e) => Err(CliError::new(
            ErrorCode::IoError,
            format!("cannot write snapshot: {e}"),
        )),
    }
}
