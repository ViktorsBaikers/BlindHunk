//! `blindhunk install`: the plan and the apply of a first install, and what all five install
//! commands do before and after their plan.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use blindhunk_repo::identity::file_digest;
use blindhunk_repo::store::readonly::ReadOnlyStore;
use blindhunk_repo::store::setup::{FileRow, InstallLock, SetupScope, Txn, TxnKind};
use blindhunk_repo::store::{Location, Store, StoreError};
use blindhunk_repo::walk;
use serde::Serialize;
use serde_json::json;

use super::approval::{self, RepoState, show, show_aside};
use super::block::{self, Located, shown};
use super::config::{Effective, requested_capabilities, switched_off};
use super::guard::{
    Guarded, Refusal, ScopeRoot, guard_target, io_failed, refuse_too_large, refuse_unwritable,
};
use super::journal::{
    BlockChange, Change, apply, refuse_if_pending, repair_flag, replay, store_error,
};
use super::parse::check_would_be;
use super::paths::{self, RepoRoot};
use super::registry::{self, AdapterEntry, Capability, Scope, Strategy, Support, Target};
use crate::cli::{CliError, ErrorCode, Format, InstallAction, InstallArgs, ScopeArg};
use crate::render::{cell, shell_word, write_report};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Action {
    Create,
    InsertBlock,
    ReplaceBlock,
    RemoveBlock,
    SeparateFile,
    Delete,
    None,
}

impl Action {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::InsertBlock => "insert-block",
            Self::ReplaceBlock => "replace-block",
            Self::RemoveBlock => "remove-block",
            Self::SeparateFile => "separate-file",
            Self::Delete => "delete",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Serialize)]
pub(super) struct Host {
    pub id: &'static str,
    pub version: u32,
    pub requested_capabilities: Vec<Capability>,
}

/// What the plan does to one file.
#[derive(Clone, Debug, Serialize)]
pub(super) struct Planned {
    /// Printable.
    pub path: String,
    pub action: Action,
    pub current_digest: Option<String>,
    pub intended_digest: Option<String>,
    /// A block of the file was edited: the file is kept as it is.
    pub user_modified: bool,
    #[serde(skip)]
    pub separate: bool,
    /// Kept, although `install update` would take the file over.
    #[serde(skip)]
    pub updatable: bool,
    /// Kept, and only the newer blindhunk that recorded it takes it over.
    #[serde(skip)]
    pub upgrade: bool,
    /// The file is there but could not be read: its digests are unknown, not absent.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    pub note: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Plan {
    pub hosts: Vec<Host>,
    pub scope: Scope,
    pub actions: Vec<Planned>,
    pub host_trust_prompt: &'static str,
    /// What no action says, printable.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip)]
    pub changes: Vec<Change>,
}

/// What a plan is made from.
pub(super) struct Ctx<'a> {
    root: &'a Rc<ScopeRoot>,
    effective: &'a Effective,
    written: &'a Written,
    /// The flags of this run, as a note repeats them.
    flags: String,
}

/// What the journal says of the files that `install` finds.
#[derive(Default)]
pub(super) struct Written {
    /// The version that wrote each path and digest of a committed transaction.
    digests: HashMap<(String, String), u32>,
    /// The newest version that each path and adapter has installed.
    recorded: HashMap<(String, String), u32>,
    /// The recorded region of each installed block, by path, adapter and ID.
    blocks: HashMap<(String, String, String), Vec<u8>>,
}

impl Written {
    fn recorded(&self, at: &Guarded, entry: &AdapterEntry) -> Option<u32> {
        let path = at.path.to_str().unwrap_or_default().to_owned();
        self.recorded.get(&(path, entry.id.to_owned())).copied()
    }

    fn block(&self, at: &Guarded, entry: &AdapterEntry, block: &str) -> Option<&[u8]> {
        let path = at.path.to_str().unwrap_or_default().to_owned();
        let key = (path, entry.id.to_owned(), block.to_owned());
        self.blocks.get(&key).map(Vec::as_slice)
    }
}

fn invalid(message: impl Into<String>) -> CliError {
    CliError::new(ErrorCode::InvalidArgument, message)
}

