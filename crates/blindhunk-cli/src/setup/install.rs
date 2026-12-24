//! `blindhunk install`: the plan and the apply of a first install.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use blindhunk_repo::identity::file_digest;
use blindhunk_repo::store::readonly::ReadOnlyStore;
use blindhunk_repo::store::setup::{FileRow, SetupScope, Txn, TxnKind, TxnState};
use blindhunk_repo::store::{Location, Store, StoreError};
use blindhunk_repo::walk;
use serde::Serialize;
use serde_json::json;

use super::approval::{self, RepoState, show};
use super::block::{self, Located, shown};
use super::config::{Effective, requested_capabilities};
use super::guard::{
    Guarded, Refusal, ScopeRoot, denied, guard_target, io_failed, refuse_unwritable,
};
use super::journal::{BlockChange, Change, apply, refuse_if_pending, replay, store_error};
use super::parse::check_would_be;
use super::paths::{self, RepoRoot};
use super::registry::{self, AdapterEntry, Capability, Scope, Strategy, Support, Target};
use crate::cli::{CliError, ErrorCode, Format, InstallArgs, ScopeArg};
use crate::render::{cell, shell_word, write_report};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Action {
    Create,
    InsertBlock,
    #[allow(dead_code, reason = "`install update` plans it")]
    ReplaceBlock,
    #[allow(dead_code, reason = "`install uninstall` plans it")]
    RemoveBlock,
    SeparateFile,
    None,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::InsertBlock => "insert-block",
            Self::ReplaceBlock => "replace-block",
            Self::RemoveBlock => "remove-block",
            Self::SeparateFile => "separate-file",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Serialize)]
pub(super) struct Host {
    id: &'static str,
    version: u32,
    requested_capabilities: Vec<Capability>,
}

/// What the plan does to one file.
#[derive(Debug, Serialize)]
pub(super) struct Planned {
    /// Printable.
    path: String,
    action: Action,
    current_digest: Option<String>,
    intended_digest: Option<String>,
    /// A block of the file was edited: the file is kept as it is.
    user_modified: bool,
    #[serde(skip)]
    separate: bool,
    note: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Plan {
    hosts: Vec<Host>,
    scope: Scope,
    actions: Vec<Planned>,
    host_trust_prompt: &'static str,
    #[serde(skip)]
    changes: Vec<Change>,
}

/// What a plan is made from.
pub(super) struct Ctx<'a> {
    root: &'a Rc<ScopeRoot>,
    effective: &'a Effective,
    /// Path and digest of every file a committed transaction wrote.
    written: &'a HashSet<(String, String)>,
}

fn invalid(message: impl Into<String>) -> CliError {
    CliError::new(ErrorCode::InvalidArgument, message)
}

/// The adapters of `all` that `--host` names, each once, or without it every supported one of the
/// scope. Nothing of a list with an unknown or unsupported host is taken (DEC-004).
fn select<'a>(
    all: &'a [AdapterEntry],
    hosts: &[String],
    scope: Scope,
) -> Result<Vec<&'a AdapterEntry>, CliError> {
    let supported = |e: &AdapterEntry| e.support == Support::Supported;
    let flag = scope.as_str();
    if hosts.is_empty() {
        let found: Vec<_> = all
            .iter()
            .filter(|e| supported(e) && e.scopes.contains(&scope))
            .collect();
        return if found.is_empty() {
            Err(invalid(format!(
                "no host installs at --scope {flag} by default; name the hosts with `--host`"
            )))
        } else {
            Ok(found)
        };
    }
    let mut named: Vec<&AdapterEntry> = Vec::new();
    for host in hosts {
        let Some(entry) = all.iter().find(|e| e.id == host) else {
            let known: Vec<&str> = all.iter().map(|e| e.id).collect();
            let what = match host.as_str() {
                "" => "`--host` holds an empty id".to_owned(),
                host => format!("unknown host `{}`", shown(host)),
            };
            let mut error = invalid(format!("{what}; the known hosts are {}", known.join(", ")));
            error.details = Some(json!({"known_ids": known}));
            return Err(error);
        };
        if !named.iter().any(|e| e.id == entry.id) {
            named.push(entry);
        }
    }
    let unsupported: Vec<_> = named
        .iter()
        .filter_map(|e| match e.support {
            Support::Unsupported { owner } => Some((e.id, owner)),
            Support::Supported => None,
        })
        .collect();
    if !unsupported.is_empty() {
        let ids: Vec<&str> = unsupported.iter().map(|(id, _)| *id).collect();
        let mut error = CliError::new(
            ErrorCode::AdapterUnsupported,
            format!("this build cannot install {}", ids.join(", ")),
        );
        let listed: Vec<_> = unsupported
            .iter()
            .map(|(id, owner)| json!({"id": id, "owner": owner}))
            .collect();
        error.details = Some(json!({"unsupported": listed}));
        return Err(error);
    }
    if let Some(entry) = named.iter().find(|e| !e.scopes.contains(&scope)) {
        let own: Vec<&str> = entry.scopes.iter().map(|&s| s.as_str()).collect();
        return Err(invalid(format!(
            "{} supports only --scope {}",
            entry.id,
            own.join(" or ")
        )));
    }
    Ok(named)
}

