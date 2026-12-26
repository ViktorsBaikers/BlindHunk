//! `blindhunk data export|purge`: handlers and text/JSON rendering over `blindhunk_repo::store::{export, purge}`.

use std::fmt::Write as _;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use blindhunk_repo::store::purge::{self, Applied, PurgePlan, PurgeScope};
use blindhunk_repo::store::{ALIAS_REFUSED, Location, RootError, export, publish_new};
use serde::Serialize;

use crate::cli::{CliError, DataArgs, DataCommand, ErrorCode, ExportArgs, Format, PurgeArgs};
use crate::render::{cell, write_report};

fn root_err(e: RootError) -> CliError {
    let by_alias = matches!(&e, RootError::Store(e) if e.to_string().starts_with(ALIAS_REFUSED));
    let mut error = CliError::from_root(e, "root");
    if by_alias {
        error.remedy = Some(
            "pass a full root ID as `--root` to `blindhunk data`; `blindhunk data purge --all` lists the roots and deletes nothing",
        );
    }
    error
}

fn io_err(path: &Path, e: &std::io::Error) -> CliError {
    crate::io_error(path, e)
}

/// Refuses an existing output (a symlink counts, dangling or not). Symlinked parent directories are fine.
fn check_output(path: &Path) -> Result<(), CliError> {
    if fs::symlink_metadata(path).is_ok() {
        return Err(io_err(path, &ErrorKind::AlreadyExists.into()));
    }
    Ok(())
}

#[derive(Serialize)]
struct ExportReport<'a> {
    output: &'a str,
    roots: usize,
    runs: usize,
    task_starts: usize,
    bytes: usize,
}

fn export_cmd(args: &ExportArgs, format: Format) -> Result<String, CliError> {
    let path = args.output.as_path();
    check_output(path)?;
    let location = Location::from_env()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let archive = export::export(
        &location,
        args.opts.root.as_deref(),
        &crate::demo::rfc3339(now),
    )
    .map_err(root_err)?;
    let mut body = serde_json::to_vec_pretty(&archive).expect("archive serializes");
    body.push(b'\n');
    // Temp file + hard link: the final name never holds a partial archive and is never replaced.
    publish_new(path, &body).map_err(|e| io_err(path, &e))?;
    let shown = path.display().to_string();
    let report = ExportReport {
        output: &shown,
        roots: archive.roots.len(),
        runs: archive.roots.iter().map(|r| r.runs.len()).sum(),
        task_starts: archive.roots.iter().map(|r| r.task_starts.len()).sum(),
        bytes: body.len(),
    };
    Ok(match format {
        Format::Json => format!(
            "{}\n",
            serde_json::to_string_pretty(&report).expect("serializes")
        ),
        Format::Text => format!(
            "exported {} roots ({} runs, {} task starts, {} bytes) to {}\n",
            report.roots,
            report.runs,
            report.task_starts,
            report.bytes,
            cell(&shown)
        ),
    })
}

#[derive(Serialize)]
struct PurgeReport<'a> {
    applied: bool,
    message: &'static str,
    #[serde(flatten)]
    plan: &'a PurgePlan,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'a Applied>,
}