/// The adapters of `all` that `--host` names, each once, or without it every supported one of the
/// scope. Nothing of a list with an unknown or unsupported host is taken (DEC-004).
pub(super) fn select<'a>(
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
            let mut error = invalid(format!(
                "no host of this build installs at --scope {flag}, with `--host` or without"
            ));
            // Only the user scope can be without a host: `agents-md` installs into a project.
            error.remedy =
                Some("leave out `--scope user`: the hosts of this build install into a repository");
            Err(error)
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
            error.details = Some(Box::new(json!({"known_ids": known})));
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
        error.details = Some(Box::new(json!({"unsupported": listed})));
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

const FIX_FILE: &str = "fix the file named in the message, then rerun {run}";

/// The `--host` and `--scope` flags of a command over `hosts`, as a hint repeats them.
pub(super) fn run_flags<'a>(hosts: impl IntoIterator<Item = &'a str>, scope: Scope) -> String {
    let mut ids: Vec<&str> = Vec::new();
    for host in hosts {
        if !ids.contains(&host) {
            ids.push(host);
        }
    }
    let mut flags = String::new();
    if !ids.is_empty() {
        let _ = write!(flags, " --host {}", cell(&ids.join(",")));
    }
    flags.push_str(repair_flag(scope));
    flags
}

fn scope_of(args: &InstallArgs) -> Scope {
    match args.scope {
        ScopeArg::Project => Scope::Project,
        ScopeArg::User => Scope::User,
    }
}

/// The `--policy` flag of `args`, printable: only `install` and `install update` read one.
fn policy_flag(args: &InstallArgs) -> String {
    let read = matches!(args.action, None | Some(InstallAction::Update));
    let policy = args.policy.as_ref().filter(|_| read);
    policy.map_or_else(String::new, |policy| policy_word(policy))
}

/// `--policy=P` as a command repeats it, with its leading space.
pub(super) fn policy_word(policy: &Path) -> String {
    cell(&format!(
        " --policy={}",
        shell_word(&policy.to_string_lossy())
    ))
}

/// `error` of the run of `args`: its remedy names the command with the flags it was given.
pub(super) fn with_flags(args: &InstallArgs, mut error: CliError) -> CliError {
    // What `--host` holds goes into a command only when it was accepted, and is not repeated
    // where it is what was refused.
    let scope = scope_of(args);
    let accepted = !matches!(
        error.code,
        ErrorCode::InvalidArgument | ErrorCode::AdapterUnsupported
    ) && select(&registry::entries(), &args.host, scope).is_ok();
    let hosts = args.host.iter().filter(|_| accepted).map(String::as_str);
    error
        .flags
        .get_or_insert_with(|| Box::new(run_flags(hosts, scope) + &policy_flag(args)));
    error
}

/// The refusal of the file `path` for what it holds.
pub(super) fn in_file(path: &Path, mut error: CliError) -> CliError {
    let path = cell(&path.display().to_string());
    error.message = format!("`{path}`: {}", error.message);
    error.remedy = Some(FIX_FILE);
    error
}

/// How a note about a file ends: with the way to `install`, which writes nothing of a switched-off
/// host.
fn then_install(flags: &str, off: bool) -> String {
    match off {
        true => String::new(),
        false => format!(", then run `blindhunk install{flags}`"),
    }
}

/// A separate file is BlindHunk's own: it is created, or left as it is.
fn separate(
    written: &Written,
    flags: &str,
    at: &Guarded,
    entry: &AdapterEntry,
    target: &Target,
    current: Option<&(Vec<u8>, String)>,
    off: bool,
) -> Result<Outcome, CliError> {
    let body: String = target.blocks.iter().map(|b| b.body).collect();
    let mut outcome = Outcome::default();
    match current {
        None => {
            check_would_be(body.as_bytes(), target.format).map_err(|e| in_file(&at.path, e))?;
            outcome.blocks.push(BlockChange {
                adapter: entry.id,
                adapter_version: entry.version,
                block: String::new(),
                prev_region: None,
                new_region: Some(body.clone().into_bytes()),
                cut: None,
            });
            outcome.bytes = Some(body.into_bytes());
        }
        Some((_, digest)) if *digest == file_digest(body.as_bytes()) => {}
        Some((_, digest)) => {
            let path = at.path.to_str().unwrap_or_default().to_owned();
            // Written by an install, so no edit of the user: another version.
            let Some(&version) = written.digests.get(&(path, digest.clone())) else {
                outcome.user_modified = true;
                outcome.note = Some("the file differs from the one that install writes".into());
                return Ok(outcome);
            };
            // `update` takes only what is installed, and leaves what a newer blindhunk did.
            let recorded = written.recorded(at, entry);
            let version = recorded.map_or(version, |recorded| recorded.max(version));
            outcome.note = Some(if version > entry.version {
                format!("holds version {version}, written by a newer blindhunk; upgrade blindhunk")
            } else if recorded.is_some() {
                format!("holds another version; run `blindhunk install update{flags}`")
            } else {
                let then = then_install(flags, off);
                format!(
                    "holds another version, which no journal row of this scope records; move it aside{then}"
                )
            });
        }
    }
    Ok(outcome)
}