/// What one file needs.
#[derive(Default)]
struct Outcome {
    /// The new content, when the file changes.
    bytes: Option<Vec<u8>>,
    blocks: Vec<BlockChange>,
    user_modified: bool,
    note: Option<String>,
}

const UPDATE_HINT: &str = "run `blindhunk install update`";
const FIX_FILE: &str = "fix the file named in the message, then rerun `blindhunk install`";

/// The refusal of the file `path` for what it holds.
fn in_file(path: &Path, mut error: CliError) -> CliError {
    let path = cell(&path.display().to_string());
    error.message = format!("`{path}`: {}", error.message);
    error.remedy = Some(FIX_FILE);
    error
}

/// A separate file is BlindHunk's own: it is created, or left as it is.
fn separate(
    written: &HashSet<(String, String)>,
    at: &Guarded,
    entry: &AdapterEntry,
    target: &Target,
    current: Option<&(Vec<u8>, String)>,
) -> Result<Outcome, CliError> {
    let body: String = target.blocks.iter().map(|b| b.body).collect();
    let mut outcome = Outcome::default();
    match current {
        None => {
            check_would_be(body.as_bytes(), target.format).map_err(|e| in_file(&at.path, e))?;
            outcome.blocks.push(BlockChange {
                adapter: entry.id,
                adapter_version: entry.version,
                block: "",
                prev_region: None,
                new_region: Some(body.clone().into_bytes()),
            });
            outcome.bytes = Some(body.into_bytes());
        }
        Some((_, digest)) if *digest == file_digest(body.as_bytes()) => {}
        // Written by an install, so no edit of the user: an older version.
        Some((_, digest))
            if at
                .path
                .to_str()
                .is_some_and(|p| written.contains(&(p.to_owned(), digest.clone()))) =>
        {
            outcome.note = Some(format!("holds another version; {UPDATE_HINT}"));
        }
        Some(_) => {
            outcome.user_modified = true;
            outcome.note = Some("the file differs from the one that install writes".into());
        }
    }
    Ok(outcome)
}

/// The missing blocks of one file, or why it is kept.
fn managed(
    at: &Guarded,
    owners: &[(&AdapterEntry, &Target)],
    current: Option<&(Vec<u8>, String)>,
) -> Result<Outcome, CliError> {
    let mut bytes = current.map(|(bytes, _)| bytes.clone()).unwrap_or_default();
    let mut outcome = Outcome::default();
    let refused = |why: String| in_file(&at.path, CliError::new(ErrorCode::ConfigInvalid, why));
    let mut missing = Vec::new();
    for &(entry, target) in owners {
        for body in target.blocks {
            match block::locate(&bytes, target.format, entry.id, body.id) {
                Located::Absent => missing.push((entry, target.format, body)),
                // The version is what the marker says; line ends are the user's business.
                Located::Present(found) => {
                    let version = found.marker.version;
                    let block = format!("block `{}:{}`", entry.id, body.id);
                    let note = match version.cmp(&entry.version) {
                        Ordering::Equal => continue,
                        Ordering::Less => format!("{block} is of an older version; {UPDATE_HINT}"),
                        Ordering::Greater => format!(
                            "{block} is version {version}, written by a newer blindhunk; upgrade blindhunk"
                        ),
                    };
                    // An edited block is never hidden by this.
                    if !outcome.user_modified {
                        outcome.note = Some(note);
                    }
                }
                Located::Unverified(why) => {
                    // Markers that cannot be read are refused; readable ones around a changed
                    // body are the user's edit.
                    if block::markers(&bytes, target.format).is_err() {
                        return Err(refused(why));
                    }
                    outcome.user_modified = true;
                    outcome.note = Some(why);
                }
            }
        }
    }
    // A file with a block of another version is left to `install update` as a whole.
    if outcome.user_modified || outcome.note.is_some() || missing.is_empty() {
        return Ok(outcome);
    }
    let format = missing[0].1;
    for (entry, format, body) in missing {
        let edited = block::insert(&bytes, format, entry.id, body.id, entry.version, body.body)
            .map_err(refused)?;
        bytes = edited.bytes;
        outcome.blocks.push(BlockChange {
            adapter: entry.id,
            adapter_version: entry.version,
            block: body.id,
            prev_region: None,
            new_region: Some(edited.region),
        });
    }
    check_would_be(&bytes, format).map_err(|e| in_file(&at.path, e))?;
    outcome.bytes = Some(bytes);
    Ok(outcome)
}