fn purge_text(r: &PurgeReport) -> String {
    let p = r.plan;
    let verb = if r.applied { "deleted" } else { "would delete" };
    let noun = if p.root_count == 1 { "root" } else { "roots" };
    let mut out = format!("{verb} {} {noun}, {} bytes\n", p.root_count, p.bytes);
    for root in &p.roots {
        let show = |v: &Option<String>| v.as_deref().map_or_else(|| "-".into(), cell);
        let _ = writeln!(
            out,
            "root {} {} {}\n  runs {}, task starts {}, cache entries {}, bytes {}",
            cell(&root.root.root_id),
            show(&root.root.root_alias),
            show(&root.root.root_path),
            root.runs,
            root.task_starts,
            root.cache_entries,
            root.bytes
        );
    }
    for u in &p.unmarked {
        let _ = writeln!(
            out,
            "left untouched, not a blindhunk store: {} {}",
            cell(&u.path),
            u.reason
        );
    }
    for s in &p.pending {
        let what = match s.reason {
            None => "pending install".into(),
            Some(purge::LOG_BESIDE_EMPTIED) => "log beside an emptied setup database".into(),
            Some(purge::NOT_A_FILE) => "setup database is not a regular file".into(),
            Some(purge::LOG_WITHOUT_DATABASE) => "log without a setup database".into(),
            Some(reason) => format!("setup database not read ({reason})"),
        };
        let _ = writeln!(
            out,
            "{what}: {} scope {} {}",
            s.scope,
            s.root_id.as_deref().map_or_else(|| "-".into(), cell),
            cell(&s.database)
        );
    }
    let waiting = |scope| {
        p.pending
            .iter()
            .any(|s| s.reason.is_none() && s.scope == scope)
    };
    let of = |reason: &'static str| {
        p.pending
            .iter()
            .filter(move |s| s.reason == Some(reason))
            .map(|s| cell(&s.database))
    };
    let lost: Vec<String> = of(purge::LOG_BESIDE_EMPTIED)
        .map(|db| format!("`{db}-wal`"))
        .collect();
    let unfit: Vec<String> = of(purge::NOT_A_FILE).map(|db| format!("`{db}`")).collect();
    let repairs: Vec<&str> = [
        (
            "project",
            "`blindhunk install repair --yes` in that repository",
        ),
        ("user", "`blindhunk install repair --scope user --yes`"),
    ]
    .into_iter()
    .filter_map(|(scope, repair)| waiting(scope).then_some(repair))
    .collect();
    if !repairs.is_empty() {
        let _ = writeln!(
            out,
            "`--yes` deletes nothing while an install is pending; run {} first",
            repairs.join(" and ")
        );
    }
    if !lost.is_empty() {
        let _ = writeln!(
            out,
            "`--yes` deletes nothing while a log lies beside an emptied setup database; move {} aside and keep it, out of this directory",
            lost.join(" and ")
        );
    }
    if !unfit.is_empty() {
        let _ = writeln!(
            out,
            "`--yes` deletes nothing while a setup database is not a regular file; `blindhunk doctor` in its repository says how to replace {}",
            unfit.join(" and ")
        );
    }
    if r.result.is_none() {
        for db in of(purge::LOG_WITHOUT_DATABASE) {
            let _ = writeln!(
                out,
                "`--yes` deletes `{db}-wal`: the setup database that it belongs to is gone"
            );
        }
        out.push_str(
            "the install journal goes too: remove the installed blocks first with `blindhunk install uninstall`\n",
        );
    }
    let _ = writeln!(out, "export hint: {}", p.export_hint);
    match r.result {
        Some(done) => {
            let _ = writeln!(out, "{} files deleted", done.files_removed);
            for kept in &done.kept {
                let _ = writeln!(out, "kept: {}", cell(kept));
            }
            for id in &done.remaining_roots {
                let _ = writeln!(out, "still present: {}", cell(id));
            }
        }
        None if repairs.is_empty() && lost.is_empty() && unfit.is_empty() && !p.denied => {
            out.push_str("nothing deleted; rerun with --yes to delete these roots\n");
        }
        None => out.push_str("nothing deleted\n"),
    }
    out
}

fn purge_cmd(args: &PurgeArgs, format: Format) -> Result<String, CliError> {
    let location = Location::from_env()?;
    let scope = match (&args.opts.root, args.all) {
        (Some(root), false) => PurgeScope::Root(root),
        _ => PurgeScope::All,
    };
    let plan = purge::plan(&location, scope).map_err(root_err)?;
    let result = if args.yes {
        Some(purge::apply(&plan)?)
    } else {
        None
    };
    if let Some(done) = result
        .as_ref()
        .filter(|d| !d.remaining_roots.is_empty() || d.remaining_user.is_some())
    {
        // Everything deletable is gone, but a root or `user/` is still there: a rerun must be told.
        let again = match scope {
            PurgeScope::Root(_) => format!("--root {}", done.remaining_roots.join(", ")),
            PurgeScope::All => "--all".into(),
        };
        let mut left = Vec::new();
        if !done.remaining_roots.is_empty() {
            left.push(format!("root(s) {}", done.remaining_roots.join(", ")));
        }
        if let Some(user) = &done.remaining_user {
            left.push(format!("the user scope directory `{user}`"));
        }
        let mut e = CliError::new(
            ErrorCode::StoreError,
            format!(
                "purge incomplete: {} still present ({} files deleted); kept: {}; remove the unknown files, then rerun `blindhunk data purge {again} --yes`",
                left.join(" and "),
                done.files_removed,
                if done.kept.is_empty() {
                    "-".into()
                } else {
                    done.kept.join("; ")
                }
            ),
        );
        let mut details = serde_json::json!({
            "remaining_roots": done.remaining_roots,
            "kept": done.kept,
            "files_removed": done.files_removed,
        });
        if let Some(user) = &done.remaining_user {
            details["remaining_user"] = serde_json::json!(user);
        }
        e.details = Some(Box::new(details));
        return Err(e);
    }
    let report = PurgeReport {
        applied: args.yes,
        message: if args.yes {
            "deleted"
        } else {
            "nothing deleted"
        },
        plan: &plan,
        result: result.as_ref(),
    };
    Ok(match format {
        Format::Json => format!(
            "{}\n",
            serde_json::to_string_pretty(&report).expect("serializes")
        ),
        Format::Text => purge_text(&report),
    })
}

pub fn execute(args: &DataArgs, out: &mut dyn Write) -> Result<u8, CliError> {
    let format = args.format();
    let body = match &args.command {
        DataCommand::Export(e) => export_cmd(e, format)?,
        DataCommand::Purge(p) => purge_cmd(p, format)?,
    };
    write_report(out, &body, "data report", 0)
}
