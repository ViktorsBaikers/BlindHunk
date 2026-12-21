//! `blindhunk cache stats|prune|repair`: handlers and text/JSON rendering over
//! `blindhunk_repo::cache::maintenance`.

use std::fmt::Write as _;
use std::io::{ErrorKind, Write};

use blindhunk_repo::cache::maintenance::{
    self, MaintenanceError, PrunePolicy, PruneReport, RepairReport, RootRef, Stats,
};
use blindhunk_repo::store::Location;
use serde::Serialize;
use serde_json::json;

use crate::cli::{CacheArgs, CacheCommand, CliError, ErrorCode, Format};
use crate::render::escape;

impl From<MaintenanceError> for CliError {
    fn from(e: MaintenanceError) -> Self {
        let ids = |roots: &[RootRef]| roots.iter().map(|r| r.root_id.clone()).collect::<Vec<_>>();
        match e {
            MaintenanceError::Store(e) => e.into(),
            MaintenanceError::NoRoot { selector, known } => Self {
                details: Some(json!({"root": selector, "root_ids": ids(&known)})),
                ..Self::new(
                    ErrorCode::InvalidArgument,
                    format!("no cache root matches `{}`", cell(&selector)),
                )
            },
            MaintenanceError::Ambiguous { selector, roots } => Self {
                details: Some(json!({
                    "root": selector,
                    "root_ids": ids(&roots),
                    "paths": roots.iter().map(|r| r.root_path.clone()).collect::<Vec<_>>(),
                })),
                ..Self::new(
                    ErrorCode::AmbiguousRoot,
                    format!(
                        "the alias `{}` names {} roots; pass a full root ID",
                        cell(&selector),
                        roots.len()
                    ),
                )
            },
        }
    }
}

/// Escapes control and bidi characters, newlines included, so one record stays one line.
fn cell(s: &str) -> String {
    escape(s).replace('\n', "\\u{a}")
}

fn label(r: &RootRef) -> String {
    format!(
        "{} {} {}",
        cell(&r.root_id),
        r.root_alias.as_deref().map_or_else(|| "-".into(), cell),
        r.root_path.as_deref().map_or_else(|| "-".into(), cell),
    )
}

fn stats_text(s: &Stats) -> String {
    let mut out = format!(
        "data dir: {}\ncache dir: {}\nroots: {}, entries: {}, bytes: {}\n",
        cell(&s.data_dir),
        cell(&s.cache_dir),
        s.roots.len(),
        s.entries,
        s.bytes
    );
    let when = |t: Option<i64>| t.map_or_else(|| "-".into(), |t| t.to_string());
    for r in &s.roots {
        let _ = writeln!(
            out,
            "root {}\n  entries {}, bytes {}, oldest used_at {}, newest used_at {}",
            label(&r.root),
            r.entries,
            r.bytes,
            when(r.oldest_used_at),
            when(r.newest_used_at)
        );
    }
    out
}

fn prune_text(p: &PruneReport) -> String {
    let verb = if p.applied { "deleted" } else { "would delete" };
    let mut out = format!(
        "{verb} {} entries, {} bytes, in {} roots (retain {} days, max bytes {})\n",
        if p.applied { p.deleted } else { p.entry_count },
        p.bytes,
        p.roots.len(),
        p.retain_days,
        p.max_bytes.map_or_else(|| "-".into(), |m| m.to_string()),
    );
    if !p.entries.is_empty() {
        out.push_str("used_at\troot\tkey\tbytes\tcomponent\n");
    }
    for e in &p.entries {
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}",
            e.used_at,
            cell(&e.root_id),
            cell(&e.key),
            e.bytes,
            cell(&e.component)
        );
    }
    for r in &p.roots {
        let _ = writeln!(out, "affected root {}", label(r));
    }
    let _ = writeln!(out, "export hint: {}", p.export_hint);
    if p.applied {
        out.push_str("entries deleted\n");
    } else {
        out.push_str("nothing deleted; rerun with --yes to delete these entries\n");
    }
    out
}

fn repair_text(r: &RepairReport) -> String {
    let mut out = format!(
        "roots: {}, corrupt: {}, databases recreated: {}\n",
        r.roots.len(),
        r.corrupt,
        r.databases_recreated
    );
    for root in &r.roots {
        let _ = write!(
            out,
            "root {}\n  corrupt {}",
            label(&root.root),
            root.corrupt
        );
        if let Some(moved) = &root.database_moved_to {
            let _ = write!(out, ", unreadable database kept at {}", cell(moved));
        }
        out.push('\n');
    }
    out
}

fn render<T: Serialize>(format: Format, report: &T, text: impl FnOnce(&T) -> String) -> String {
    match format {
        Format::Json => {
            let mut json = serde_json::to_string_pretty(report).expect("report serializes");
            json.push('\n');
            json
        }
        Format::Text => text(report),
    }
}

pub fn execute(args: &CacheArgs, out: &mut dyn Write) -> Result<u8, CliError> {
    let location = Location::from_env()?;
    let opts = args.opts();
    let root = opts.root.as_deref();
    let format = opts.format();
    let body = match &args.command {
        CacheCommand::Stats(_) => render(format, &maintenance::stats(&location, root)?, stats_text),
        CacheCommand::Prune(p) => {
            let policy = PrunePolicy {
                retain_days: p.retain_days,
                max_bytes: p.max_bytes,
                yes: p.yes,
            };
            render(
                format,
                &maintenance::prune(&location, root, &policy)?,
                prune_text,
            )
        }
        CacheCommand::Repair(_) => {
            render(format, &maintenance::repair(&location, root)?, repair_text)
        }
    };
    match out.write_all(body.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(0),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(0),
        Err(e) => Err(CliError::new(
            ErrorCode::IoError,
            format!("cannot write cache report: {e}"),
        )),
    }
}
