//! `blindhunk config explain|approve`.

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use blindhunk_repo::store::Location;
use serde::Serialize;
use serde_json::json;

use super::approval::{self, RepoState, show};
use super::config::{Effective, Entry, KEYS, Layer};
use super::install::policy_word;
use super::paths::{self, RepoRoot};
use crate::cli::{CliError, ConfigAction, ConfigArgs, ErrorCode, Format};
use crate::render::{cell, write_report};

fn repo_root() -> Result<RepoRoot, CliError> {
    let cwd = std::env::current_dir().map_err(|e| {
        CliError::new(
            ErrorCode::IoError,
            format!("cannot read the current directory: {e}"),
        )
    })?;
    paths::repo_root(&cwd).map_err(|e| paths::git_failed(&e))
}

fn pretty(value: &serde_json::Value) -> String {
    format!("{value:#}\n")
}

/// One key of the JSON report.
#[derive(Serialize)]
struct Row<'a> {
    key: &'static str,
    #[serde(flatten)]
    entry: &'a Entry,
}

/// Every key with its value, origin, file, digest and bounding layer, in the schema's order.
fn rows(effective: &Effective) -> impl Iterator<Item = Row<'_>> {
    KEYS.iter().filter_map(|key| {
        let entry = effective.get(key.name)?;
        Some(Row {
            key: key.name,
            entry,
        })
    })
}

pub fn explain(
    args: &ConfigArgs,
    out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8, CliError> {
    let policy = match &args.action {
        ConfigAction::Explain { policy } => policy.as_deref(),
        ConfigAction::Approve => None,
    };
    // The rerun in a remedy is of this run, with its policy.
    explained(args, policy, out).map_err(|mut error| {
        error.flags = policy.map(|policy| Box::new(policy_word(policy)));
        error
    })
}

fn explained(
    args: &ConfigArgs,
    policy: Option<&Path>,
    out: &mut dyn Write,
) -> Result<u8, CliError> {
    let root = repo_root()?;
    let fix = "fix the file named in the message, then rerun {run}";
    let (effective, state) =
        approval::effective_for(&root, policy).map_err(|e| approval::config_failed(e, fix))?;
    let data = Location::from_env()?;
    let id = paths::root_id(&root).map_err(|e| paths::git_failed(&e))?;
    let (state, digest, why, approvable) = match state {
        RepoState::Absent => ("absent", None, approval::unread(&data, &id)?, false),
        RepoState::Untrusted { digest, why } => {
            ("untrusted (not applied)", Some(digest), why, true)
        }
        RepoState::Applied { digest } => ("applied", Some(digest), None, false),
        RepoState::Invalid(e) => return Err(approval::config_failed(e, fix)),
    };
    // In every state: a guessed root, a store that is never read, approvals that cannot be read.
    let unsure = paths::refuse_unsure_root(&root).err().map(|e| e.message);
    let fault = approval::store_fault(&data, &id)?;
    let reason = unsure.or(fault).or(why);
    let path = root.path.join(approval::FILE);
    let path = path.to_string_lossy();
    let body = if args.format() == Format::Json {
        pretty(&json!({
            "repo": {"state": state, "path": path, "digest": digest, "reason": reason},
            "keys": rows(&effective).collect::<Vec<_>>(),
        }))
    } else {
        let mut text = format!("repo: {state}\n  file: {}\n", cell(&path));
        if let Some(digest) = &digest {
            let _ = writeln!(text, "  digest: {digest}");
        }
        if let Some(reason) = &reason {
            let _ = writeln!(text, "  reason: {reason}");
        } else if approvable {
            text.push_str("  check the file, then run `blindhunk config approve` to apply it\n");
        }
        text.push_str("keys:\n");
        for row in rows(&effective) {
            line(&mut text, &row);
        }
        text
    };
    write_report(out, &body, "configuration", 0)
}

fn line(text: &mut String, Row { key, entry }: &Row<'_>) {
    let _ = write!(
        text,
        "  {key} = {} [{}]",
        entry.value,
        entry.origin.as_str()
    );
    if let Some(path) = &entry.path {
        let _ = write!(text, " file: {}", cell(&path.display().to_string()));
    }
    if let Some(digest) = &entry.digest {
        let _ = write!(text, " digest: {digest}");
    }
    if let Some(by) = entry.bounded_by {
        let _ = write!(text, ", bounded by {}", by.as_str());
        // DEC-043: a looser policy value changes nothing by itself.
        if by == Layer::Policy && entry.origin == Layer::Builtin {
            text.push_str(": the policy permits a looser value, so the built-in default stays");
        }
    }
    text.push('\n');
}

pub fn approve(
    args: &ConfigArgs,
    out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8, CliError> {
    let root = repo_root()?;
    let data = Location::from_env()?;
    let text = args.format() == Format::Text;
    let (path, digest) = approval::approve_file(&root, &data, |path, digest| {
        let path = cell(&path.display().to_string());
        // With `--json` the document comes after the record; only its way out is checked here.
        let shown = if text {
            format!("approving {path}\n  digest: {digest}\n")
        } else {
            String::new()
        };
        show(out, &shown).map_err(|e| {
            let mut error = CliError::new(
                ErrorCode::IoError,
                format!("cannot write the path and digest of {path}, so nothing was approved: {e}"),
            );
            error.remedy =
                Some("make standard output writable, then rerun `blindhunk config approve`");
            error
        })
    })?;
    let body = if text {
        "approved\n".to_owned()
    } else {
        pretty(&json!({"path": path.to_string_lossy(), "digest": digest}))
    };
    write_report(out, &body, "approval", 0).map_err(|mut e| {
        e.message = format!("the approval is recorded, but {}", e.message);
        e
    })
}
