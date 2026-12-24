//! `blindhunk doctor`: what this repository and machine have ready, as text or `doctor.v1` JSON.
//! It reads names and the store read-only, and starts no program but the hardened git.

mod repo;

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;

use blindhunk_core::doctor::{
    DoctorReport, Domain, DomainName, Root, RootKind, SCHEMA_VERSION, Tier,
};
use blindhunk_repo::record;
use blindhunk_repo::store::{Location, StoreError};

use super::paths;
use crate::cli::{CliError, DoctorArgs, ErrorCode, Format};
use crate::render::write_report;

/// What the report is made from. Only [`execute`] takes it from the process.
pub struct Ctx {
    /// For the discovery of host files; `None` while `HOME` is unset.
    pub home: Option<PathBuf>,
    pub cwd: PathBuf,
    /// Of the user's configuration, or why it cannot be located.
    pub config_dir: Result<PathBuf, StoreError>,
    /// The store's data and cache directories, or why they cannot be located.
    pub data: Result<Location, StoreError>,
    /// The `PATH` in which the runners are looked up.
    pub path: OsString,
}

pub fn execute(
    args: &DoctorArgs,
    out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8, CliError> {
    let refused = |message| Err(CliError::new(ErrorCode::InvalidArgument, message));
    match &args.fix {
        Some(Some(id)) if id.is_empty() => {
            return refused("`--fix` takes a fix ID or no value, not an empty one");
        }
        Some(_) => return refused("`blindhunk doctor --fix` is not built yet"),
        None if args.yes => {
            return refused("`--yes` applies what `--fix` previews: add `--fix`");
        }
        None => {}
    }
    let cwd = std::env::current_dir().map_err(|e| {
        let why = format!("cannot find the current directory: {e}");
        CliError::new(ErrorCode::IoError, why)
    })?;
    let ctx = Ctx {
        home: std::env::var_os("HOME").map(PathBuf::from),
        cwd,
        config_dir: paths::config_dir(),
        data: Location::from_env(),
        path: std::env::var_os("PATH").unwrap_or_default(),
    };
    let report = report(&ctx)?;
    let body = match args.format() {
        Format::Json => {
            let json = serde_json::to_string_pretty(&report)
                .map_err(|e| CliError::new(ErrorCode::IoError, e.to_string()))?;
            json + "\n"
        }
        Format::Text => text(&report),
    };
    write_report(out, &body, "the doctor report", 0)
}

/// The report of `ctx`. Nothing is created or changed.
pub fn report(ctx: &Ctx) -> Result<DoctorReport, CliError> {
    let root = paths::repo_root(&ctx.cwd).map_err(repo::git_failed)?;
    let root_id = paths::root_id(&root).map_err(repo::git_failed)?;
    let mut domains = repo::domains(ctx, &root)?;
    // These three have no detector yet: present, and empty.
    domains.extend(
        [DomainName::Policy, DomainName::Adapters, DomainName::Hooks]
            .map(|name| Domain::new(name, Vec::new())),
    );
    Ok(DoctorReport {
        schema_version: SCHEMA_VERSION.to_owned(),
        tier: Tier::Inspect,
        root: Root {
            path: repo::shown_path(&root.path),
            root_id,
            kind: match root.kind {
                record::RootKind::Git => RootKind::Git,
                record::RootKind::Directory => RootKind::Directory,
            },
        },
        domains,
        fixes: None,
        applied: None,
    })
}

/// Every text of the report was bounded and escaped when it was made.
fn text(report: &DoctorReport) -> String {
    let kind = match report.root.kind {
        RootKind::Git => "git",
        RootKind::Directory => "directory",
    };
    let mut out = format!(
        "{} (tier inspect)\nroot: {} ({kind}, {})\n",
        report.schema_version, report.root.path, report.root.root_id
    );
    for domain in &report.domains {
        // Writing into a `String` cannot fail.
        let _ = writeln!(
            out,
            "\n{}: {} of {} available, {} unknown",
            domain.name.as_str(),
            domain.numerator,
            domain.denominator,
            domain.unknown
        );
        for item in &domain.items {
            let _ = write!(out, "  {:<12} {}", item.status.as_str(), item.id);
            if let Some(version) = &item.version {
                let _ = write!(out, " (version {version})");
            }
            if let Some(path) = item.path.as_ref().filter(|path| **path != item.id) {
                let _ = write!(out, " at {path}");
            }
            if let Some(why) = item.detail.as_ref().or(item.reason.as_ref()) {
                let _ = write!(out, ": {why}");
            }
            out.push('\n');
            if let Some(remedy) = &item.remedy {
                let _ = writeln!(out, "    remedy: {remedy}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::cli::{Cli, Command};

    /// Until SLICE-010 builds the fixes.
    #[test]
    fn a_fix_is_refused() {
        for line in [
            &["--fix"][..],
            &["--fix", "--yes"],
            &["--fix", "prepare-python"],
            &["--fix", "prepare-python", "--yes"],
        ] {
            let words = ["blindhunk", "doctor"].iter().chain(line);
            let Command::Doctor(args) = Cli::try_parse_from(words).unwrap().command else {
                panic!("not doctor");
            };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let refused = execute(&args, &mut out, &mut err).unwrap_err();
            assert_eq!(refused.code, ErrorCode::InvalidArgument, "{line:?}");
            assert_eq!(refused.message, "`blindhunk doctor --fix` is not built yet");
            assert!(out.is_empty());
        }
    }

    /// Until SLICE-007 finds what they list.
    #[test]
    fn policy_adapters_and_hooks_are_empty() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().canonicalize().unwrap();
        let data = Location {
            data: at.join("data"),
            cache: at.join("cache"),
        };
        let ctx = Ctx {
            home: None,
            cwd: at.clone(),
            config_dir: Ok(at.join("config")),
            data: Ok(data),
            path: OsString::new(),
        };
        let report = report(&ctx).unwrap();
        let empty = [DomainName::Policy, DomainName::Adapters, DomainName::Hooks];
        for name in empty {
            let domain = report.domains.iter().find(|d| d.name == name).unwrap();
            assert!(domain.items.is_empty(), "{}", name.as_str());
        }
    }
}