/// What is said of an intact block of this version that no journal row here records, as a clone of
/// a repository that commits the file has it (DEC-048 (2)).
pub(super) fn installed_elsewhere(block: &str) -> String {
    format!(
        "block `{block}` was installed elsewhere: no journal row here records it, and `uninstall` here does not remove it"
    )
}

/// Whether the body of `region` is `body`; line ends are the user's business.
pub(super) fn holds_body(bytes: &[u8], region: &block::Region, body: &str) -> bool {
    std::str::from_utf8(&bytes[region.body.clone()]).is_ok_and(|held| held.lines().eq(body.lines()))
}

fn joined(notes: impl Iterator<Item = String>) -> Option<String> {
    let notes: Vec<String> = notes.collect();
    (!notes.is_empty()).then(|| notes.join("; "))
}

/// The missing blocks of one file, or why it is kept.
fn managed(
    written: &Written,
    flags: &str,
    at: &Guarded,
    owners: &[(&AdapterEntry, &Target)],
    off: &[&str],
    current: Option<&(Vec<u8>, String)>,
) -> Result<Outcome, CliError> {
    let mut bytes = current.map(|(bytes, _)| bytes.clone()).unwrap_or_default();
    let mut outcome = Outcome::default();
    let refused = |why: String| in_file(&at.path, CliError::new(ErrorCode::ConfigInvalid, why));
    let mut missing = Vec::new();
    // `update` leaves a block without a row, so it is not named for a file that has one.
    let mut unrecorded = false;
    let mut elsewhere = Vec::new();
    for &(entry, target) in owners {
        let then = then_install(flags, off.contains(&entry.id));
        for body in target.blocks {
            match block::locate(&bytes, target.format, entry.id, body.id) {
                // Nothing of a switched-off host is inserted.
                Located::Absent if off.contains(&entry.id) => {}
                Located::Absent => missing.push((entry, target.format, body)),
                // The version is what the marker says; line ends are the user's business.
                Located::Present(found) => {
                    let version = found.marker.version;
                    let block = format!("block `{}:{}`", entry.id, body.id);
                    let mut by_hand = false;
                    let note = match version.cmp(&entry.version) {
                        Ordering::Equal => {
                            let ours = holds_body(&bytes, &found, body.body);
                            let lines = &bytes[found.lines.clone()];
                            match written.block(at, entry, body.id) {
                                Some(region) if !ours && !region.ends_with(lines) => {
                                    outcome.user_modified = true;
                                    outcome.note = Some(format!(
                                        "{block} differs from the one the journal records"
                                    ));
                                    continue;
                                }
                                None if !ours => {
                                    by_hand = true;
                                    format!(
                                        "no journal row records {block}, and its body is not the one that install writes; remove it by hand with both marker lines{then}"
                                    )
                                }
                                None => {
                                    let name = format!("{}:{}", entry.id, body.id);
                                    elsewhere.push(installed_elsewhere(&name));
                                    continue;
                                }
                                Some(_) => continue,
                            }
                        }
                        Ordering::Greater => match written.recorded(at, entry) {
                            Some(newer) if newer >= version => format!(
                                "{block} is version {version}, written by a newer blindhunk; upgrade blindhunk"
                            ),
                            // Only the marker says so.
                            _ => format!(
                                "{block} is marked version {version}, which this build does not know; upgrade blindhunk"
                            ),
                        },
                        Ordering::Less => match written.recorded(at, entry) {
                            Some(newer) if newer > entry.version => format!(
                                "{block} is recorded as version {newer}, written by a newer blindhunk; upgrade blindhunk"
                            ),
                            Some(_) if written.block(at, entry, body.id).is_some() => format!(
                                "{block} is of an older version; run `blindhunk install update{flags}`"
                            ),
                            _ => {
                                by_hand = true;
                                format!(
                                    "{block} is of an older version, which no journal row of this scope records; remove it by hand with both marker lines{then}"
                                )
                            }
                        },
                    };
                    // An edited block is never hidden by this.
                    if !outcome.user_modified && (by_hand || !unrecorded) {
                        outcome.note = Some(note);
                    }
                    unrecorded |= by_hand;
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
    let stays = outcome.user_modified || outcome.note.is_some() || missing.is_empty();
    if outcome.note.is_none() && !elsewhere.is_empty() {
        outcome.note = Some(elsewhere.join("; "));
    }
    // A block that its adapter does not write here is only named; a recorded one is for the
    // commands that act on the journal.
    let strays = block::markers(&bytes, owners[0].1.format).unwrap_or_default();
    let strays = strays.iter().filter_map(|region| {
        let marker = &region.marker;
        let (entry, _) = owners.iter().find(|(e, _)| e.id == marker.adapter)?;
        let writes = |t: &Target| t.blocks.iter().any(|b| b.id == marker.block);
        let written_here = owners.iter().any(|(e, t)| e.id == entry.id && writes(t));
        if written_here || written.block(at, entry, &marker.block).is_some() {
            return None;
        }
        let id = shown(&marker.adapter);
        let name = shown(&format!("{}:{}", marker.adapter, marker.block));
        let upgrade = match marker.version > entry.version {
            true => "upgrade blindhunk, or ",
            false => "",
        };
        Some(format!(
            "`{id}` does not write block `{name}` into this file; {upgrade}remove it by hand with both marker lines"
        ))
    });
    outcome.note = joined(outcome.note.take().into_iter().chain(strays));
    if stays {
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
            block: body.id.to_owned(),
            prev_region: None,
            new_region: Some(edited.region),
            cut: None,
        });
    }
    check_would_be(&bytes, format).map_err(|e| in_file(&at.path, e))?;
    outcome.bytes = Some(bytes);
    Ok(outcome)
}

/// What is said of a host with every capability switched off, beside what is said of the file:
/// `install` writes nothing of it, and `uninstall` is named only for what it removes.
fn left_out(
    written: &Written,
    scope: Scope,
    at: &Guarded,
    (entry, target): (&AdapterEntry, &Target),
    current: Option<&(Vec<u8>, String)>,
    cause: &str,
) -> String {
    let mut note = format!("{cause}, so `install` writes nothing of `{}`", entry.id);
    // Of each recorded block that the file holds, whether it stands as recorded.
    let intact: Vec<bool> = current.map_or_else(Vec::new, |(bytes, _)| {
        if target.strategy == Strategy::SeparateFile {
            let recorded = written.block(at, entry, "");
            return recorded.map(|whole| whole == bytes).into_iter().collect();
        }
        let blocks = target.blocks.iter().filter_map(|body| {
            let region = written.block(at, entry, body.id)?;
            match block::locate(bytes, target.format, entry.id, body.id) {
                Located::Present(found) => Some(found.ends(bytes, region)),
                Located::Absent => None,
                Located::Unverified(_) => Some(false),
            }
        });
        blocks.collect()
    });
    if !intact.is_empty() && intact.iter().all(|&intact| intact) {
        let flags = run_flags([entry.id], scope);
        let _ = write!(
            note,
            "; what is installed stays, and `blindhunk install uninstall{flags}` removes it"
        );
    }
    note
}

/// The bytes and the digest of a guarded target that is there.
type Read<'a> = dyn Fn(&Guarded) -> Result<(Vec<u8>, String), CliError> + 'a;

/// Guards and reads every target of `hosts` once, and says what an install does to it under
/// `effective`; without it no host counts as switched off.
fn targets(
    root: &Rc<ScopeRoot>,
    written: &Written,
    flags: &str,
    effective: Option<&Effective>,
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
    let (mode, dir_mode) = scope.modes();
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
        let off: Vec<_> = owners
            .iter()
            .filter_map(|&owner| {
                let switched = effective.and_then(|e| switched_off(e, owner.0.capabilities));
                switched.map(|(cause, _)| (owner, cause))
            })
            .collect();
        let ids: Vec<&str> = off.iter().map(|((entry, _), _)| entry.id).collect();
        let held = current.as_ref();
        // What the file holds is judged alike for a switched-off host; nothing is added for it.
        let mut outcome = if !whole {
            managed(written, flags, &at, &owners, &ids, held)?
        } else if held.is_none() && !ids.is_empty() {
            Outcome::default()
        } else {
            separate(written, flags, &at, entry, target, held, !ids.is_empty())?
        };
        let left = off
            .iter()
            .map(|(owner, cause)| left_out(written, scope, &at, *owner, held, cause));
        outcome.note = joined(outcome.note.take().into_iter().chain(left));
        refuse_too_large(&at.path, outcome.bytes.as_deref())?;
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
            updatable: false,
            upgrade: false,
            unread: false,
            note: outcome.note,
        });
        if let Some(bytes) = outcome.bytes {
            changes.push(Change {
                before,
                bytes: Some(bytes),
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

/// What `committed` rows and the `installed` ones of them say of the files.
fn written(committed: &[FileRow], installed: &[FileRow]) -> Written {
    let rows = committed.iter();
    let digests = rows.filter_map(|r| {
        let key = (r.path.clone(), r.post_digest.clone()?);
        Some((key, r.adapter_version))
    });
    let mut recorded: HashMap<(String, String), u32> = HashMap::new();
    let mut blocks = HashMap::new();
    for row in installed {
        let at = (row.path.clone(), row.adapter.clone(), row.block.clone());
        blocks.insert(at, row.new_region.clone().unwrap_or_default());
        let key = (row.path.clone(), row.adapter.clone());
        let version = recorded.entry(key).or_default();
        *version = row.adapter_version.max(*version);
    }
    Written {
        digests: digests.collect(),
        recorded,
        blocks,
    }
}

/// Why `install` would refuse `hosts` before it writes anything, if it would; nothing is
/// written. `committed` are the rows of the journal of `scope`, and `read` gives a target that is
/// there. Below a home, a `.git` file of the root is left unread.
pub(super) fn preview(
    base: &Path,
    below_home: bool,
    committed: &[FileRow],
    effective: Option<&Effective>,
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
    // The notes, which the journal shapes, are not looked at.
    let written = written(committed, &[]);
    targets(&root, &written, "", effective, hosts, scope, read)?;
    Ok(())
}

/// Whether `install` of `hosts` below `root` would write a file; also when it would refuse,
/// since it then says why.
pub(super) fn would_write(root: &Rc<ScopeRoot>, hosts: &[&AdapterEntry], scope: Scope) -> bool {
    let none = Written::default();
    let planned = targets(root, &none, "", None, hosts, scope, &read_target);
    planned.map_or(true, |(_, changes)| !changes.is_empty())
}

fn read_target(at: &Guarded) -> Result<(Vec<u8>, String), CliError> {
    walk::read_bytes(&at.root.path, &at.real()?).map_err(|e| io_failed("read", &at.path, &e))
}

/// What an install of `hosts` does, and what it says of each host.
pub(super) fn plan(ctx: &Ctx<'_>, hosts: &[&AdapterEntry], scope: Scope) -> Result<Plan, CliError> {
    let (actions, changes) = targets(
        ctx.root,
        ctx.written,
        &ctx.flags,
        Some(ctx.effective),
        hosts,
        scope,
        &read_target,
    )?;
    let trusts = hosts
        .iter()
        .filter(|e| switched_off(ctx.effective, e.capabilities).is_none())
        .flat_map(|e| e.targets)
        .any(Target::needs_trust);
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
        notes: Vec::new(),
        changes,
    })
}

/// The effective configuration and what the repository file counts for. An approval that cannot
/// be read and an invalid file refuse the command (DEC-046).
pub(super) fn configured(
    policy: Option<&Path>,
    session: &Session,
) -> Result<(Effective, &'static str), CliError> {
    let (root, data, id) = (&session.root, &session.data, &session.id);
    let fix = FIX_FILE;
    let (effective, state) =
        approval::effective_for(root, policy).map_err(|e| approval::config_failed(e, fix))?;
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
        RepoState::Invalid(e) => return Err(approval::config_failed(e, fix)),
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

/// A store directory or database that is a link, or no directory, reads as absent: an approval or
/// a pending transaction in it would not be seen.
fn refuse_hidden_store(
    data: &Location,
    id: &str,
    scope: Scope,
    accessible: &'static str,
) -> Result<(), CliError> {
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
                remedy = Some(accessible);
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
pub(super) fn settled<T>(mut read: impl FnMut() -> Result<T, CliError>) -> Result<T, CliError> {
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
fn refuse_pending_else_written(
    transactions: Result<Vec<Txn>, StoreError>,
    files: impl Fn(&str) -> Result<Vec<FileRow>, StoreError>,
    scope: Scope,
    root: &Path,
    locked: bool,
) -> Result<Written, CliError> {
    let transactions = transactions.map_err(store_error)?;
    refuse_if_pending(&transactions, &files, scope, root, locked, None)?;
    let net = replay(&transactions, files).map_err(store_error)?;
    Ok(written(&net.committed, &net.installed))
}

#[derive(Serialize)]
pub(super) struct Report<'a> {
    pub root: String,
    pub default_hosts: bool,
    pub repo_config: &'static str,
    #[serde(flatten)]
    pub plan: &'a Plan,
    pub applied: bool,
    pub txn_id: Option<String>,
    /// The transactions that were only marked aborted or put back.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aborted: Vec<String>,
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
        if ids.is_empty() {
            "none".to_owned()
        } else {
            ids.join(", ")
        },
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
        let digest = |d: &Option<String>| {
            let none = if file.unread { "unknown" } else { "absent" };
            d.clone().unwrap_or_else(|| none.into())
        };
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
    for note in &plan.notes {
        let _ = writeln!(out, "note: {note}");
    }
    let _ = writeln!(out, "host_trust_prompt: {}", plan.host_trust_prompt);
    out
}

/// The command that applies the previewed plan.
fn rerun(args: &InstallArgs, hosts: &[&AdapterEntry]) -> String {
    let mut command = format!("blindhunk {}", args.command_name());
    let ids = hosts.iter().filter(|_| !args.host.is_empty()).map(|e| e.id);
    command.push_str(&run_flags(ids, scope_of(args)));
    command.push_str(&policy_flag(args));
    if args.output.no_color {
        command.push_str(" --no-color");
    }
    cell(&command) + " --yes"
}

/// The two remedies for kept files, after a preview and after `--yes`; `$way` resolves them.
macro_rules! kept_remedies {
    ($way:literal) => {
        (
            concat!("nothing was written; ", $way, ", then rerun {run}"),
            concat!(
                "the files in `details.files` were kept unchanged and every other file was processed; ",
                $way,
                ", then rerun {run}"
            ),
        )
    };
}

/// The exit of a command whose plan keeps a file the user edited.
pub(super) fn kept(
    plan: &Plan,
    applied: bool,
    action: Option<InstallAction>,
) -> Result<u8, CliError> {
    let kept: Vec<&Planned> = plan.actions.iter().filter(|a| a.user_modified).collect();
    if kept.is_empty() {
        return Ok(0);
    }
    // BlindHunk's own files have no marker lines to restore or delete.
    let separate = kept.iter().filter(|a| a.separate).count();
    let updatable = kept.iter().filter(|a| a.updatable).count();
    let upgrade = kept.iter().filter(|a| a.upgrade).count();
    let (preview, done) = if upgrade == kept.len() {
        kept_remedies!("upgrade blindhunk, which wrote the newer version that is recorded here")
    } else if upgrade > 0 {
        kept_remedies!(
            "upgrade blindhunk for the files whose note names it, and of the others restore or delete (with both marker lines) each kept block and move a file that has none aside"
        )
    } else if updatable == kept.len() {
        kept_remedies!(
            "run `blindhunk install update{flags}`, which takes over what these files hold"
        )
    } else if updatable > 0 {
        kept_remedies!(
            "run `blindhunk install update{flags}` for the files whose note names it, and of the others restore or delete (with both marker lines) each kept block and move a file that has none aside"
        )
    } else if separate == 0 {
        kept_remedies!(
            "restore each kept block of `details.files` to its installed text, with the blank line that install put before it, or delete the whole block with both marker lines"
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
    // A rollback that wrote has no row for a kept file, so that file can be rolled back later.
    error.remedy = Some(match (applied, action) {
        (true, Some(InstallAction::Rollback)) if separate == 0 => {
            kept_remedies!(
                "restore each kept block of `details.files` to its installed text, with the blank line that install put before it"
            )
            .1
        }
        (true, Some(InstallAction::Rollback)) if separate == kept.len() => {
            kept_remedies!("restore each file of `details.files` to its installed content").1
        }
        (true, Some(InstallAction::Rollback)) => {
            kept_remedies!(
                "restore each kept block and file of `details.files` to what install wrote"
            )
            .1
        }
        (true, _) => done,
        (false, _) => preview,
    });
    error.details = Some(Box::new(json!({"files": files})));
    Err(error)
}

/// What every install command knows before its plan.
pub(super) struct Session {
    pub scope: Scope,
    pub root: RepoRoot,
    /// The scope root.
    pub base: Rc<ScopeRoot>,
    pub data: Location,
    /// The root ID of the repository.
    pub id: String,
    /// The store and the lock of the scope that `--yes` holds to the end.
    pub locked: Option<(Store, InstallLock)>,
}

impl Session {
    pub fn journal(&self) -> SetupScope<'_> {
        journal_of(self.scope, &self.id)
    }
}

pub(super) fn journal_of(scope: Scope, id: &str) -> SetupScope<'_> {
    match scope {
        Scope::Project => SetupScope::Project(id),
        Scope::User => SetupScope::User,
    }
}

pub(super) type Files<'a> = dyn Fn(&str) -> Result<Vec<FileRow>, StoreError> + 'a;

/// Refuses the databases of `scope` that nothing may open.
pub(super) fn guard_store(data: &Location, id: &str, scope: Scope) -> Result<(), CliError> {
    let accessible = "make the store directory that holds the path named in the message accessible, then rerun {run}";
    refuse_hidden_store(data, id, scope, accessible)?;
    let keep = "move the log named in the message aside and keep it, out of its directory, then rerun {run}";
    let link = "move the link named in the message aside, out of its directory, then rerun {run}";
    databases(data, id, scope)
        .iter()
        .try_for_each(|db| approval::refuse_leftover(db, keep, accessible, link))
}

/// The remedy of a preview whose message names the repair that heals the journal.
fn named_cure(mut error: CliError) -> CliError {
    let cures = [
        (
            "`blindhunk install repair --yes`",
            "close other blindhunk processes, then run `blindhunk install repair --yes`, then rerun {run}",
        ),
        (
            "`blindhunk install repair --scope user --yes`",
            "close other blindhunk processes, then run `blindhunk install repair --scope user --yes`, then rerun {run}",
        ),
    ];
    if error.code == ErrorCode::StoreError {
        let named = cures
            .iter()
            .find(|(command, _)| error.message.contains(command));
        error.remedy = named.map(|(_, remedy)| *remedy).or(error.remedy);
    }
    error
}

/// What all five commands do before their plan: the root, which must be sure, the scope and the
/// hosts, the guard of the store and its leftover log, the lock of `--yes`, and the reads of the
/// configuration and of the journal of the scope in the order that each needs.
pub(super) fn before_plan<H, C, J>(
    args: &InstallArgs,
    hosts: impl FnOnce(Scope) -> Result<H, CliError>,
    configured: impl Fn(&Session) -> Result<C, CliError>,
    journaled: impl Fn(&Session, Result<Vec<Txn>, StoreError>, &Files<'_>) -> Result<J, CliError>,
) -> Result<(Session, H, C, J), CliError> {
    let cwd = std::env::current_dir().map_err(|e| io_failed("read", Path::new("."), &e))?;
    let root = paths::repo_root(&cwd).map_err(|e| paths::git_failed(&e))?;
    paths::refuse_unsure_root(&root)?;
    let scope = scope_of(args);
    let hosts = hosts(scope)?;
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
    guard_store(&data, &id, scope)?;
    let mut session = Session {
        scope,
        root,
        base,
        data,
        id,
        locked: None,
    };

    // A preview reads the store only; `--yes` locks before it looks at the journal, and plans
    // under the lock. A preview takes no lock, so it reads the journal last: after any wait for
    // the approvals.
    let approvals = |session: &Session| settled(|| configured(session));
    let (read, config) = if args.yes {
        let store = Store::open(&session.data).map_err(store_error)?;
        let lock = store.lock(session.journal()).map_err(store_error)?;
        let db = store.setup(session.journal()).map_err(store_error)?;
        session.locked = Some((store, lock));
        let files = |txn: &str| db.files(txn);
        let read = journaled(&session, db.transactions(), &files).map_err(named_cure)?;
        (read, approvals(&session).map_err(named_cure)?)
    } else {
        // The approvals lie in the same database, so they meet its fault first.
        let config = approvals(&session).map_err(named_cure)?;
        let readonly = ReadOnlyStore::open(&session.data).map_err(store_error)?;
        let read = match readonly.setup(session.journal()) {
            Some(view) => settled(|| {
                let files = |txn: &str| view.files(txn);
                journaled(&session, view.transactions(), &files)
            }),
            None => journaled(&session, Ok(Vec::new()), &|_| Ok(Vec::new())),
        }
        .map_err(named_cure)?;
        (read, config)
    };
    Ok((session, hosts, config, read))
}

/// Writes the text plan before any write; a preview ends with the command that applies it, or says
/// that there is `nothing` to apply. With `--json`, `--yes` puts the plan on standard error when it
/// `writes` a file.
pub(super) fn announce(
    args: &InstallArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
    report: &Report<'_>,
    hosts: &[&AdapterEntry],
    writes: bool,
    nothing: bool,
) -> Result<(), CliError> {
    let as_text = args.output.format() == Format::Text;
    let mut body = if as_text { text(report) } else { String::new() };
    // The text plan is out before the first write.
    if args.yes {
        let aside = if as_text || !writes {
            Ok(())
        } else {
            show_aside(err, &text(report))
        };
        show(out, &body).and(aside).map_err(|e| {
            let mut error = CliError::new(
                ErrorCode::IoError,
                format!("cannot write the plan, so nothing was applied: {e}"),
            );
            error.remedy = Some("make standard output writable, then rerun {run}");
            error
        })?;
    } else if as_text {
        if nothing {
            body.push_str("nothing to change\n");
        } else {
            let again = rerun(args, hosts);
            let _ = writeln!(body, "NOT APPLIED, rerun with --yes: {again}");
        }
        write_report(out, &body, "the plan", 0)?;
    }
    Ok(())
}

/// Writes what was done, or with `--json` the one document.
pub(super) fn conclude(
    args: &InstallArgs,
    out: &mut dyn Write,
    report: &Report<'_>,
    after: &str,
) -> Result<(), CliError> {
    let body = if args.output.format() != Format::Text {
        format!("{:#}\n", json!(report))
    } else if args.yes {
        let mut body = String::new();
        for txn in &report.aborted {
            let _ = writeln!(body, "transaction {txn} is marked aborted");
        }
        match &report.txn_id {
            Some(txn) => {
                let _ = writeln!(body, "APPLIED as transaction {txn}");
            }
            None if body.is_empty() && after.is_empty() => body.push_str("nothing to change\n"),
            None => {}
        }
        // What only the apply could tell.
        body.push_str(after);
        body
    } else {
        String::new()
    };
    write_report(out, &body, "the result", 0).map_err(|mut e| {
        if let Some(txn) = &report.txn_id {
            e.message = format!("transaction {txn} is applied, but {}", e.message);
        }
        e
    })?;
    Ok(())
}

pub fn execute(
    args: &InstallArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, CliError> {
    install(args, out, err).map_err(|e| with_flags(args, e))
}

fn install(args: &InstallArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<u8, CliError> {
    let all = registry::entries();
    let (session, hosts, (effective, repo_config), written) = before_plan(
        args,
        |scope| select(&all, &args.host, scope),
        |session| configured(args.policy.as_deref(), session),
        |session, transactions, files| {
            let (scope, base) = (session.scope, &session.base.path);
            let locked = session.locked.is_some();
            refuse_pending_else_written(transactions, files, scope, base, locked)
        },
    )?;
    let (scope, base) = (session.scope, &session.base);
    let flags = run_flags(args.host.iter().map(String::as_str), scope);
    let ctx = Ctx {
        root: base,
        effective: &effective,
        written: &written,
        flags: flags + &policy_flag(args),
    };
    let plan = plan(&ctx, &hosts, scope)?;
    let mut report = Report {
        root: cell(&base.path.display().to_string()),
        default_hosts: args.host.is_empty(),
        repo_config,
        plan: &plan,
        applied: false,
        txn_id: None,
        aborted: Vec::new(),
    };
    let writes = plan.actions.iter().any(|a| a.action != Action::None);
    announce(args, out, err, &report, &hosts, writes, !writes)?;
    if let Some((store, _lock)) = &session.locked {
        pause_before_apply();
        if !plan.changes.is_empty() {
            let db = store.setup(session.journal()).map_err(store_error)?;
            let txn = apply(&db, scope, &plan.changes, &[], TxnKind::Install, None)?;
            report.txn_id = Some(txn);
            report.applied = true;
        }
    }
    conclude(args, out, &report, "")?;
    kept(&plan, args.yes, None)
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
pub(super) fn pause_before_apply() {
    let Some(dir) = std::env::var_os("BLINDHUNK_TEST_INSTALL_PAUSE_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    std::fs::write(dir.join("paused"), "").expect("write `paused`");
    hold_until(|| dir.join("resume").exists());
}

#[cfg(not(feature = "test-hooks"))]
pub(super) fn pause_before_apply() {}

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
        // Naming one would not help: no host of this build installs there.
        assert!(
            !error.message.contains("name the hosts"),
            "{}",
            error.message
        );
        assert!(error.resolved_remedy().contains("leave out `--scope user`"));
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