/// The bytes and the digest of a guarded target that is there.
type Read<'a> = dyn Fn(&Guarded) -> Result<(Vec<u8>, String), CliError> + 'a;

/// Guards and reads every target of `hosts` once, and says what an install does to it.
fn targets(
    root: &Rc<ScopeRoot>,
    written: &HashSet<(String, String)>,
    hosts: &[&AdapterEntry],
    scope: Scope,
    read: &Read<'_>,
) -> Result<(Vec<Planned>, Vec<Change>), Refusal> {
    let mut files: Vec<(&str, Vec<(&AdapterEntry, &Target)>)> = Vec::new();
    for &entry in hosts {
        for target in entry.targets {
            match files.iter_mut().find(|(path, _)| *path == target.path) {
                Some((_, owners)) => owners.push((entry, target)),
                None => files.push((target.path, vec![(entry, target)])),
            }
        }
    }
    let (mode, dir_mode) = match scope {
        Scope::Project => (0o644, 0o755),
        Scope::User => (0o600, 0o700),
    };
    let mut actions = Vec::new();
    let mut changes = Vec::new();
    for (rel, owners) in files {
        let at = guard_target(root, rel)?;
        let current = match at.found {
            Some(_) => Some(read(&at)?),
            None => None,
        };
        let (entry, target) = owners[0];
        let whole = target.strategy == Strategy::SeparateFile;
        let outcome = if whole {
            separate(written, &at, entry, target, current.as_ref())?
        } else {
            managed(&at, &owners, current.as_ref())?
        };
        let too_large = outcome.bytes.as_ref().is_some_and(|bytes| {
            u64::try_from(bytes.len()).map_or(true, |len| len > walk::MAX_FILE_BYTES)
        });
        if too_large {
            let why = "would be larger than 16 MiB, so it could not be read again";
            return Err(denied(&at.path, why).into());
        }
        if outcome.bytes.is_some() {
            refuse_unwritable(&at)?;
        }
        let before = current.map(|(_, digest)| digest);
        let action = match (&outcome.bytes, &before) {
            (None, _) => Action::None,
            _ if whole => Action::SeparateFile,
            (_, None) => Action::Create,
            (_, Some(_)) => Action::InsertBlock,
        };
        actions.push(Planned {
            path: cell(&at.path.display().to_string()),
            action,
            intended_digest: outcome
                .bytes
                .as_deref()
                .map(file_digest)
                .or_else(|| before.clone()),
            current_digest: before.clone(),
            user_modified: outcome.user_modified,
            separate: whole,
            note: outcome.note,
        });
        if let Some(bytes) = outcome.bytes {
            changes.push(Change {
                before,
                bytes,
                mode: at.found.map_or(mode, |f| f.mode),
                gid: at.found.map(|f| f.gid),
                dir_mode,
                blocks: outcome.blocks,
                at,
            });
        }
    }
    Ok((actions, changes))
}

/// The paths and digests that committed installs wrote, from their rows.
fn written(committed: &[FileRow]) -> HashSet<(String, String)> {
    let rows = committed.iter();
    rows.filter_map(|r| Some((r.path.clone(), r.post_digest.clone()?)))
        .collect()
}

