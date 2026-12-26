//! The `adapters` domain: the managed blocks and separate files in project and host files, judged
//! against the install journals. A host's trust file is read only for the presence of this project.
//!
//! The item of the project scope is `<adapter>`, of the user scope `<adapter>@user`. Where the
//! blocks of an adapter in one scope differ in state, each is an item of its own,
//! `<adapter>[@user]:<path>[:<block>]`.

use std::collections::{BTreeMap, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use blindhunk_core::doctor::{DomainName, Item, Status};
use blindhunk_repo::git::holds_dot_git;
use blindhunk_repo::identity::file_digest;
use blindhunk_repo::record::RootKind;
use blindhunk_repo::store::readonly::ReadOnlyStore;
use blindhunk_repo::store::setup::{FileRow, SetupScope};
use blindhunk_repo::store::{Location, StoreError};

use super::hosts::{HostFile, Unread, look, no_home, project_file};
use super::repo::{rerun, shown_path};
use super::{Ctx, Does, Remedies, cut, item, lost_log, short, unread_store};
use crate::cli::ErrorCode;
use crate::setup::approval;
use crate::setup::block::{self, Region, shown};
use crate::setup::config::{Effective, switched_off};
use crate::setup::guard::{Guarded, Refusal, denied};
use crate::setup::install::{self, holds_body, installed_elsewhere, run_flags};
use crate::setup::journal::{Net, repair_command, repair_flag, replay, root_of, same_file};
use crate::setup::parse::{check_would_be, json_without_duplicates};
use crate::setup::paths::{self, RepoRoot};
use crate::setup::probe::{self, ProbeError};
use crate::setup::registry::{AdapterEntry, Format, Scope, Strategy, Support, Target};

/// The key of the trust file that lists the trusted projects.
// shortcut: the registry names no key for a trust file and only the test adapters have one; the
// first real host with trust state needs a field for it.
const TRUSTED: &str = "trusted_projects";

/// What the install journal of one scope says of this checkout or this home.
#[derive(Default)]
pub(super) struct Journal {
    /// Why it cannot be read, and what to do; then nothing is known to be installed by it.
    unknown: Option<Unread>,
    /// The log beside no database of this scope, which is the reason.
    lost: Option<PathBuf>,
    pub(super) net: Net,
    /// For a project that is the home: the files of the other scope's unfinished install.
    claimed: Vec<String>,
}

impl Journal {
    fn row(&self, adapter: &str, block: &str, path: &Path) -> Option<&FileRow> {
        self.net
            .installed
            .iter()
            .find(|r| r.adapter == adapter && r.block == block && same_file(&r.path, path))
    }

    /// The committed rows of the file at `path`, also the ones that a later one replaced.
    fn written(&self, path: &Path) -> impl Iterator<Item = &FileRow> {
        self.net
            .committed
            .iter()
            .filter(move |r| same_file(&r.path, path))
    }

    /// For a project that is the home: both journals speak of the same files. The own rows are
    /// asked before the other's, and what one cannot tell is unknown to both (DEC-054).
    pub(super) fn share(&mut self, other: &mut Journal) {
        let installed = self.net.installed.clone();
        let committed = self.net.committed.clone();
        let unknown = self.unknown.clone();
        self.net
            .installed
            .extend(other.net.installed.iter().cloned());
        self.net
            .committed
            .extend(other.net.committed.iter().cloned());
        other.net.installed.extend(installed);
        other.net.committed.extend(committed);
        self.unknown = self.unknown.take().or_else(|| other.unknown.clone());
        other.unknown = other.unknown.take().or(unknown);
        let paths = |net: &Net| net.pending.iter().map(|r| r.path.clone()).collect();
        self.claimed = paths(&other.net);
        other.claimed = paths(&self.net);
    }

    /// The item of what has no row here because the other scope is installing it: it is neither
    /// unrecorded nor installed elsewhere. `journal_only` gives it the reason and the remedy.
    fn claims(&self, path: &Path) -> Option<(Item, Does)> {
        let claimed = self.claimed.iter().any(|at| same_file(at, path));
        claimed.then(|| {
            let why = "an install is unfinished";
            let remedy = "blindhunk install repair".to_owned();
            (item(Status::Unverified, true, why, remedy), Does::Change)
        })
    }

    fn records(&self, adapter: &str, path: &Path) -> bool {
        self.net
            .installed
            .iter()
            .any(|r| r.adapter == adapter && same_file(&r.path, path))
    }
}

/// Why the journal of `scope` below `data` is one that no read sees.
fn unseen(data: &Location, root_id: &str, scope: Scope) -> Option<String> {
    let user = data.data.join("user");
    approval::store_fault(data, root_id)
        .unwrap_or_else(|e| Some(e.message))
        .or_else(|| {
            let not_dir = user.symlink_metadata().is_ok_and(|at| !at.is_dir());
            (scope == Scope::User && not_dir)
                .then(|| format!("{} is not a real directory", shown_path(&user)))
        })
        .or_else(|| {
            (scope == Scope::User)
                .then(|| approval::leftover(&user.join("setup.sqlite")))
                .flatten()
                .map(|(_, why)| short(&why))
        })
}

pub(super) fn journal(
    ctx: &Ctx,
    root_id: &str,
    scope: Scope,
    unsure: Option<String>,
    stored: bool,
) -> Journal {
    let unknown = |why, (does, remedy)| Journal {
        unknown: Some(Unread { why, remedy, does }),
        ..Journal::default()
    };
    if let Some(remedy) = unsure {
        let why = "the repository root is unknown: see the item `git`";
        return unknown(why.to_owned(), (Does::Change, remedy));
    }
    let (of, dir) = match scope {
        Scope::Project => (SetupScope::Project(root_id), format!("roots/{root_id}")),
        Scope::User => (SetupScope::User, "user".to_owned()),
    };
    let failed = |why| unknown(why, unread_store(ctx, stored, &dir));
    let data = match &ctx.data {
        Ok(data) => data,
        Err(e) => return failed(short(&e.to_string())),
    };
    // `install` writes the user scope only while the project's database is not lost either.
    let project = format!("roots/{root_id}");
    let user = (scope == Scope::User).then_some("user");
    for of in [Some(project.as_str()), user].into_iter().flatten() {
        if let Some((log, why)) = lost_log(data, of) {
            return Journal {
                lost: (of == dir).then_some(log),
                ..unknown(short(&why), unread_store(ctx, stored, of))
            };
        }
    }
    if let Some(why) = unseen(data, root_id, scope) {
        return failed(why);
    }
    let read = |e: StoreError| failed(short(&e.to_string()));
    match ReadOnlyStore::open(data).map(|store| store.setup(of)) {
        Ok(Some(view)) => view
            .transactions()
            .and_then(|all| replay(&all, |txn| view.files(txn)))
            .map_or_else(read, |net| Journal {
                net,
                ..Journal::default()
            }),
        Ok(None) => Journal::default(),
        Err(e) => read(e),
    }
}

fn install_command(id: &str, scope: Scope) -> String {
    format!("blindhunk install --host {id}{}", repair_flag(scope))
}

/// Without its NUL bytes, UTF-16 reads as ASCII.
fn plain(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().copied().filter(|&b| b != 0).collect()
}

/// The item of a journaled file of an adapter that this build does not have, while the file that
/// was `read` still is what was installed, or cannot be seen not to be.
fn held(read: &Result<Option<Vec<u8>>, Unread>, row: &FileRow, remove: String) -> Option<Item> {
    let bytes = match read {
        Ok(bytes) => bytes.as_ref()?,
        Err(unread) => {
            let why = format!("cannot be read: {}", unread.why);
            return Some(item(Status::Unverified, false, why, unread.remedy.clone()));
        }
    };
    let there = if row.block.is_empty() {
        row.post_digest.as_deref() == Some(file_digest(bytes).as_str())
    } else {
        let marker = format!(">>> blindhunk:{}:{} ", row.adapter, row.block);
        plain(bytes)
            .windows(marker.len())
            .any(|at| at == marker.as_bytes())
    };
    there.then(|| unsupported(format!("upgrade blindhunk, or {remove}")))
}

/// A block or file that a committed install wrote before the newest one.
fn older(what: &str, scope: Scope) -> Item {
    let why = format!("{what} is an older version that blindhunk wrote");
    let remedy = format!("blindhunk install update{}", repair_flag(scope));
    item(Status::Unverified, true, why, remedy)
}

/// An adapter that only the journal names.
fn unsupported(remedy: String) -> Item {
    let why = "the journal records an adapter that this build does not have";
    Item {
        reason: Some("unsupported_adapter".to_owned()),
        ..item(Status::Incompatible, true, why, remedy)
    }
}

fn edited(bytes: &[u8], region: &Region) -> bool {
    let body = blake3::hash(&bytes[region.body.clone()]);
    body.to_hex().as_str() != region.marker.blake3
}

/// Whether the body of `region` is the one that this build writes there.
fn current(bytes: &[u8], region: &Region, target: &Target) -> bool {
    let ours = target.blocks.iter().find(|b| b.id == region.marker.block);
    ours.is_some_and(|ours| holds_body(bytes, region, ours.body))
}

/// What the trust file of a host says of this project.
#[derive(Clone, Copy)]
enum Trust {
    Listed,
    NotListed,
    /// A link is on the way, and doctor follows none below the home.
    Linked,
    Unread,
}

fn listed(home: &Path, rel: &str, root: &Path) -> Trust {
    let bytes = match probe::read(home, rel) {
        Ok(bytes) => bytes,
        Err(ProbeError::Missing) => return Trust::NotListed,
        Err(ProbeError::Symlink) => return Trust::Linked,
        Err(_) => return Trust::Unread,
    };
    // A repeated key could be read either way; its text is never quoted.
    let Ok(serde_json::Value::Object(file)) = json_without_duplicates(&bytes) else {
        return Trust::Unread;
    };
    match file.get(TRUSTED) {
        None => Trust::NotListed,
        Some(serde_json::Value::Array(all)) => {
            let here = |one: &serde_json::Value| one.as_str().map(Path::new) == Some(root);
            if all.iter().any(here) {
                Trust::Listed
            } else {
                Trust::NotListed
            }
        }
        Some(_) => Trust::Unread,
    }
}

/// One block or file of an adapter in one scope.
struct Finding {
    /// A block in a file that its adapter does not write: it says nothing of the adapter's own.
    stray: bool,
    /// Its remedy stays while an install is unfinished: the file could not be read.
    own: bool,
    rel: String,
    block: String,
    item: Item,
    does: Does,
}

/// Why `install` is not named for some hosts.
enum Withheld {
    /// Its preview refuses them.
    Refused(Refusal),
    /// It cannot be asked: the target at the path, below a home, could not be read.
    Unread(Unread, PathBuf),
}

pub(super) struct Adapters<'a> {
    entries: &'a [AdapterEntry],
    /// The files that may hold blocks, read once.
    files: &'a [HostFile],
    root: &'a RepoRoot,
    home: &'a Result<PathBuf, &'static str>,
    /// Whether the project is the home.
    at_home: bool,
    /// By the place of the adapter in the registry (unknown ones last), its id and the scope.
    found: BTreeMap<(usize, String, Scope), Vec<Finding>>,
    trust: HashMap<&'static str, Trust>,
    /// The repair of an unfinished install of the project scope.
    repair: Option<String>,
    /// The unfinished installs without a file here, each an item of doctor's own.
    elsewhere: Vec<Item>,
    /// Of the layers that `install` would apply.
    pub(super) effective: Option<&'a Effective>,
}

