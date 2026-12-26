//! `blindhunk doctor`: what this repository and machine have ready, as text or `doctor.v1` JSON.
//! It reads names and the store read-only, and starts no program but the hardened git.

mod adapters;
mod hooks;
mod hosts;
mod policy;
pub(super) mod repo;

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};

use blindhunk_core::doctor::{
    Applied, ApplyResult, DoctorReport, Domain, DomainName, Fix, FixKind, Item, Root, RootKind,
    SCHEMA_VERSION, Status, Tier,
};
use blindhunk_repo::record;
use blindhunk_repo::store::{Location, StoreError};

use self::adapters::{Adapters, journal};
use self::hooks::hooks;
use self::hosts::{home, host_files, no_home};
use self::repo::{rerun, shown_path};
use super::approval;
use super::fix::{self, Listed, Todo};
use super::install::policy_word;
use super::paths::{self, RepoRoot};
use super::registry::{self, AdapterEntry, Scope};
use crate::cli::{CliError, DoctorArgs, ErrorCode, Format, PrepareArgs};
use crate::prepare::Runtime;
use crate::render::{cell, clipped, shell_word, write_report};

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
    /// The trusted policy file of `--policy`.
    pub policy: Option<PathBuf>,
}

pub fn execute(
    args: &DoctorArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, CliError> {
    run(args, out, err).map_err(|error| of_run(args, error))
}

fn run(args: &DoctorArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<u8, CliError> {
    let refused = |message| Err(CliError::new(ErrorCode::InvalidArgument, message));
    match &args.fix {
        Some(Some(id)) if id.is_empty() => {
            return refused("`--fix` takes a fix ID or no value, not an empty one");
        }
        Some(id) => return fixing(args, id.as_deref(), out, err),
        None if args.yes => {
            return refused("`--yes` applies what `--fix` previews: add `--fix`");
        }
        None => {}
    }
    let (report, next, _) = assess(&context(args)?)?;
    let body = match args.format() {
        Format::Json => pretty(&report)?,
        Format::Text => {
            let line = next.map(|next| format!("\nnext step: {next}\n"));
            text(&report) + &line.unwrap_or_default()
        }
    };
    write_report(out, &body, "the doctor report", 0)
}

fn context(args: &DoctorArgs) -> Result<Ctx, CliError> {
    let cwd = std::env::current_dir().map_err(|e| {
        let why = format!("cannot find the current directory: {e}");
        CliError::new(ErrorCode::IoError, why)
    })?;
    Ok(Ctx {
        home: std::env::var_os("HOME").map(PathBuf::from),
        cwd,
        config_dir: paths::config_dir(),
        data: Location::from_env(),
        path: std::env::var_os("PATH").unwrap_or_default(),
        policy: args.policy.clone(),
    })
}

fn pretty(report: &DoctorReport) -> Result<String, CliError> {
    let json = serde_json::to_string_pretty(report)
        .map_err(|e| CliError::new(ErrorCode::IoError, e.to_string()))?;
    Ok(json + "\n")
}

/// `doctor --fix [ID]`: the preview, or with `--yes` the mechanical fixes. A design fix is listed
/// and never applied.
fn fixing(
    args: &DoctorArgs,
    only: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, CliError> {
    match only {
        Some("prepare-python") => return delegate(args, Runtime::Python, out, err),
        Some("prepare-typescript") => return delegate(args, Runtime::Typescript, out, err),
        _ => {}
    }
    let ctx = context(args)?;
    let (mut report, _, root) = assess(&ctx)?;
    let root_id = report.root.root_id.clone();
    let listing = fix::list(&ctx.data, &root, &root_id);
    let mut fixes: Vec<Fix> = listing.iter().map(|l| l.fix.clone()).collect();
    if let Some(policy) = &ctx.policy {
        let word = policy_word(policy);
        for remedy in fixes.iter_mut().filter_map(|fix| fix.remedy.as_mut()) {
            name_policy(remedy, &word);
        }
    }
    fixes.extend(report.fixes.take().unwrap_or_default());
    if let Some(id) = only {
        fixes.retain(|fix| fix.id == id);
        let why = match fixes.first() {
            None => Some(
                "no fix has this ID here: `blindhunk doctor --fix` lists the IDs; `prepare-python` and `prepare-typescript` are accepted too",
            ),
            Some(fix) if args.yes && fix.kind == FixKind::Design => {
                Some("a design fix is never applied: run it without `--yes`")
            }
            Some(_) => None,
        };
        if let Some(why) = why {
            let why = format!("`{}`: {why}", cell(id));
            return Err(CliError::new(ErrorCode::InvalidArgument, why));
        }
    }
    let asked = |id: &str| only.is_none_or(|only| only == id);
    let mechanical: Vec<&Listed> = listing.iter().filter(|l| asked(&l.fix.id)).collect();
    let text = args.format() == Format::Text;
    let mut said = if text {
        listed(args, &fixes)
    } else {
        String::new()
    };
    let nothing = "nothing to apply: no mechanical fix applies here\n";
    // Without a fix that can be applied, `--yes` has nothing to offer.
    let applies = |l: &&Listed| !matches!(l.todo, Todo::Unlisted(_));
    let writes = mechanical.iter().any(applies);
    if !args.yes {
        if text && mechanical.is_empty() {
            said.push_str(nothing);
        } else if text {
            if writes {
                let rerun = rerun_fix(args, only);
                let _ = writeln!(said, "NOT APPLIED, rerun with --yes: {rerun}");
            }
        } else {
            report.fixes = (!fixes.is_empty()).then_some(fixes);
            said = pretty(&report)?;
        }
        return write_report(out, &said, "the fix preview", 0);
    }
    // Nothing is applied that was not shown: with `--json` the plan is on standard error.
    let aside = if text || !writes {
        Ok(())
    } else {
        approval::show_aside(err, &listed(args, &fixes))
    };
    approval::show(out, &said).and(aside).map_err(|e| {
        let why = format!("cannot write the fixes, so nothing was applied: {e}");
        let mut error = CliError::new(ErrorCode::IoError, why);
        error.remedy =
            Some("make standard output writable, then rerun `blindhunk doctor --fix --yes`");
        error
    })?;
    let mut applied = Vec::new();
    let mut results = String::new();
    let mut failures = Vec::new();
    for listed in &mechanical {
        if matches!(listed.todo, Todo::Unlisted(_)) {
            continue;
        }
        // With `--json` standard output holds the report alone.
        let mut aside = Vec::new();
        let sink: &mut dyn Write = if text { &mut *out } else { &mut aside };
        let repair = &mut |scope| fix::repair(scope, &args.output, sink, err);
        let failed = fix::apply(listed, &ctx.data, &root, &root_id, repair);
        let _ = err.write_all(&aside);
        let (result, word) = if failed.is_empty() {
            (ApplyResult::Applied, "applied")
        } else {
            (ApplyResult::Failed, "failed")
        };
        failures.extend(failed);
        let id = listed.fix.id.clone();
        let _ = writeln!(results, "{word}: {id}");
        applied.push(Applied { id, result });
    }
    // A second look: a fix that shows only now is named and never applied, and what still
    // cannot be listed is a failure.
    if !mechanical.is_empty() {
        let failed = |id: &str| {
            let mut all = applied.iter();
            all.any(|a| a.id == id && a.result == ApplyResult::Failed)
        };
        for now in fix::list(&ctx.data, &root, &root_id) {
            let before = listing.iter().find(|l| l.fix.id == now.fix.id);
            match now.todo {
                // One that failed has told its cause.
                Todo::Unlisted(e) if asked(&now.fix.id) && !failed(&now.fix.id) => {
                    failures.push(*e);
                }
                Todo::Unlisted(_) => {}
                _ if before.is_none_or(|l| matches!(l.todo, Todo::Unlisted(_))) => {
                    let id = &now.fix.id;
                    let rerun = rerun_fix(args, Some(id));
                    let note = format!("it was not applied: run `{rerun}` to apply it");
                    let _ = writeln!(results, "now there is also {id}; {note}");
                    fixes.retain(|fix| fix.id != *id);
                    let mut fix = now.fix;
                    fix.remedy = Some(note);
                    fixes.push(fix);
                }
                _ => {}
            }
        }
    }
    if mechanical.is_empty() {
        results.push_str(nothing);
    }
    let done = |of: ApplyResult| {
        let ids = applied.iter().filter(|a| a.result == of);
        ids.map(|a| a.id.as_str()).collect::<Vec<_>>().join(", ")
    };
    let summary = match (done(ApplyResult::Applied), done(ApplyResult::Failed)) {
        (ok, failed) if ok.is_empty() && failed.is_empty() => "nothing was applied".to_owned(),
        (ok, failed) if failed.is_empty() => format!("applied: {ok}"),
        (ok, failed) if ok.is_empty() => format!("failed: {failed}"),
        (ok, failed) => format!("applied: {ok}; failed: {failed}"),
    };
    if !text {
        // The domains say what is left; the fixes are the ones that were listed.
        let mut after = match assess(&ctx) {
            Ok((after, ..)) => after,
            Err(e) => {
                failures.push(e);
                report
            }
        };
        after.fixes = (!fixes.is_empty()).then_some(fixes);
        after.applied = (!applied.is_empty()).then_some(applied);
        results = pretty(&after)?;
    }
    if let Err(mut e) = write_report(out, &results, "the result of the fixes", 0) {
        e.message = format!("{} ({summary})", e.message);
        failures.push(e);
    }
    let mut failures = failures.into_iter();
    let Some(first) = failures.next() else {
        return Ok(0);
    };
    // Each later one is told here; the first one ends the run and gives its code.
    for e in failures {
        let e = of_run(args, e);
        let e = match e.command {
            Some(_) => e,
            None => e.in_command("doctor"),
        };
        e.print(args.format() == Format::Json, err);
    }
    Err(first)
}

/// The fixes as a person reads them, mechanical ones first.
fn listed(args: &DoctorArgs, fixes: &[Fix]) -> String {
    let policy = args.policy.as_deref().map(policy_word).unwrap_or_default();
    let mut out = format!("fixes (`blindhunk doctor{policy}` reports what else is open):\n");
    for fix in fixes {
        let kind = match fix.kind {
            FixKind::Mechanical => "mechanical",
            FixKind::Install => "install",
            FixKind::Design => "design",
        };
        let _ = writeln!(out, "  {kind} {}\n    {}", fix.id, fix.action);
        for path in &fix.paths {
            let _ = writeln!(out, "    path: {path}");
        }
        if let Some(remedy) = &fix.remedy {
            let _ = writeln!(out, "    remedy: {remedy}");
        }
    }
    out
}

/// The command that applies the listed fixes, or the fix `id`.
fn rerun_fix(args: &DoctorArgs, id: Option<&str>) -> String {
    let mut command = "blindhunk doctor --fix".to_owned();
    if let Some(id) = id {
        let _ = write!(command, " {}", shell_word(id));
    }
    if let Some(policy) = &args.policy {
        let _ = write!(
            command,
            " --policy={}",
            shell_word(&policy.to_string_lossy())
        );
    }
    if args.output.no_color {
        command.push_str(" --no-color");
    }
    cell(&command) + " --yes"
}

/// `doctor --fix prepare-<runtime>`: `demo prepare`, which previews, and with `--yes` applies.
/// Nothing else is looked at for the text, so that preview starts no program.
fn delegate(
    args: &DoctorArgs,
    runtime: Runtime,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, CliError> {
    let report = match args.format() {
        Format::Json => Some(assess(&context(args)?)?.0),
        Format::Text => None,
    };
    let prepare = PrepareArgs {
        runtime,
        apply: args.yes,
        offline: false,
    };
    if args.yes {
        crate::runtime::cancel_install();
    }
    let mut said = Vec::new();
    let sink: &mut dyn Write = if report.is_some() {
        &mut said
    } else {
        &mut *out
    };
    let code = crate::prepare_deps(&prepare, sink, err).map_err(|e| e.in_command("prepare"));
    let Some(mut report) = report else {
        return code;
    };
    let _ = err.write_all(&said);
    let code = code?;
    let id = format!("prepare-{}", runtime.name());
    report.fixes = Some(vec![Fix {
        id: id.clone(),
        kind: FixKind::Install,
        paths: Vec::new(),
        action: crate::prepare::as_called(&format!(
            "run `blindhunk demo prepare --runtime {} --apply`",
            runtime.name()
        )),
        route: None,
        handoff: None,
        remedy: None,
    }]);
    let result = match code {
        0 => ApplyResult::Applied,
        130 => ApplyResult::Cancelled,
        _ => ApplyResult::Failed,
    };
    report.applied = args.yes.then(|| vec![Applied { id, result }]);
    write_report(out, &pretty(&report)?, "the doctor report", code)
}

/// The report of `ctx`. Nothing is created or changed.
pub fn report(ctx: &Ctx) -> Result<DoctorReport, CliError> {
    assess(ctx).map(|(report, ..)| report)
}

/// The most blocks or hooks that one domain lists.
const MAX_ITEMS: usize = 200;
const STORE_FIRST: &str = "fix the item `store` first";

/// What a remedy does, beside its sentence: what is decided is read from this, never from the
/// sentence (DEC-054).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
    /// The `install` that it names writes as it is.
    Install,
    /// `install update`.
    Update,
    /// A change by hand, after which `install` is named.
    ThenInstall,
    Repair,
    /// Another change by hand or of the environment.
    Change,
    /// Only the user can check a file.
    Look,
    /// Nothing is to change unless the file holds blocks, or what the configuration switches
    /// off is wanted.
    Nothing,
}

impl Does {
    fn names_install(self) -> bool {
        matches!(self, Self::Install | Self::Update | Self::ThenInstall)
    }

    /// Such a remedy is never the next step.
    fn idle(self) -> bool {
        matches!(self, Self::Look | Self::Nothing)
    }
}

/// What the remedies of the items do, by domain and item id.
type Remedies = Vec<(DomainName, String, Does)>;

/// The three domains, their design fixes, and what the next step depends on.
struct Found {
    domains: [Domain; 3],
    fixes: Vec<Fix>,
    /// What has to come first: a log to move aside, or the repair of an unfinished install.
    first: Option<String>,
    /// Whether no adapter is installed and `blindhunk install` can add one.
    installable: bool,
    remedies: Remedies,
}

/// `seen` are the domains made before, of which `vcs` and `permissions` count here.
fn domains(ctx: &Ctx, root: &RepoRoot, root_id: &str, seen: &[Domain]) -> Found {
    let of = |name| seen.iter().find(move |domain| domain.name == name);
    // An unsure root shares the remedy of the item `git`; a store that is in order says nothing of
    // a database that cannot be read.
    let git = of(DomainName::Vcs).and_then(|vcs| vcs.items.first());
    let stored = of(DomainName::Permissions).is_some_and(|d| d.numerator == d.denominator);
    let unsure = root
        .root_unsure
        .as_ref()
        .and(git)
        .and_then(|git| git.remedy.clone());
    let mut fixes = Vec::new();
    let (policy, effective) =
        policy::policy(ctx, root, root_id, unsure.as_deref(), stored, &mut fixes);
    // What `install` refuses (DEC-046); a repository file that is absent or unapproved is not it.
    let blocked = policy
        .iter()
        .find(|item| {
            matches!(item.status, Status::Unverified | Status::Incompatible)
                || (item.id == "policy" && item.status == Status::Missing)
        })
        .map(|item| item.id.clone());
    let entries = registry::entries();
    let home = home(ctx);
    let at_home = home
        .as_ref()
        .is_ok_and(|home| home.canonicalize().is_ok_and(|home| home == root.path));
    let below = home.as_ref().ok().map(PathBuf::as_path);
    let files = host_files(&entries, root, below, at_home);
    let mut adapters = Adapters::new(&entries, &files, root, &home, at_home);
    adapters.effective = effective.as_ref();
    let mut project = journal(ctx, root_id, Scope::Project, unsure, stored);
    let mut user = journal(ctx, root_id, Scope::User, None, stored);
    // A project that is the home shares its files with the user scope.
    if at_home {
        project.share(&mut user);
    }
    let journals = [(Scope::Project, project), (Scope::User, user)];
    for (scope, journal) in &journals {
        for file in files.iter().filter(|file| file.scope == *scope) {
            adapters.inspect(file, journal);
        }
    }
    let first = adapters.journal_only(&journals, root_id);
    let mut remedies = Remedies::new();
    let (adapters, installable) = adapters.items(&journals, blocked.as_deref(), &mut remedies);
    let mut hooks = hooks(&entries, &files, &journals, &mut fixes, &mut remedies);
    let hooked = |e: &AdapterEntry| e.scopes.contains(&Scope::User) && !e.hook_events.is_empty();
    if let Err(remedy) = home
        && entries.iter().any(hooked)
    {
        hooks.push(no_home(remedy));
    }
    Found {
        domains: [
            Domain::new(DomainName::Policy, policy),
            Domain::new(DomainName::Adapters, adapters),
            Domain::new(DomainName::Hooks, hooks),
        ],
        fixes,
        first,
        installable,
        remedies,
    }
}

/// `text` of the repository or a host file, bounded and escaped to one line.
fn short(text: &str) -> String {
    clipped(text, 512)
}

/// The write-ahead log that holds what the missing or empty setup database in `of` lacks, and why
/// it counts (DEC-051).
fn lost_log(data: &Location, of: &str) -> Option<(PathBuf, String)> {
    let db = data.data.join(Path::new(of)).join("setup.sqlite");
    let (unexamined, why) = approval::leftover(&db)?;
    let mut log = db.into_os_string();
    log.push("-wal");
    (!unexamined).then(|| (log.into(), why))
}

/// The remedy while the journal or the approvals of the setup database in `of`, a directory of the
/// data store, cannot be read. The item `store` is named only while it is not available; else the
/// database is kept (DEC-052). A log beside no database is moved aside and kept.
fn unread_store(ctx: &Ctx, stored: bool, of: &str) -> (Does, String) {
    if let Some((log, _)) = ctx.data.as_ref().ok().and_then(|data| lost_log(data, of)) {
        let what = format!("move {} aside and keep it", shown_path(&log));
        return (Does::Change, rerun(what));
    }
    match &ctx.data {
        Ok(data) if stored => {
            let db = shown_path(&data.data.join(Path::new(of)).join("setup.sqlite"));
            let what = format!(
                "close other blindhunk processes; if this stays, copy {db} and its -wal elsewhere and move both aside, deleting neither"
            );
            (Does::Change, rerun(what))
        }
        _ => (Does::Change, rerun(STORE_FIRST.to_owned())),
    }
}

/// An item with what is not `available` about it.
fn item(status: Status, determined: bool, detail: impl Into<String>, remedy: String) -> Item {
    Item {
        determined,
        detail: Some(detail.into()),
        remedy: Some(remedy),
        ..Item::new(String::new(), status)
    }
}

fn design(id: String, path: String, action: String, remedy: String) -> Fix {
    Fix {
        id,
        kind: FixKind::Design,
        paths: vec![path],
        action,
        route: Some("harness".to_owned()),
        handoff: Some("unavailable".to_owned()),
        remedy: Some(remedy),
    }
}

/// Keeps the first [`MAX_ITEMS`] and says that there are more.
fn cut(items: &mut Vec<Item>, what: &str) {
    if items.len() <= MAX_ITEMS {
        return;
    }
    items.truncate(MAX_ITEMS);
    let why = format!("only the first {MAX_ITEMS} {what} are listed");
    let remedy = rerun("resolve the ones that are listed".to_owned());
    items.push(Item {
        id: "/incomplete".to_owned(),
        ..item(Status::Unverified, false, why, remedy)
    });
}

/// The report and the command of its `next step:` line.
fn assess(ctx: &Ctx) -> Result<(DoctorReport, Option<String>, RepoRoot), CliError> {
    let root = paths::repo_root(&ctx.cwd).map_err(repo::git_failed)?;
    let root_id = paths::root_id(&root).map_err(repo::git_failed)?;
    let mut all = repo::domains(ctx, &root)?;
    let found = domains(ctx, &root, &root_id, &all);
    all.extend(found.domains);
    let mut report = DoctorReport {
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
        domains: all,
        fixes: (!found.fixes.is_empty()).then_some(found.fixes),
        applied: None,
    };
    let mut next = next_step(&report, found.first, found.installable, &found.remedies);
    if let Some(policy) = &ctx.policy {
        let word = policy_word(policy);
        // The `policy` item then offers to leave `--policy` out, so no step behind it insists.
        let gone = !ctx.cwd.join(policy).exists();
        let items = report.domains.iter_mut().flat_map(|d| &mut d.items);
        let fixes = report.fixes.iter_mut().flatten();
        let texts = items.flat_map(|item| [&mut item.remedy, &mut item.detail]);
        for text in texts
            .chain(fixes.map(|fix| &mut fix.remedy))
            .chain([&mut next])
            .flatten()
            .filter(|text| !(gone && text.starts_with("fix the item `policy` first")))
        {
            name_policy(text, &word);
        }
    }
    Ok((report, next, root))
}

/// Adds `word`, the `--policy` of this run, to each command of `text` that reads it and is a step
/// to take: without it no bound applies.
pub(crate) fn name_policy(text: &mut String, word: &str) {
    // `install update` is before `install`, which starts it.
    const READS: [&str; 4] = ["doctor", "init", "install update", "install"];
    const OTHER: [&str; 3] = [" repair", " rollback", " uninstall"];
    let mut from = 0;
    while let Some(found) = text[from..].find("blindhunk ") {
        let start = from + found;
        from = start + "blindhunk ".len();
        let before = text[..start].trim_end_matches('`');
        // Else the sentence only speaks of the command.
        let step = before.is_empty()
            || ["run ", "then ", "or ", "&& "]
                .iter()
                .any(|lead| before.ends_with(lead));
        let rest = &text[from..];
        let whole = |command: &&&str| {
            rest.strip_prefix(**command).is_some_and(|after| {
                !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-')
            })
        };
        let Some(length) = READS.iter().find(whole).map(|command| command.len()) else {
            continue;
        };
        let after = &rest[length..];
        let flags = after.split(['`', ',', ';', ')']).next().unwrap_or_default();
        if step
            && !OTHER.iter().any(|other| after.starts_with(other))
            && !flags.contains(" --policy")
            && !flags.contains(" --help")
        {
            text.insert_str(from + length, word);
            from += length + word.len();
        }
    }
}

/// An error of this run, whose remedy then names its `--policy` too.
fn of_run(args: &DoctorArgs, mut error: CliError) -> CliError {
    if matches!(error.command, None | Some("doctor"))
        && let Some(policy) = &args.policy
    {
        error.flags = Some(Box::new(policy_word(policy)));
    }
    error
}

/// Whether `step` is one command that a shell runs as printed: what a remedy adds to a command,
/// an alternative or a condition, has a comma, a semicolon or ` (or `.
fn runnable(step: &str) -> bool {
    (step.starts_with("blindhunk ") || step.starts_with("git "))
        && !["`", ", ", "; ", " (or "]
            .iter()
            .any(|at| step.contains(at))
}

/// The first of the onboarding steps that is still to be taken (architecture, doctor report v1):
/// `none` when nothing is open, and nothing where that step is prose (DEC-056 (5)).
fn next_step(
    report: &DoctorReport,
    first: Option<String>,
    installable: bool,
    remedies: &Remedies,
) -> Option<String> {
    if let Some(first) = first {
        return Some(first).filter(|step| runnable(step));
    }
    let policy = report.domains.iter().find(|d| d.name == DomainName::Policy);
    let repo = policy.and_then(|d| d.items.iter().find(|item| item.id == "repo"));
    let step = match repo.map(|item| item.status) {
        Some(Status::Missing) => Some("blindhunk init"),
        Some(Status::Untrusted) => Some("blindhunk config approve"),
        // `install` refuses a configuration that it cannot read whole.
        _ => policy
            .filter(|d| installable && d.numerator == d.denominator)
            .map(|_| "blindhunk install"),
    };
    let idle = |domain: DomainName, item: &Item| {
        remedies
            .iter()
            .any(|(of, id, does)| *of == domain && *id == item.id && does.idle())
    };
    if let Some(step) = step {
        return Some(step.to_owned());
    }
    let items = report
        .domains
        .iter()
        .flat_map(|d| d.items.iter().map(move |item| (d.name, item)));
    let open = |&(domain, item): &(DomainName, &Item)| {
        item.status != Status::Available && !idle(domain, item)
    };
    // What is determined comes before what is not.
    let first = items
        .clone()
        .filter(open)
        .find(|(_, item)| item.determined)
        .or_else(|| items.clone().find(open));
    match first.and_then(|(_, item)| item.remedy.clone()) {
        Some(remedy) => Some(remedy).filter(|step| runnable(step)),
        None => Some("none".to_owned()),
    }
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
    if let Some(fixes) = &report.fixes {
        out.push_str("\nfixes:\n");
        for fix in fixes {
            let _ = writeln!(out, "  design {}", fix.id);
            if let Some(remedy) = &fix.remedy {
                let _ = writeln!(out, "    remedy: {remedy}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use blindhunk_core::doctor::Domain;
    use clap::Parser;

    use super::*;
    use crate::cli::{Cli, Command};

    #[test]
    fn a_fix_request_that_says_nothing_is_refused() {
        for (line, said) in [(&["--yes"][..], "add `--fix`"), (&["--fix="], "empty one")] {
            let words = ["blindhunk", "doctor"].iter().chain(line);
            let Command::Doctor(args) = Cli::try_parse_from(words).unwrap().command else {
                panic!("not doctor");
            };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let refused = execute(&args, &mut out, &mut err).unwrap_err();
            assert_eq!(refused.code, ErrorCode::InvalidArgument, "{line:?}");
            assert!(refused.message.contains(said), "{}", refused.message);
            assert!(out.is_empty());
        }
    }

    #[test]
    fn every_step_that_reads_the_policy_names_it() {
        let word = policy_word(Path::new("a b'c.toml"));
        // `{}` is where the flag goes; a form without it stays as it is.
        for form in [
            "blindhunk doctor{} --fix --yes",
            "blindhunk init{}",
            "blindhunk install{} --host claude-code --scope user",
            "blindhunk install update{}",
            "fix it, then rerun blindhunk doctor{}",
            "run blindhunk doctor{} in a work tree of this repository",
            "run `blindhunk init{}` to propose one",
            "move it aside, then run `blindhunk install{}`, then rerun `blindhunk doctor{} --fix`",
            "upgrade blindhunk, then run blindhunk install repair (or blindhunk doctor{} --fix --yes)",
            "`(cd /a && blindhunk install{})`",
            "blindhunk install repair --scope user",
            "run `blindhunk config approve`, then `blindhunk install rollback` or `blindhunk install uninstall`",
            "run `blindhunk cache repair`; then run `blindhunk data purge`",
            "only if blindhunk doctor still names the path after it",
            "do what the `store` item of `blindhunk doctor` says",
            "blindhunk install --host x --policy=other.toml",
            "blindhunk doctor --fix prepare-python --policy=other.toml --yes",
            "`blindhunk doctor --help` lists the accepted flags",
        ] {
            let mut text = form.replace("{}", "");
            name_policy(&mut text, &word);
            assert_eq!(text, form.replace("{}", &word));
        }
    }

    #[test]
    fn the_next_step_takes_the_onboarding_steps_in_order() {
        let item = |id: &str, status| Item {
            remedy: (status != Status::Available).then(|| format!("blindhunk {id}")),
            ..Item::new(id, status)
        };
        let report = |repo, other| DoctorReport {
            schema_version: SCHEMA_VERSION.to_owned(),
            tier: Tier::Inspect,
            root: Root {
                path: String::new(),
                root_id: String::new(),
                kind: RootKind::Git,
            },
            domains: vec![
                Domain::new(DomainName::Runners, vec![item("node", other)]),
                Domain::new(DomainName::Policy, vec![item("repo", repo)]),
            ],
            fixes: None,
            applied: None,
        };
        let (ok, missing) = (Status::Available, Status::Missing);
        let mut idle = report(ok, ok);
        let probe = item("codex@user", Status::Unverified);
        idle.domains[0] = Domain::new(DomainName::Adapters, vec![probe]);
        let nothing = vec![(DomainName::Adapters, "codex@user".to_owned(), Does::Nothing)];
        let said = |step: Option<String>| step.unwrap_or_default();
        assert_eq!(said(next_step(&idle, None, false, &nothing)), "none");
        let look = vec![(DomainName::Adapters, "codex@user".to_owned(), Does::Look)];
        assert_eq!(said(next_step(&idle, None, false, &look)), "none");
        for (repo, other, repair, installable, expected) in [
            (missing, missing, Some("git first"), true, "git first"),
            (missing, missing, None, true, "blindhunk init"),
            (
                Status::Untrusted,
                missing,
                None,
                true,
                "blindhunk config approve",
            ),
            (ok, missing, None, true, "blindhunk install"),
            (ok, missing, None, false, "blindhunk node"),
            (Status::Unverified, ok, None, true, "blindhunk repo"),
            (ok, ok, None, false, "none"),
        ] {
            let report = report(repo, other);
            let next = next_step(&report, repair.map(str::to_owned), installable, &Vec::new());
            assert_eq!(said(next), expected);
        }
        // What is determined comes before what is not.
        let mut both = report(ok, ok);
        let docker = Item {
            determined: false,
            ..item("docker", Status::Unverified)
        };
        both.domains[0] = Domain::new(DomainName::Runners, vec![docker]);
        let user = item("user", Status::Incompatible);
        both.domains[1] = Domain::new(DomainName::Policy, vec![item("repo", ok), user]);
        assert_eq!(
            said(next_step(&both, None, false, &Vec::new())),
            "blindhunk user"
        );
        // Prose, an alternative or a condition is no command that a shell runs as printed.
        for prose in [
            "install Python 3 so that `python3 --version` succeeds",
            "git fetch origin, or without that remote create main",
            "blindhunk install repair (or blindhunk doctor --fix --yes)",
            "upgrade blindhunk",
        ] {
            let next = next_step(&both, Some(prose.to_owned()), false, &Vec::new());
            assert_eq!(next, None, "{prose}");
        }
    }
}