/// Why `install` would refuse `hosts` before it writes anything, if it would; nothing is
/// written. `committed` are the rows of the journal of `scope`, and `read` gives a target that is
/// there. Below a home, a `.git` file of the root is left unread.
pub(super) fn preview(
    base: &Path,
    below_home: bool,
    committed: &[FileRow],
    hosts: &[&AdapterEntry],
    scope: Scope,
    read: &Read<'_>,
) -> Result<(), Refusal> {
    let held = if below_home {
        ScopeRoot::hold_leaving_git_file
    } else {
        ScopeRoot::hold
    };
    let root = base.canonicalize().and_then(held).map_err(|e| Refusal {
        error: Box::new(io_failed("resolve", base, &e)),
        dir: Some(base.to_owned()),
    })?;
    targets(&root, &written(committed), hosts, scope, read)?;
    Ok(())
}

/// What an install of `hosts` does, and what it says of each host.
pub(super) fn plan(ctx: &Ctx<'_>, hosts: &[&AdapterEntry], scope: Scope) -> Result<Plan, CliError> {
    let read = |at: &Guarded| {
        walk::read_bytes(&at.root.path, &at.real()?).map_err(|e| io_failed("read", &at.path, &e))
    };
    let (actions, changes) = targets(ctx.root, ctx.written, hosts, scope, &read)?;
    let trusts = hosts
        .iter()
        .flat_map(|e| e.targets)
        .any(|t| !t.trust_files.is_empty() || !t.trust_keys.is_empty());
    Ok(Plan {
        hosts: hosts
            .iter()
            .map(|e| Host {
                id: e.id,
                version: e.version,
                requested_capabilities: requested_capabilities(ctx.effective, e.capabilities),
            })
            .collect(),
        scope,
        actions,
        host_trust_prompt: if trusts { "expected" } else { "none" },
        changes,
    })
}

/// The effective configuration and what the repository file counts for. An approval that cannot
/// be read and an invalid file refuse the command (DEC-046).
fn configured(
    root: &RepoRoot,
    policy: Option<&Path>,
    data: &Location,
    id: &str,
) -> Result<(Effective, &'static str), CliError> {
    let (effective, state) =
        approval::effective_for(root, policy).map_err(|e| approval::config_failed(e, FIX_FILE))?;
    let state = match state {
        RepoState::Absent => "absent",
        RepoState::Applied { .. } => "applied",
        RepoState::Untrusted { why: None, .. } => "untrusted (not applied)",
        RepoState::Untrusted { why: Some(why), .. } => {
            // The state has only the text of the cause; a second look gives its kind.
            let again = ReadOnlyStore::open(data).map(|store| {
                let view = store.setup(SetupScope::Project(id));
                view.map(|view| view.approval(approval::FILE))
            });
            return Err(match again {
                Ok(Some(Err(busy @ StoreError::Busy(_)))) => store_error(busy),
                _ => CliError::new(ErrorCode::StoreError, why),
            });
        }
        RepoState::Invalid(e) => return Err(approval::config_failed(e, FIX_FILE)),
    };
    Ok((effective, state))
}

/// The setup databases that a command of `scope` reads or writes.
fn databases(data: &Location, id: &str, scope: Scope) -> Vec<PathBuf> {
    let mut dirs = vec![data.data.join("roots").join(id)];
    if scope == Scope::User {
        dirs.push(data.data.join("user"));
    }
    dirs.into_iter()
        .map(|dir| dir.join("setup.sqlite"))
        .collect()
}

const MAKE_ACCESSIBLE: &str = "make the store directory that holds the path named in the message accessible, then rerun `blindhunk install`";

/// A store directory or database that is a link, or no directory, reads as absent: an approval or
/// a pending transaction in it would not be seen.
fn refuse_hidden_store(data: &Location, id: &str, scope: Scope) -> Result<(), CliError> {
    let databases = databases(data, id, scope);
    let mut all = vec![(data.data.join("roots"), true)];
    all.extend(
        databases
            .iter()
            .filter_map(|db| Some((db.parent()?.to_owned(), true))),
    );
    all.extend(databases.into_iter().map(|db| (db, false)));
    for (path, dir) in all {
        let mut remedy = None;
        let why = match path.symlink_metadata() {
            Ok(m) if m.is_symlink() => "is a symlink; move it aside".to_owned(),
            Ok(m) if dir && !m.is_dir() => "is not a directory".to_owned(),
            Ok(_) => continue,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                continue;
            }
            Err(e) => {
                remedy = Some(MAKE_ACCESSIBLE);
                format!("cannot be examined: {e}")
            }
        };
        let why = format!("{} {why}", path.display());
        let mut error = store_error(StoreError::Store(why));
        error.remedy = remedy;
        return Err(error);
    }
    Ok(())
}