impl<'a> Adapters<'a> {
    pub(super) fn new(
        entries: &'a [AdapterEntry],
        files: &'a [HostFile],
        root: &'a RepoRoot,
        home: &'a Result<PathBuf, &'static str>,
        at_home: bool,
    ) -> Self {
        Self {
            entries,
            files,
            root,
            home,
            at_home,
            found: BTreeMap::new(),
            trust: HashMap::new(),
            repair: None,
            elsewhere: Vec::new(),
            effective: None,
        }
    }

    /// The cause and the cure of a host that the configuration switches off.
    fn off(&self, entry: &AdapterEntry) -> Option<(String, String)> {
        let effective = self.effective?;
        switched_off(effective, entry.capabilities)
    }

    fn entry(&self, id: &str) -> Option<&'a AdapterEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    fn key(&self, id: &str, scope: Scope) -> (usize, String, Scope) {
        let at = self.entries.iter().position(|entry| entry.id == id);
        (at.unwrap_or(self.entries.len()), shown(id), scope)
    }

    fn add(&mut self, id: &str, file: &HostFile, block: &str, (item, does): (Item, Does)) {
        let item = Item {
            path: Some(shown_path(&file.path)),
            ..item
        };
        // A block that this build does not have in this file never stands for the adapter's own.
        let stray = !self.expected(file).iter().any(|(e, target)| {
            e.id == id && (block.is_empty() || target.blocks.iter().any(|b| b.id == block))
        });
        let finding = Finding {
            stray,
            own: file.read.is_err(),
            rel: file.rel.to_owned(),
            block: shown(block),
            item,
            does,
        };
        let key = self.key(id, file.scope);
        self.found.entry(key).or_default().push(finding);
    }

    /// The adapters that write `file`, each with its target there.
    fn expected(&self, file: &HostFile) -> Vec<(&'a AdapterEntry, &'a Target)> {
        self.entries
            .iter()
            .filter(|entry| entry.scopes.contains(&file.scope))
            .flat_map(|entry| {
                let here = entry.targets.iter().filter(|t| t.path == file.rel);
                here.map(move |target| (entry, target))
            })
            .collect()
    }

    /// Who is named for a file that cannot be judged: its writers, else who declares it.
    fn owners(&self, file: &HostFile) -> Vec<&'static str> {
        let writers: Vec<_> = self.expected(file).iter().map(|(e, _)| e.id).collect();
        if !writers.is_empty() {
            return writers;
        }
        let declares = |e: &&AdapterEntry| e.probes.contains(&file.rel);
        self.entries.iter().filter(declares).map(|e| e.id).collect()
    }

    pub(super) fn inspect(&mut self, file: &HostFile, journal: &Journal) {
        match &file.read {
            Err(unread) => {
                // No target: only a host that this build cannot install declares the file.
                let (remedy, does) = if self.expected(file).is_empty() {
                    let at = shown_path(&file.path);
                    let then = &unread.remedy;
                    let remedy = format!(
                        "nothing is to change unless {at} holds BlindHunk blocks; then {then}"
                    );
                    (remedy, Does::Nothing)
                } else {
                    (unread.remedy.clone(), unread.does)
                };
                for id in self.owners(file) {
                    let why = format!("cannot be read: {}", unread.why);
                    let item = item(Status::Unverified, false, why, remedy.clone());
                    self.add(id, file, "", (item, does));
                }
            }
            Ok(None) => {
                for (entry, _) in self.expected(file) {
                    if journal.records(entry.id, &file.path) {
                        let why = "the journal records it and there is no file";
                        let remedy = install_command(entry.id, file.scope);
                        let missing = item(Status::Missing, true, why, remedy);
                        self.add(entry.id, file, "", (missing, Does::Install));
                    }
                }
            }
            Ok(Some(bytes)) => {
                let (separate, managed): (Vec<_>, Vec<_>) = self
                    .expected(file)
                    .into_iter()
                    .partition(|(_, target)| target.strategy == Strategy::SeparateFile);
                for (entry, target) in &separate {
                    let item = self.separate(file, bytes, entry, target, journal);
                    self.add(entry.id, file, "", item);
                }
                // A JSON file that nothing writes holds no block.
                if !managed.is_empty() || (separate.is_empty() && file.format != Format::Json) {
                    self.blocks(file, bytes, journal);
                }
            }
        }
    }

    /// A separate file: the whole content is what was installed.
    fn separate(
        &mut self,
        file: &HostFile,
        bytes: &[u8],
        entry: &AdapterEntry,
        target: &'a Target,
        journal: &Journal,
    ) -> (Item, Does) {
        let at = shown_path(&file.path);
        let install = install_command(entry.id, file.scope);
        if let Some(unknown) = &journal.unknown {
            let why = format!("the install journal cannot be read: {}", unknown.why);
            let item = item(Status::Unverified, false, why, unknown.remedy.clone());
            return (item, unknown.does);
        }
        // `install` writes all blocks of a separate file, one after the other.
        let whole: String = target.blocks.iter().map(|b| b.body).collect();
        let current = whole.as_bytes() == bytes;
        let row = journal.row(entry.id, "", &file.path);
        let as_recorded =
            row.is_some_and(|r| r.post_digest.as_deref() == Some(file_digest(bytes).as_str()));
        if !current && !as_recorded {
            let digest = file_digest(bytes);
            let mut all = journal.written(&file.path);
            // `update` acts on recorded files only.
            if row.is_some()
                && let Some(old) = all.find(|r| {
                    r.adapter_version < entry.version
                        && r.post_digest.as_deref() == Some(digest.as_str())
                })
            {
                let older = Item {
                    version: Some(old.adapter_version.to_string()),
                    ..older("the file", file.scope)
                };
                return (older, Does::Update);
            }
            let why = "holds other content than blindhunk wrote";
            let remedy = format!("move {at} aside, then run {install}");
            let other = item(Status::Unverified, true, why, remedy);
            return (other, Does::ThenInstall);
        }
        let Some(row) = row else {
            if let Some(claimed) = journal.claims(&file.path) {
                return claimed;
            }
            let why = "no journal row records this file";
            let remedy = format!("remove {at} by hand, then run {install}");
            let unrecorded = Item {
                reason: Some("no_journal".to_owned()),
                ..item(Status::Unverified, true, why, remedy)
            };
            return (unrecorded, Does::ThenInstall);
        };
        let version = if as_recorded {
            row.adapter_version
        } else {
            entry.version
        };
        let (judged, does) = if entry.compatible.contains(&version) {
            self.trusted(file.scope, target)
        } else {
            let why = format!("this build does not know version {version}");
            let remedy = format!("upgrade blindhunk, or remove {at}");
            let unknown = Item {
                reason: Some("unsupported_adapter".to_owned()),
                ..item(Status::Incompatible, true, why, remedy)
            };
            (unknown, Does::Change)
        };
        let judged = Item {
            version: Some(version.to_string()),
            ..judged
        };
        (judged, does)
    }

    /// An installed block or file that is whole: available, unless the host does not trust the
    /// project. The trust of a host is about projects, so the user scope needs none.
    fn trusted(&mut self, scope: Scope, target: &Target) -> (Item, Does) {
        let available = (Item::new(String::new(), Status::Available), Does::Change);
        let Some(&rel) = target
            .trust_files
            .first()
            .filter(|_| scope == Scope::Project)
        else {
            return available;
        };
        let home = match self.home {
            Ok(home) => home,
            Err(remedy) => {
                let why = "the trust file is below the home, which is unknown";
                let item = item(Status::Unverified, false, why, (*remedy).to_owned());
                return (item, Does::Change);
            }
        };
        let root = &self.root.path;
        let trust = *self
            .trust
            .entry(rel)
            .or_insert_with(|| listed(home, rel, root));
        let at = shown_path(&home.join(rel));
        match trust {
            Trust::Listed => available,
            Trust::NotListed => {
                let why = "the host does not list this project as trusted";
                let remedy = format!(
                    "accept the host trust prompt for {} ({at})",
                    shown_path(root)
                );
                (item(Status::Untrusted, true, why, remedy), Does::Change)
            }
            Trust::Linked => {
                let why = "whether the host trusts this project is behind a link";
                (item(Status::Unverified, false, why, look(&at)), Does::Look)
            }
            Trust::Unread => {
                let why = "whether the host trusts this project cannot be read";
                let remedy = rerun(format!("make {at} a readable trust file"));
                (item(Status::Unverified, false, why, remedy), Does::Change)
            }
        }
    }

    fn blocks(&mut self, file: &HostFile, bytes: &[u8], journal: &Journal) {
        let at = shown_path(&file.path);
        let mut expected = self.expected(file);
        expected.retain(|(_, target)| target.strategy == Strategy::ManagedBlock);
        let regions = match block::markers(bytes, file.format) {
            Ok(regions) => regions,
            Err(why) => {
                let named = plain(bytes).windows(10).any(|found| found == b"blindhunk:");
                if expected.is_empty() && !named {
                    return;
                }
                let remedy = rerun(format!("repair {at} by hand as the detail says"));
                for id in self.owners(file) {
                    let item = item(Status::Unverified, false, short(&why), remedy.clone());
                    self.add(id, file, "", (item, Does::Change));
                }
                return;
            }
        };
        if regions.is_empty() && expected.is_empty() {
            return;
        }
        // A block in a file that does not parse, or inside a table of the user, has no effect.
        let broken = check_would_be(bytes, file.format)
            .err()
            .map(|e| short(&e.message));
        // The blocks beside which `install` adds nothing to the file, each with its remedy.
        let mut stops = Vec::new();
        for region in &regions {
            let (item, does) = self.block(file, bytes, region, broken.as_deref(), journal);
            // `update` adds nothing beside an older block that it cannot write either.
            let stuck = matches!(does, Does::ThenInstall)
                && self
                    .entry(&region.marker.adapter)
                    .is_some_and(|e| region.marker.version < e.version);
            if edited(bytes, region) || item.status == Status::Incompatible || stuck {
                stops.push((&region.marker, item.remedy.clone(), does));
            }
            self.add(
                &region.marker.adapter,
                file,
                &region.marker.block,
                (item, does),
            );
        }
        for (entry, target) in expected {
            let has = |block: &str| {
                let mut all = regions.iter().map(|region| &region.marker);
                all.any(|m| m.adapter == entry.id && m.block == block)
            };
            let install = install_command(entry.id, file.scope);
            if target.blocks.iter().any(|b| has(b.id)) {
                let sibling = |m: &block::Marker| {
                    m.adapter == entry.id && target.blocks.iter().any(|b| b.id == m.block)
                };
                let older = |m: &block::Marker| sibling(m) && m.version < entry.version;
                let stop = stops.iter().find(|(m, _, _)| sibling(m));
                let (remedy, does) = match stop {
                    Some((_, Some(remedy), does)) => (remedy.clone(), *does),
                    _ if regions.iter().any(|r| older(&r.marker)) => {
                        let update = format!("blindhunk install update{}", repair_flag(file.scope));
                        (update, Does::Update)
                    }
                    _ => (install.clone(), Does::Install),
                };
                for missing in target.blocks.iter().filter(|b| !has(b.id)) {
                    let why = "the block is not in the file";
                    let item = item(Status::Missing, true, why, remedy.clone());
                    self.add(entry.id, file, missing.id, (item, does));
                }
            } else if journal.records(entry.id, &file.path) {
                let why = "the journal records blocks that are not in the file";
                let gone = item(Status::Missing, true, why, install);
                self.add(entry.id, file, "", (gone, Does::Install));
            } else if self.off(entry).is_some() {
                // Nothing of it is here, and `install` adds nothing.
            } else if let Some(why) = &broken {
                let remedy = rerun(format!("make {at} a file that parses"));
                let item = item(Status::Unverified, false, why.clone(), remedy);
                self.add(entry.id, file, "", (item, Does::Change));
            } else if let Err(Withheld::Refused(refused)) =
                self.preview(&[entry], file.scope, journal)
                && refused.error.code == ErrorCode::ConfigInvalid
            {
                // `install` would refuse the file, so it is not the remedy.
                let remedy = rerun(format!(
                    "change {at} as the detail says, so that it can take the blocks"
                ));
                let item = item(
                    Status::Unverified,
                    false,
                    short(&refused.error.message),
                    remedy,
                );
                self.add(entry.id, file, "", (item, Does::Change));
            }
        }
    }

    /// The state of one block that the file holds.
    fn block(
        &mut self,
        file: &HostFile,
        bytes: &[u8],
        region: &Region,
        broken: Option<&str>,
        journal: &Journal,
    ) -> (Item, Does) {
        let marker = &region.marker;
        let version = Some(marker.version.to_string());
        let (id, at) = (shown(&marker.adapter), shown_path(&file.path));
        let edited = edited(bytes, region);
        let note = if edited {
            "; keep a copy of what you changed in it"
        } else {
            ""
        };
        let install = install_command(&id, file.scope);
        let remove = format!("remove the {id} block from {at}");
        let entry = self
            .entry(&marker.adapter)
            .filter(|entry| entry.support == Support::Supported);
        let compatible = entry.is_some_and(|e| e.compatible.contains(&marker.version));
        if !compatible {
            let (why, upgrade) = match entry {
                Some(entry) if marker.version > entry.version => (
                    "the block is newer than this build",
                    "upgrade blindhunk, or ",
                ),
                Some(_) => ("this build does not know the version of the block", ""),
                None => ("this build does not support the adapter", ""),
            };
            let remedy = format!("{upgrade}{remove}{note}");
            let unsupported = Item {
                version,
                reason: Some("unsupported_adapter".to_owned()),
                ..item(Status::Incompatible, true, why, remedy)
            };
            return (unsupported, Does::Change);
        }
        let name = shown(&format!("{}:{}", marker.adapter, marker.block));
        let target = self.expected(file).into_iter().find(|(entry, target)| {
            entry.id == marker.adapter && target.blocks.iter().any(|b| b.id == marker.block)
        });
        let by_hand = format!("{remove} by hand, then run {install}{note}");
        // Where its adapter does not write it, `install` puts no block back.
        let Some((entry, target)) = target else {
            let why = format!("`{id}` does not write block `{name}` into this file");
            let remedy = format!("{remove} by hand{note}");
            let stray = Item {
                version,
                ..item(Status::Unverified, true, why, remedy)
            };
            return (stray, Does::Change);
        };
        let row = journal.row(&marker.adapter, &marker.block, &file.path);
        let recorded = row.and_then(|row| row.new_region.as_deref());
        let (judged, does) = if edited {
            let why = format!("the body of block `{name}` does not match its marker");
            let remedy = format!("remove the edited block from {at} by hand, then run {install}");
            let edited = item(Status::Unverified, true, why, format!("{remedy}{note}"));
            (edited, Does::ThenInstall)
        } else if let Some(why) = broken {
            let remedy = rerun(format!("fix {at} by hand as the detail says"));
            (item(Status::Unverified, true, why, remedy), Does::Change)
        } else if let Some(unknown) = &journal.unknown {
            let why = format!("the install journal cannot be read: {}", unknown.why);
            let item = item(Status::Unverified, false, why, unknown.remedy.clone());
            (item, unknown.does)
        } else if let Some(claimed) = journal.claims(&file.path).filter(|_| row.is_none()) {
            claimed
        } else if row.is_none() && marker.version == entry.version && current(bytes, region, target)
        {
            // Only a digest mismatch is `unverified` (REQ-020).
            let (mut judged, does) = self.trusted(file.scope, target);
            let told = installed_elsewhere(&name);
            judged.detail = Some(match judged.detail.take() {
                Some(why) => format!("{why}; {told}"),
                None => told,
            });
            (judged, does)
        } else if row.is_none() {
            let why = format!("no journal row records block `{name}`");
            let unrecorded = Item {
                reason: Some("no_journal".to_owned()),
                ..item(Status::Unverified, true, why, by_hand)
            };
            (unrecorded, Does::ThenInstall)
        } else if !recorded.is_some_and(|r| r.ends_with(&bytes[region.lines.clone()]))
            && !(marker.version == entry.version && current(bytes, region, target))
        {
            let lines = &bytes[region.lines.clone()];
            let mut all = journal.written(&file.path);
            if all.any(|r| {
                r.adapter_version < entry.version
                    && r.adapter == marker.adapter
                    && r.block == marker.block
                    && r.new_region.as_ref().is_some_and(|n| n.ends_with(lines))
            }) {
                (older(&format!("block `{name}`"), file.scope), Does::Update)
            } else {
                let why = format!("block `{name}` differs from the one the journal records");
                let differs = item(Status::Unverified, true, why, by_hand);
                (differs, Does::ThenInstall)
            }
        } else {
            self.trusted(file.scope, target)
        };
        (Item { version, ..judged }, does)
    }

    /// What only the journals say: lost logs, unsupported adapters and unfinished transactions.
    /// Gives what has to come first: keeping a log, else finishing an install.
    pub(super) fn journal_only(
        &mut self,
        journals: &[(Scope, Journal); 2],
        root_id: &str,
    ) -> Option<String> {
        let mut first = None;
        let mut kept = None;
        let mut read = HashMap::new();
        for (scope, journal) in journals {
            let scope = *scope;
            // Told even where no adapter would name it.
            if let (Some(log), Some(unknown)) = (&journal.lost, &journal.unknown) {
                let id = match scope {
                    Scope::Project => "/leftover-log",
                    Scope::User => "/leftover-log@user",
                };
                let remedy = unknown.remedy.clone();
                kept.get_or_insert(remedy.clone());
                self.elsewhere.push(Item {
                    id: id.to_owned(),
                    path: Some(shown_path(log)),
                    ..item(Status::Unverified, false, unknown.why.clone(), remedy)
                });
            }
            // Without a home there is no user file to name; its unfinished install still shows.
            for row in &journal.net.installed {
                if !self.here(scope, row, root_id) {
                    continue;
                }
                let supported = self
                    .entry(&row.adapter)
                    .is_some_and(|e| e.support == Support::Supported);
                let key = self.key(&row.adapter, scope);
                let at = shown_path(Path::new(&row.path));
                let told = |f: &Finding| f.item.path.as_ref() == Some(&at);
                if supported || self.found.get(&key).is_some_and(|all| all.iter().any(told)) {
                    continue;
                }
                // Below a home only the existence of the file is looked at.
                let found = if self.below_home(scope) {
                    let gone = [ErrorKind::NotFound, ErrorKind::NotADirectory];
                    let seen = Path::new(&row.path).symlink_metadata();
                    (!seen.is_err_and(|e| gone.contains(&e.kind())))
                        .then(|| unsupported("upgrade blindhunk".to_owned()))
                } else {
                    let remove = match row.block.as_str() {
                        "" => format!("remove {at}"),
                        _ => format!("remove the {} block from {at}", key.1),
                    };
                    let rel = Path::new(&row.path).strip_prefix(&self.root.path);
                    rel.ok().and_then(Path::to_str).and_then(|rel| {
                        let known = self.files.iter();
                        let mut known = known.filter(|f| f.scope == scope && f.rel == rel);
                        let bytes = match known.next() {
                            Some(file) => &file.read,
                            None => read
                                .entry(rel.to_owned())
                                .or_insert_with(|| project_file(&self.root.path, rel)),
                        };
                        held(bytes, row, remove)
                    })
                };
                let Some(found) = found else { continue };
                let item = Item {
                    path: Some(at.clone()),
                    ..found
                };
                let block = shown(&row.block);
                self.found.entry(key).or_default().push(Finding {
                    stray: false,
                    own: false,
                    rel: at,
                    block,
                    item,
                    does: Does::Change,
                });
            }
            if !journal.net.unfinished {
                continue;
            }
            let pending_rows = journal.net.pending.iter();
            let here: Vec<&FileRow> = pending_rows
                .filter(|row| self.here(scope, row, root_id))
                .collect();
            let mut repair = repair_command(scope);
            // `repair` refuses a transaction with an adapter that it does not have.
            if journal.net.pending.iter().any(|row| root_of(row).is_none()) {
                repair = format!("upgrade blindhunk, then run {repair}");
            }
            // The next step is one command that a shell runs; what else helps stays in the items.
            first.get_or_insert_with(|| repair_command(scope));
            // `--fix` runs that repair too, but never for a guessed root.
            if scope == Scope::User || self.root.root_unsure.is_none() {
                repair.push_str(" (or blindhunk doctor --fix --yes)");
            }
            let why = "an install is unfinished";
            let pending = |path: String, repair: &str| Item {
                path: Some(path),
                reason: Some("recovery_pending".to_owned()),
                ..item(Status::Unverified, true, why, repair.to_owned())
            };
            // Linked worktrees share the journal, and the user scope every home of one store.
            if here.is_empty() {
                let at = journal.net.pending.first();
                let at = at.map(|row| shown_path(Path::new(&row.path)));
                // `repair` reverts each row below its own root (DEC-055), but without a HOME
                // it has no user scope to open.
                if scope == Scope::User
                    && self.home.is_err()
                    && let Some(at) = &at
                {
                    repair = format!("{repair} with HOME set to the home that holds {at}");
                }
                let id = match scope {
                    Scope::Project => "/unfinished-install",
                    Scope::User => "/unfinished-install@user",
                };
                self.elsewhere.push(Item {
                    id: id.to_owned(),
                    path: at.clone(),
                    ..pending(at.unwrap_or_default(), &repair)
                });
            }
            let pending_paths: Vec<String> = journal
                .net
                .pending
                .iter()
                .map(|row| shown_path(Path::new(&row.path)))
                .collect();
            let base = self.base(scope).map(Path::to_owned);
            for row in here {
                let at = shown_path(Path::new(&row.path));
                let rel = base.as_ref();
                let rel = rel.and_then(|base| Path::new(&row.path).strip_prefix(base).ok());
                let rel = rel.map_or_else(|| at.clone(), shown_path);
                let key = self.key(&row.adapter, scope);
                let all = self.found.entry(key).or_default();
                let same = |f: &Finding| f.item.path.as_ref() == Some(&at);
                all.retain(|f| f.own || !same(f));
                // A file that cannot be read keeps its finding: the revert refuses it too.
                if let Some(finding) = all.iter_mut().find(|f| same(f)) {
                    if finding.item.reason.is_none() {
                        finding.item.reason = Some("recovery_pending".to_owned());
                        let detail = finding.item.detail.take().unwrap_or_default();
                        finding.item.detail = Some(format!("{detail}; {why}"));
                    }
                    continue;
                }
                all.push(Finding {
                    stray: false,
                    own: false,
                    rel,
                    block: String::new(),
                    item: pending(at, &repair),
                    does: Does::Repair,
                });
            }
            // Until then `install` refuses the scope, whatever else is to be done there.
            // A project that is the home shares its files, so the other scope waits too, unless
            // it has a repair of its own.
            for (key, findings) in &mut self.found {
                for finding in findings {
                    let own = key.2 == scope;
                    let path = finding.item.path.as_ref();
                    let shared = !own && path.is_some_and(|p| pending_paths.contains(p));
                    if (!own && !self.at_home)
                        || finding.item.status == Status::Available
                        || finding.own
                    {
                        continue;
                    }
                    if shared {
                        finding.item.reason = Some("recovery_pending".to_owned());
                    }
                    if own || finding.does != Does::Repair {
                        finding.item.remedy = Some(repair.clone());
                        finding.does = Does::Repair;
                    }
                }
            }
            if scope == Scope::Project || self.at_home {
                self.repair.get_or_insert_with(|| repair.clone());
            }
        }
        kept.or(first)
    }

    /// The root of `scope`, while there is one.
    fn base(&self, scope: Scope) -> Option<&Path> {
        match scope {
            Scope::Project => Some(&self.root.path),
            Scope::User => self.home.as_ref().ok().map(PathBuf::as_path),
        }
    }

    /// Whether the rules below a home hold for `scope` (DEC-054).
    fn below_home(&self, scope: Scope) -> bool {
        scope == Scope::User || self.at_home
    }

    /// Whether `row` is of this checkout or this home: its scope root, taken from the target of
    /// its adapter as `install` does, is the root. Where this build does not know the target, only
    /// a linked worktree of this repository on the way makes it another place (DEC-054).
    fn here(&self, scope: Scope, row: &FileRow, root_id: &str) -> bool {
        let Some(base) = self.base(scope) else {
            return false;
        };
        let real = base.canonicalize();
        let base = real.as_deref().unwrap_or(base);
        if let Some(root) = root_of(row) {
            return root == base;
        }
        let linked = |dir: &Path| {
            let root = RepoRoot {
                path: dir.to_owned(),
                kind: RootKind::Git,
                root_unsure: None,
            };
            holds_dot_git(dir) && paths::root_id(&root).is_ok_and(|id| id == root_id)
        };
        let path = Path::new(&row.path);
        let mut way = path.ancestors().skip(1).take_while(|at| *at != base);
        path.starts_with(base) && (self.below_home(scope) || !way.any(linked))
    }

    /// Whether `install` may be named for `hosts` in `scope`: what its preview says of them,
    /// from the bytes that were read.
    fn preview(
        &self,
        hosts: &[&AdapterEntry],
        scope: Scope,
        journal: &Journal,
    ) -> Result<(), Withheld> {
        // Without a home there is no file of the user scope to judge.
        let Some(base) = self.base(scope) else {
            return Ok(());
        };
        let below_home = self.below_home(scope);
        let unread = self.files.iter().find_map(|file| {
            let mut targets = hosts.iter().flat_map(|entry| entry.targets);
            let ours = file.scope == scope && targets.any(|t| t.path == file.rel);
            let unread = file.read.as_ref().err().filter(|_| ours && below_home);
            unread.map(|unread| Withheld::Unread(unread.clone(), file.path.clone()))
        });
        if let Some(unread) = unread {
            return Err(unread);
        }
        let read = |at: &Guarded| {
            let rel = at.path.strip_prefix(&at.root.path).ok();
            let mut files = self.files.iter();
            let file = files.find(|f| f.scope == scope && rel == Some(Path::new(f.rel)));
            match file.map(|f| &f.read) {
                Some(Ok(Some(bytes))) => Ok((bytes.clone(), file_digest(bytes))),
                Some(Err(unread)) => {
                    Err(denied(&at.path, &format!("cannot be read: {}", unread.why)))
                }
                _ => Err(denied(&at.path, "cannot be read")),
            }
        };
        let committed = &journal.net.committed;
        let effective = self.effective;
        install::preview(base, below_home, committed, effective, hosts, scope, &read)
            .map_err(Withheld::Refused)
    }

    /// Chooses once what keeps a remedy that names `install` from working (DEC-054): a journal
    /// that cannot be read, a refusal of `install`, or the layer that `blocked` names.
    fn settle(&mut self, journals: &[(Scope, Journal); 2], blocked: Option<&str>) {
        let [(_, project), (_, user)] = journals;
        let mut asked = BTreeMap::new();
        let mut found = std::mem::take(&mut self.found);
        for (key, findings) in &mut found {
            let (id, scope) = (&key.1, key.2);
            let journal = match scope {
                Scope::Project => project,
                Scope::User => user,
            };
            // Neither scope names `install` while the project journal cannot be read.
            let unread = journal.unknown.as_ref().or(project.unknown.as_ref());
            for finding in findings.iter_mut().filter(|f| f.does.names_install()) {
                if let Some(unknown) = unread {
                    finding.item.remedy = Some(unknown.remedy.clone());
                    finding.does = unknown.does;
                    continue;
                }
                let answer = asked.entry((scope, id.clone())).or_insert_with(|| {
                    self.entry(id)
                        .map_or(Ok(()), |entry| self.preview(&[entry], scope, journal))
                });
                if let (Err(withheld), Some(base)) = (&*answer, self.base(scope)) {
                    let (why, remedy, does) = match withheld {
                        Withheld::Unread(unread, at) => {
                            let why = format!("{} cannot be read: {}", shown_path(at), unread.why);
                            (why, unread.remedy.clone(), unread.does)
                        }
                        Withheld::Refused(refusal) => {
                            let what = if base.is_dir() {
                                let file = base.join(&finding.rel);
                                let at = shown_path(refusal.dir.as_deref().unwrap_or(&file));
                                format!("change {at} as the detail says")
                            } else {
                                "set HOME to a directory".to_owned()
                            };
                            let why = short(&refusal.error.message);
                            let why = format!("`install` refuses it: {why}");
                            (why, rerun(what), Does::Change)
                        }
                    };
                    let detail = finding.item.detail.take().unwrap_or_default();
                    finding.item.detail = Some(format!("{detail}; {why}"));
                    finding.item.remedy = Some(remedy);
                    finding.does = does;
                    continue;
                }
                let run = match finding.does {
                    Does::ThenInstall => "",
                    _ => "run ",
                };
                // `update` acts on what is recorded, whatever is switched off.
                let off = self.entry(id).and_then(|entry| self.off(entry));
                let mut off = off.filter(|_| finding.does != Does::Update);
                // What goes by hand goes without the host: `install` writes nothing of it.
                let by_hand = off.is_some() && finding.does == Does::ThenInstall;
                let missing = finding.item.status == Status::Missing;
                // The key is the cause of what is missing only.
                if let Some((cause, _)) = off.as_ref().filter(|_| missing || !by_hand) {
                    let detail = finding.item.detail.take().unwrap_or_default();
                    finding.item.detail = Some(format!("{detail}; {cause}"));
                }
                let mut keep_off = String::new();
                if by_hand {
                    let then = format!(", then run {}", install_command(id, scope));
                    if let Some(remedy) = &mut finding.item.remedy {
                        *remedy = remedy.replace(&then, ", then rerun blindhunk doctor");
                    }
                    finding.does = Does::Change;
                    off = None;
                } else if off.is_some()
                    && missing
                    && journal.net.installed.iter().any(|row| {
                        row.adapter == *id
                            && (finding.block.is_empty() || row.block == finding.block)
                            && finding.item.path == Some(shown_path(Path::new(&row.path)))
                    })
                {
                    // A recorded block that is gone also leads out with the host kept off.
                    let flags = run_flags([id.as_str()], scope);
                    keep_off = format!(
                        ", or, to keep it off, run `blindhunk install repair{flags} --yes`, then `blindhunk install uninstall{flags} --yes`"
                    );
                }
                let layer = blocked.map(|layer| format!("fix the item `{layer}`"));
                let first = layer.or_else(|| off.map(|(_, set)| set));
                if let (Some(first), Some(remedy)) = (first, &mut finding.item.remedy) {
                    *remedy = format!("{first} first, then {run}{remedy}{keep_off}");
                }
            }
        }
        self.found = found;
    }

    /// The items, and whether `blindhunk install` is the way to a first adapter.
    pub(super) fn items(
        mut self,
        journals: &[(Scope, Journal); 2],
        blocked: Option<&str>,
        remedies: &mut Remedies,
    ) -> (Vec<Item>, bool) {
        let [(_, project), _] = journals;
        let mut installable = project.unknown.is_none() && !project.net.unfinished;
        let supported = self
            .entries
            .iter()
            .filter(|entry| entry.support == Support::Supported);
        for entry in supported {
            let installed = |scope| {
                let found = self.found.get(&self.key(entry.id, scope));
                found.is_some_and(|all| all.iter().any(|finding| !finding.stray))
            };
            if installed(Scope::Project) || installed(Scope::User) {
                installable = false;
                continue;
            }
            let scope = if entry.scopes.contains(&Scope::Project) {
                Scope::Project
            } else {
                Scope::User
            };
            let install = install_command(entry.id, scope);
            let why = "not installed";
            // While a journal of its scopes cannot be read, nothing says that it is not installed.
            let unread = journals
                .iter()
                .filter(|(scope, _)| entry.scopes.contains(scope))
                .find_map(|(_, journal)| journal.unknown.as_ref());
            let (absent, does) = match (unread, self.off(entry)) {
                (Some(unknown), _) => {
                    let why = format!("{why}; the install journal cannot be read: {}", unknown.why);
                    // An unsure root: what is below this directory says nothing of the repository.
                    let status = if self.root.root_unsure.is_some() {
                        Status::Unverified
                    } else {
                        Status::Missing
                    };
                    let item = item(status, false, why, unknown.remedy.clone());
                    (item, unknown.does)
                }
                (None, Some((cause, set))) => {
                    let why = format!("{why}; {cause}");
                    let item = item(Status::Missing, true, why, rerun(set));
                    (item, Does::Nothing)
                }
                (None, None) => {
                    let (remedy, does) = match &self.repair {
                        Some(repair) => (repair.clone(), Does::Repair),
                        None => (install, Does::Install),
                    };
                    (item(Status::Missing, true, why, remedy), does)
                }
            };
            let target = entry.targets.first().map_or("", |target| target.path);
            let path = (scope == Scope::Project && !target.is_empty())
                .then(|| shown_path(&self.root.path.join(target)));
            let absent = Item { path, ..absent };
            let finding = Finding {
                stray: false,
                own: false,
                rel: target.to_owned(),
                block: String::new(),
                item: absent,
                does,
            };
            let key = self.key(entry.id, scope);
            self.found.entry(key).or_default().push(finding);
        }
        // `install` adds every default host at once, or none; a switched-off one adds nothing.
        let hosts: Vec<&AdapterEntry> = self
            .entries
            .iter()
            .filter(|e| e.support == Support::Supported && e.scopes.contains(&Scope::Project))
            .collect();
        installable = installable
            && hosts.iter().any(|entry| self.off(entry).is_none())
            && self.preview(&hosts, Scope::Project, project).is_ok();
        self.settle(journals, blocked);
        let mut items = Vec::new();
        for ((_, adapter, scope), findings) in self.found {
            let id = match scope {
                Scope::Project => adapter,
                Scope::User => format!("{adapter}@user"),
            };
            for (item, does) in merged(id, findings) {
                remedies.push((DomainName::Adapters, item.id.clone(), does));
                items.push(item);
            }
        }
        cut(&mut items, "adapters");
        items.append(&mut self.elsewhere);
        if let Err(remedy) = self.home {
            items.push(no_home(remedy));
        }
        (items, installable)
    }
}

