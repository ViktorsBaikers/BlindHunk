//! `blindhunk snapshot`: resolve a snapshot and print its record as text or JSON.

use std::fmt::Write as _;
use std::io::{ErrorKind, Write};
use std::path::Path;

use blindhunk_repo::classify::Class;
use blindhunk_repo::record::SnapshotRecord;
use blindhunk_repo::snapshot::{self, Selection, SnapshotError};
use serde::Serialize;

use crate::cli::{CliError, ErrorCode, Format, SnapshotArgs};
use crate::render::escape;

impl From<SnapshotError> for CliError {
    fn from(e: SnapshotError) -> Self {
        match e {
            SnapshotError::Io { .. } => Self::new(ErrorCode::IoError, e.to_string()),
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
    let snapshot = snapshot::resolve(dir, &Selection::Directory)?;
    let body = match args.format() {
        Format::Json => {
            let mut json =
                serde_json::to_string_pretty(&snapshot.record).expect("record serializes");
            json.push('\n');
            json
        }
        Format::Text => text(&snapshot.record),
    };
    match out.write_all(body.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(0),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(0),
        Err(e) => Err(CliError::new(
            ErrorCode::IoError,
            format!("cannot write snapshot: {e}"),
        )),
    }
}