/// Looks at the store again while another command is changing it: a read that changes nothing
/// has no lock to wait at. A fault that lasts is reported after a second.
fn settled<T>(mut read: impl FnMut() -> Result<T, CliError>) -> Result<T, CliError> {
    let mut start = Instant::now();
    let mut first = true;
    loop {
        match read() {
            Err(e)
                if e.code == ErrorCode::StoreError && start.elapsed() < Duration::from_secs(1) =>
            {
                // A test may hold the first repeated read; that time is not part of the limit.
                if std::mem::take(&mut first) {
                    start += second_look();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

/// Refuses while a transaction is pending, else gives what committed ones wrote.
fn journaled(
    transactions: Result<Vec<Txn>, StoreError>,
    files: impl Fn(&str) -> Result<Vec<FileRow>, StoreError>,
    scope: Scope,
    root: &Path,
    locked: bool,
) -> Result<HashSet<(String, String)>, CliError> {
    let transactions = transactions.map_err(store_error)?;
    let pending: Vec<Txn> = transactions
        .iter()
        .filter(|t| t.state == TxnState::Pending)
        .cloned()
        .collect();
    refuse_if_pending(&pending, &files, scope, root, locked)?;
    let committed = replay(&transactions, files).map_err(store_error)?.committed;
    Ok(written(&committed))
}

#[derive(Serialize)]
struct Report<'a> {
    root: String,
    default_hosts: bool,
    repo_config: &'static str,
    #[serde(flatten)]
    plan: &'a Plan,
    applied: bool,
    txn_id: Option<String>,
}

fn capability(capability: Capability) -> &'static str {
    match capability {
        Capability::Hooks => "hooks",
        Capability::Skills => "skills",
        Capability::Mcp => "mcp",
        Capability::Commands => "commands",
    }
}

fn text(report: &Report<'_>) -> String {
    let plan = report.plan;
    let ids: Vec<&str> = plan.hosts.iter().map(|h| h.id).collect();
    let mut out = format!(
        "scope: {}\nroot: {}\nhosts{}: {}\nrepo config: {}",
        plan.scope.as_str(),
        report.root,
        if report.default_hosts {
            " (default)"
        } else {
            ""
        },
        ids.join(", "),
        report.repo_config,
    );
    if report.repo_config.starts_with("untrusted") {
        out.push_str("; check the file, then run `blindhunk config approve` to apply it");
    }
    out.push_str("\nrequested capabilities:\n");
    for host in &plan.hosts {
        let names: Vec<&str> = host
            .requested_capabilities
            .iter()
            .map(|&c| capability(c))
            .collect();
        let names = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        };
        let _ = writeln!(out, "  {} v{}: {names}", host.id, host.version);
    }
    out.push_str("actions:\n");
    for file in &plan.actions {
        let digest = |d: &Option<String>| d.clone().unwrap_or_else(|| "absent".into());
        let _ = writeln!(
            out,
            "  {} {}\n    current: {}\n    intended: {}",
            file.action.as_str(),
            file.path,
            digest(&file.current_digest),
            digest(&file.intended_digest),
        );
        if let Some(note) = &file.note {
            let kept = if file.user_modified {
                "user_modified, kept: "
            } else {
                ""
            };
            let _ = writeln!(out, "    note: {kept}{note}");
        }
    }
    let _ = writeln!(out, "host_trust_prompt: {}", plan.host_trust_prompt);
    out
}

/// The command that applies the previewed plan.
fn rerun(args: &InstallArgs, hosts: &[&AdapterEntry]) -> String {
    let mut command = "blindhunk install".to_owned();
    if !args.host.is_empty() {
        let ids: Vec<&str> = hosts.iter().map(|e| e.id).collect();
        let _ = write!(command, " --host {}", ids.join(","));
    }
    if matches!(args.scope, ScopeArg::User) {
        command.push_str(" --scope user");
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

/// The two remedies for kept files, after a preview and after `--yes`; `$way` resolves them.
macro_rules! kept_remedies {
    ($way:literal) => {
        (
            concat!("nothing was written; ", $way, ", then rerun `blindhunk install`"),
            concat!(
                "the files in `details.files` were kept unchanged and every other file was processed; ",
                $way,
                ", then rerun `blindhunk install`"
            ),
        )
    };
}

/// The exit of a command whose plan keeps a file the user edited.
fn kept(plan: &Plan, applied: bool) -> Result<u8, CliError> {
    let kept: Vec<&Planned> = plan.actions.iter().filter(|a| a.user_modified).collect();
    if kept.is_empty() {
        return Ok(0);
    }
    // BlindHunk's own files have no marker lines to restore or delete.
    let separate = kept.iter().filter(|a| a.separate).count();
    let (preview, done) = if separate == 0 {
        kept_remedies!(
            "restore each kept block of `details.files` to its installed text or delete the whole block with both marker lines"
        )
    } else if separate == kept.len() {
        kept_remedies!("move each file of `details.files` aside")
    } else {
        kept_remedies!(
            "of `details.files`, restore or delete (with both marker lines) each kept block, and move a file that has none aside"
        )
    };
    let files: Vec<&str> = kept.iter().map(|a| a.path.as_str()).collect();
    let what = if separate == kept.len() {
        "differ from what install wrote"
    } else {
        "were edited"
    };
    let mut error = CliError::new(
        ErrorCode::UserModified,
        format!("{} file(s) {what} and are kept unchanged", files.len()),
    );
    error.remedy = Some(if applied { done } else { preview });
    error.details = Some(json!({"files": files}));
    Err(error)
}

pub fn execute(
    args: &InstallArgs,
    out: &mut dyn Write,
    _err: &mut dyn Write,
) -> Result<u8, CliError> {
    let cwd = std::env::current_dir().map_err(|e| io_failed("read", Path::new("."), &e))?;
    let root = paths::repo_root(&cwd).map_err(|e| paths::git_failed(&e))?;
    paths::refuse_unsure_root(&root)?;
    let scope = match args.scope {
        ScopeArg::Project => Scope::Project,
        ScopeArg::User => Scope::User,
    };
    let all = registry::entries();
    let hosts = select(&all, &args.host, scope)?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let base = paths::scope_root(scope, &root, home.as_deref())
        .ok_or_else(|| invalid("--scope user needs HOME to be an absolute directory"))?;
    let base = base
        .canonicalize()
        .and_then(ScopeRoot::hold)
        .map_err(|e| io_failed("resolve", &base, &e))?;
    let data = Location::from_env().map_err(store_error)?;
    let id = paths::root_id(&root).map_err(|e| paths::git_failed(&e))?;
    approval::refuse_foreign_data(&data)?;
    refuse_hidden_store(&data, &id, scope)?;
    let keep =
        "move the log named in the message aside and keep it, then rerun `blindhunk install`";
    for db in databases(&data, &id, scope) {
        approval::refuse_leftover(&db, keep, MAKE_ACCESSIBLE)?;
    }
    let journal = match scope {
        Scope::Project => SetupScope::Project(&id),
        Scope::User => SetupScope::User,
    };

    // A preview reads the store only; `--yes` locks before it looks at the journal, and plans
    // under the lock. A preview takes no lock, so it reads the journal last: after any wait for
    // the approvals.
    let approvals = || settled(|| configured(&root, args.policy.as_deref(), &data, &id));
    let mut store = None;
    let (written, (effective, repo_config)) = if args.yes {
        let opened = Store::open(&data).map_err(store_error)?;
        let lock = opened.lock(journal).map_err(store_error)?;
        let db = opened.setup(journal).map_err(store_error)?;
        let files = |txn: &str| db.files(txn);
        let written = journaled(db.transactions(), files, scope, &base.path, true)?;
        store = Some((opened, lock));
        (written, approvals()?)
    } else {
        let approved = approvals()?;
        let readonly = ReadOnlyStore::open(&data).map_err(store_error)?;
        let written = match readonly.setup(journal) {
            Some(view) => settled(|| {
                let files = |txn: &str| view.files(txn);
                journaled(view.transactions(), files, scope, &base.path, false)
            })?,
            None => HashSet::new(),
        };
        (written, approved)
    };
    let ctx = Ctx {
        root: &base,
        effective: &effective,
        written: &written,
    };
    let plan = plan(&ctx, &hosts, scope)?;
    let mut report = Report {
        root: cell(&base.path.display().to_string()),
        default_hosts: args.host.is_empty(),
        repo_config,
        plan: &plan,
        applied: false,
        txn_id: None,
    };
    let as_text = args.output.format() == Format::Text;
    let mut body = if as_text {
        text(&report)
    } else {
        String::new()
    };
    // The text plan is out before the first write; with `--json` only its way out is checked.
    if args.yes {
        show(out, &body).map_err(|e| {
            let mut error = CliError::new(
                ErrorCode::IoError,
                format!("cannot write the plan, so nothing was applied: {e}"),
            );
            error.remedy = Some("make standard output writable, then rerun `blindhunk install`");
            error
        })?;
    } else if as_text {
        let _ = writeln!(
            body,
            "NOT APPLIED, rerun with --yes: {}",
            rerun(args, &hosts)
        );
        write_report(out, &body, "the plan", 0)?;
    }
    if let Some((store, _lock)) = &store {
        pause_before_apply();
        if !plan.changes.is_empty() {
            let db = store.setup(journal).map_err(store_error)?;
            report.txn_id = Some(apply(&db, scope, &plan.changes, TxnKind::Install, None)?);
            report.applied = true;
        }
    }
    let body = if !as_text {
        format!("{:#}\n", json!(report))
    } else if let Some(txn) = &report.txn_id {
        format!("APPLIED as transaction {txn}\n")
    } else if args.yes {
        "nothing to change\n".to_owned()
    } else {
        String::new()
    };
    write_report(out, &body, "the result", 0).map_err(|mut e| {
        if let Some(txn) = &report.txn_id {
            e.message = format!("transaction {txn} is applied, but {}", e.message);
        }
        e
    })?;
    kept(&plan, args.yes)
}

/// Waits until `over`; a command that a test holds never goes on by itself.
#[cfg(feature = "test-hooks")]
fn hold_until(over: impl Fn() -> bool) {
    let limit = Instant::now() + Duration::from_secs(60);
    while !over() {
        if Instant::now() > limit {
            std::process::abort();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(feature = "test-hooks")]
fn pause_before_apply() {
    let Some(dir) = std::env::var_os("BLINDHUNK_TEST_INSTALL_PAUSE_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    std::fs::write(dir.join("paused"), "").expect("write `paused`");
    hold_until(|| dir.join("resume").exists());
}

#[cfg(not(feature = "test-hooks"))]
fn pause_before_apply() {}

/// Tells a test that a read of the store is about to be repeated, and holds it while the test
/// keeps the file. Gives how long that took.
#[cfg(feature = "test-hooks")]
fn second_look() -> Duration {
    let began = Instant::now();
    if let Some(path) = std::env::var_os("BLINDHUNK_TEST_INSTALL_SECOND_LOOK") {
        let path = PathBuf::from(path);
        // A file that is not made shows as the test's wait running out.
        let _ = std::fs::File::create(&path);
        hold_until(|| !path.exists());
    }
    began.elapsed()
}

#[cfg(not(feature = "test-hooks"))]
fn second_look() -> Duration {
    Duration::ZERO
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_hosts_have_no_default_for_the_user_scope() {
        let all = registry::release_entries();
        let found = select(&all, &[], Scope::Project).unwrap();
        assert_eq!(
            found.iter().map(|e| e.id).collect::<Vec<_>>(),
            ["agents-md"]
        );
        let error = select(&all, &[], Scope::User).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        assert!(error.message.contains("--host"), "{}", error.message);
    }

    #[test]
    fn only_a_store_error_is_looked_at_again_and_not_for_ever() {
        for (code, ok_at, calls) in [(ErrorCode::StoreError, 3, 3), (ErrorCode::StoreBusy, 3, 1)] {
            let mut n = 0;
            let got = settled(|| {
                n += 1;
                if n < ok_at {
                    Err(CliError::new(code, "no"))
                } else {
                    Ok(())
                }
            });
            assert_eq!((n, got.is_ok()), (calls, calls == ok_at));
        }
        let began = Instant::now();
        let lasting = settled::<()>(|| Err(CliError::new(ErrorCode::StoreError, "no")));
        assert_eq!(lasting.unwrap_err().code, ErrorCode::StoreError);
        let took = began.elapsed();
        assert!((1..10).contains(&took.as_secs()), "{took:?}");
    }
}