/// One item while every block of the adapter in the scope says the same, else one for each.
fn merged(id: String, findings: Vec<Finding>) -> Vec<(Item, Does)> {
    let same = |a: &Item, b: &Item| {
        (
            a.status,
            a.determined,
            &a.reason,
            &a.remedy,
            &a.path,
            &a.version,
        ) == (
            b.status,
            b.determined,
            &b.reason,
            &b.remedy,
            &b.path,
            &b.version,
        )
    };
    let one = findings
        .windows(2)
        .all(|two| same(&two[0].item, &two[1].item));
    if one {
        const MAX_DETAILS: usize = 5;
        let mut details: Vec<String> = Vec::new();
        for detail in findings.iter().filter_map(|f| f.item.detail.as_ref()) {
            if !details.contains(detail) {
                if details.len() == MAX_DETAILS {
                    details.push("...".to_owned());
                    break;
                }
                details.push(detail.clone());
            }
        }
        let first = findings.into_iter().next().map(|f| {
            let item = Item {
                id,
                detail: (!details.is_empty()).then(|| details.join("; ")),
                ..f.item
            };
            (item, f.does)
        });
        return first.into_iter().collect();
    }
    findings
        .into_iter()
        .map(|finding| {
            let block = match finding.block.as_str() {
                "" => String::new(),
                block => format!(":{block}"),
            };
            let item = Item {
                id: format!("{id}:{}{block}", finding.rel),
                ..finding.item
            };
            (item, finding.does)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use blindhunk_repo::record::RootKind;

    use super::*;
    use crate::setup::registry::Block;

    const SEPARATE: &[Target] = &[Target {
        path: "own.toml",
        format: Format::Toml,
        strategy: Strategy::SeparateFile,
        blocks: &[
            Block {
                id: "a",
                body: "a = 1\n",
            },
            Block {
                id: "b",
                body: "b = 2\n",
            },
        ],
        trust_files: &[],
        trust_keys: &[],
    }];

    /// The registry of this build has no such target: a separate file is judged by its strategy,
    /// whatever its format, and holds all blocks, as `install` writes them.
    #[test]
    fn a_separate_file_is_judged_by_its_strategy() {
        let entries = [AdapterEntry {
            id: "own",
            support: Support::Supported,
            version: 1,
            compatible: 1..=1,
            scopes: &[Scope::Project],
            probes: &[],
            targets: SEPARATE,
            hook_events: &[],
            capabilities: &[],
        }];
        let root = RepoRoot {
            path: PathBuf::from("/nonexistent/repo"),
            kind: RootKind::Directory,
            root_unsure: None,
        };
        let home = Err("set HOME");
        let bytes = b"a = 1\nb = 2\n".to_vec();
        let file = HostFile {
            scope: Scope::Project,
            rel: "own.toml",
            path: root.path.join("own.toml"),
            format: Format::Toml,
            read: Ok(Some(bytes.clone())),
        };
        let row = FileRow {
            adapter: "own".to_owned(),
            adapter_version: 1,
            block: String::new(),
            path: file.path.to_string_lossy().into_owned(),
            mode: 0o644,
            pre_digest: None,
            post_digest: Some(file_digest(&bytes)),
            prev_region: None,
            new_region: None,
            created: true,
            temp: None,
        };
        let journal = Journal {
            net: Net {
                installed: vec![row],
                ..Net::default()
            },
            ..Journal::default()
        };
        let mut adapters = Adapters::new(&entries, &[], &root, &home, false);
        adapters.inspect(&file, &journal);
        let journals = [(Scope::Project, journal), (Scope::User, Journal::default())];
        let (items, _) = adapters.items(&journals, None, &mut Vec::new());
        assert_eq!(
            (items[0].id.as_str(), items[0].status),
            ("own", Status::Available),
            "{items:?}"
        );
    }

    /// DEC-054 (1): while `install` cannot be asked, because a target below the home could not be
    /// read, no item of that adapter and scope names it.
    #[test]
    fn an_adapter_with_an_unread_target_below_home_is_named_no_install() {
        const TARGETS: &[Target] = &[
            Target {
                path: "a.toml",
                format: Format::Toml,
                strategy: Strategy::ManagedBlock,
                blocks: &[Block {
                    id: "a",
                    body: "a = 1\n",
                }],
                trust_files: &[],
                trust_keys: &[],
            },
            Target {
                path: "b.toml",
                format: Format::Toml,
                strategy: Strategy::ManagedBlock,
                blocks: &[Block {
                    id: "b",
                    body: "b = 2\n",
                }],
                trust_files: &[],
                trust_keys: &[],
            },
        ];
        let entries = [AdapterEntry {
            id: "two",
            support: Support::Supported,
            version: 1,
            compatible: 1..=1,
            scopes: &[Scope::User],
            probes: &[],
            targets: TARGETS,
            hook_events: &[],
            capabilities: &[],
        }];
        let root = RepoRoot {
            path: PathBuf::from("/nonexistent/repo"),
            kind: RootKind::Directory,
            root_unsure: None,
        };
        let home = Ok(PathBuf::from("/nonexistent/home"));
        let file = |rel: &'static str, read| HostFile {
            scope: Scope::User,
            rel,
            path: Path::new("/nonexistent/home").join(rel),
            format: Format::Toml,
            read,
        };
        let unread = Unread {
            why: "is a link".to_owned(),
            remedy: look("a.toml"),
            does: Does::Look,
        };
        let files = [file("a.toml", Err(unread)), file("b.toml", Ok(None))];
        let row = FileRow {
            adapter: "two".to_owned(),
            adapter_version: 1,
            block: "b".to_owned(),
            path: "/nonexistent/home/b.toml".to_owned(),
            mode: 0o600,
            pre_digest: None,
            post_digest: None,
            prev_region: None,
            new_region: None,
            created: true,
            temp: None,
        };
        let journals = [
            (Scope::Project, Journal::default()),
            (
                Scope::User,
                Journal {
                    net: Net {
                        installed: vec![row],
                        ..Net::default()
                    },
                    ..Journal::default()
                },
            ),
        ];
        let mut adapters = Adapters::new(&entries, &files, &root, &home, false);
        for file in &files {
            adapters.inspect(file, &journals[1].1);
        }
        let (items, _) = adapters.items(&journals, None, &mut Vec::new());
        assert_eq!(items.len(), 2, "{items:?}");
        for item in items {
            assert_eq!(item.remedy, Some(look("a.toml")), "{item:?}");
        }
    }
}
