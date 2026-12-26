//! `blindhunk install update|rollback|repair|uninstall`: each one journaled transaction over the
//! rows of one scope root (DEC-055).
//!
//! Every write is gated on the region that the net state records, so what the user edited stays.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use blindhunk_repo::identity::file_digest;
use blindhunk_repo::store::StoreError;
use blindhunk_repo::store::readonly::ReadOnlyStore;
use blindhunk_repo::store::setup::{FileRow, Txn, TxnKind, TxnState};
use blindhunk_repo::walk;

use super::block::{self, Located, shown};
use super::config::{Effective, requested_capabilities, switched_off};
use super::guard::{
    Guarded, ScopeRoot, guard_unpublished, io_failed, refuse_too_large, refuse_unwritable,
    scope_guard,
};
use super::install::{
    Action, Files, Host, Plan, Planned, Report, Session, announce, before_plan, conclude,
    configured, guard_store, in_file, journal_of, kept, run_flags, select, settled, with_flags,
    would_write,
};
use super::journal::{
    BlockChange, Change, Net, is_block, refuse_if_pending, remove_empty_dir, replay, root_of,
    same_block, store_error,
};
use super::parse::check_would_be;
use super::paths;
use super::registry::{self, AdapterEntry, Block, Format, Scope, Strategy, Support, Target};
use crate::Format as OutputFormat;
use crate::cli::{CliError, ErrorCode, InstallAction, InstallArgs};
use crate::render::{cell, shell_word};

mod repair;
pub(super) use repair::repair_files;
use repair::{Applied, stuck};

/// One transaction of the journal with its rows.
struct Entry {
    txn: Txn,
    rows: Vec<FileRow>,
}

/// The journal of the scope.
struct Journal {
    entries: Vec<Entry>,
    net: Net,
    /// For a project that is the home: what the other scope records as installed there.
    other: Vec<FileRow>,
}

/// Whether the region that the journal records is the one in the file.
pub(super) enum Gate<'e> {
    /// The expected region that the file holds, and where its block ends.
    Ours { region: &'e [u8], end: usize },
    /// Neither marker line is left.
    Gone,
    /// Why the block is the user's now; printable.
    Edited(String),
}

const DIFFERS: &str = "the file differs from the one that the journal records";

/// How a note names the block or separate file of `row`.
fn named(row: &FileRow) -> String {
    match row.block.as_str() {
        "" => "the file".to_owned(),
        block => format!("block `{}`", shown(&format!("{}:{block}", row.adapter))),
    }
}

/// Looks for the block `adapter:block` in `bytes` as one of the `expected` regions.
pub(super) fn region_gate<'e>(
    bytes: &[u8],
    format: Format,
    adapter: &str,
    block: &str,
    expected: &[&'e [u8]],
) -> Gate<'e> {
    match block::locate(bytes, format, adapter, block) {
        Located::Absent => Gate::Gone,
        Located::Unverified(why) => Gate::Edited(why),
        Located::Present(found) => {
            let end = found.lines.end;
            match expected.iter().find(|region| found.ends(bytes, region)) {
                Some(&region) => Gate::Ours { region, end },
                None => Gate::Edited(format!(
                    "block `{}` differs from the one the journal records",
                    shown(&format!("{adapter}:{block}"))
                )),
            }
        }
    }
}

fn mine(row: &FileRow, root: &Path) -> bool {
    root_of(row) == Some(root)
}

/// The one marker region of a recorded region: its version and body, and its lines.
fn recorded_block(region: &[u8], format: Format) -> Option<block::Region> {
    block::markers(region, format).ok()?.pop()
}

/// The block lines of a region, without its separator.
fn block_lines(region: &[u8], format: Format) -> &[u8] {
    recorded_block(region, format).map_or(region, |found| &region[found.lines])
}

fn other_of(scope: Scope) -> Scope {
    match scope {
        Scope::Project => Scope::User,
        Scope::User => Scope::Project,
    }
}

/// The rows of `installed` of the other scope below the root of this one, when both scopes name
/// the same files: when one of them is the project that is the home.
fn other_scope(action: InstallAction, session: &Session) -> Result<Vec<FileRow>, CliError> {
    let base = &session.base.path;
    // The other scope, the root ID of the project, the root of this run in it, and the directory
    // that its `repair` needs when this one opens another journal.
    let (other, id, from, go) = match session.scope {
        Scope::Project => {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let home = home.and_then(|home| home.canonicalize().ok());
            if home.as_ref() != Some(base) {
                return Ok(Vec::new());
            }
            (Scope::User, session.id.clone(), base.as_path(), None)
        }
        // The home is a project or not wherever the command runs (DEC-055).
        Scope::User => {
            let untold = |mut error: CliError| {
                error.message = format!(
                    "whether the project that is `{}` records these files too cannot be told: {}",
                    cell(&base.display().to_string()),
                    error.message
                );
                error
            };
            let failed = |e| untold(paths::git_failed(&e));
            let home = paths::repo_root(base).map_err(failed)?;
            paths::refuse_unsure_root(&home).map_err(untold)?;
            if home.path != *base {
                return Ok(Vec::new());
            }
            let id = paths::root_id(&home).map_err(failed)?;
            let go = (id != session.id).then_some(base.as_path());
            (Scope::Project, id, session.root.path.as_path(), go)
        }
    };
    // What cannot be read must not pass for a journal that records nothing.
    guard_store(&session.data, &id, Scope::User)?;
    // The lock of this command does not cover the other journal.
    let installed = settled(|| {
        let store = ReadOnlyStore::open(&session.data).map_err(store_error)?;
        let Some(view) = store.setup(journal_of(other, &id)) else {
            return Ok(Vec::new());
        };
        let transactions = view.transactions().map_err(store_error)?;
        // `repair` of each scope has to work while the other one is pending too.
        if action != InstallAction::Repair {
            refuse_if_pending(&transactions, |txn| view.files(txn), other, from, false, go)?;
        }
        let net = replay(&transactions, |txn| view.files(txn)).map_err(store_error)?;
        Ok(net.installed)
    })
    .map_err(|error| match go {
        Some(home) => from_home(error, home),
        None => error,
    })?;
    Ok(installed
        .into_iter()
        .filter(|row| mine(row, base))
        .collect())
}

/// A `repair` that this run would open another journal for is named with its directory, `home`
/// (DEC-055 (4)).
fn from_home(mut error: CliError, home: &Path) -> CliError {
    const PLAIN: &str = "`blindhunk install repair --yes`";
    if error.code == ErrorCode::StoreError && error.message.contains(PLAIN) {
        let dir = cell(&shell_word(&home.display().to_string()));
        let there = format!("`(cd {dir} && blindhunk install repair --yes)`");
        error.message = error.message.replace(PLAIN, &there);
        // `json!` of the path itself panics when it is not UTF-8.
        error.details = Some(Box::new(
            serde_json::json!({"root": home.display().to_string()}),
        ));
        error.remedy = Some(
            "close other blindhunk processes, then run `(cd {root} && blindhunk install repair --yes)`, then rerun {run}",
        );
    }
    error
}

fn read_journal(
    action: InstallAction,
    session: &Session,
    transactions: Result<Vec<Txn>, StoreError>,
    files: &Files<'_>,
) -> Result<Journal, CliError> {
    let transactions = transactions.map_err(store_error)?;
    let mut entries = Vec::with_capacity(transactions.len());
    for txn in &transactions {
        entries.push(Entry {
            rows: files(&txn.id).map_err(store_error)?,
            txn: txn.clone(),
        });
    }
    let rows = |id: &str| {
        let found = entries.iter().find(|e| e.txn.id == id);
        Ok(found.map_or_else(Vec::new, |e| e.rows.clone()))
    };
    if action != InstallAction::Repair {
        let locked = session.locked.is_some();
        let base = &session.base.path;
        refuse_if_pending(&transactions, rows, session.scope, base, locked, None)?;
    }
    let net = replay(&transactions, rows).map_err(store_error)?;
    let other = other_scope(action, session)?;
    Ok(Journal {
        entries,
        net,
        other,
    })
}

/// One target of the plan: what was read once, and what becomes of it.
struct File {
    at: Guarded,
    /// The digest of what was read; `None` when the file is not there.
    before: Option<String>,
    /// What the file is to hold; `None` while there is none.
    bytes: Option<Vec<u8>>,
    blocks: Vec<BlockChange>,
    /// Why the file is the user's now and stays as it is.
    kept: Option<String>,
    /// Kept, although `update` would take it over.
    updatable: bool,
    /// Kept, and only the newer blindhunk that recorded it takes it over.
    upgrade: bool,
    /// Rows that take over what the file holds, without a write.
    records: Vec<FileRow>,
    notes: Vec<String>,
    separate: bool,
}

impl File {
    fn working(&self) -> &[u8] {
        self.bytes.as_deref().unwrap_or_default()
    }

    fn change(&mut self, adapter: &'static str, version: u32, block: &str, bytes: Vec<u8>) {
        self.blocks.push(BlockChange {
            adapter,
            adapter_version: version,
            block: block.to_owned(),
            prev_region: None,
            new_region: None,
            cut: None,
        });
        self.bytes = Some(bytes);
    }

    /// The regions of the change that was just recorded.
    fn regions(&mut self, prev: Option<Vec<u8>>, new: Option<Vec<u8>>) {
        if let Some(change) = self.blocks.last_mut() {
            change.prev_region = prev;
            change.new_region = new;
        }
    }
}

struct Plans<'a> {
    session: &'a Session,
    command: InstallAction,
    all: &'a [AdapterEntry],
    journal: &'a Journal,
    /// The hosts of `--host`.
    named: Option<&'a [&'a AdapterEntry]>,
    /// The flags of this run, as a hint repeats them.
    flags: String,
    actions: Vec<Planned>,
    /// What `repair` says of the pending files alone.
    reverts: Vec<Planned>,
    changes: Vec<Change>,
    /// Rows of the transaction that change no file.
    records: Vec<FileRow>,
    /// The files that a preview of `repair` cannot open yet.
    unpublished: HashSet<String>,
    notes: Vec<String>,
    /// The files that `repair` cannot look at or write, with why.
    stuck: Vec<CliError>,
    /// Whether a change writes a block that a host asks to trust.
    trusts: bool,
    /// The hosts of which `rollback` kept a file.
    held: Vec<&'a str>,
    /// What a hint asks which hosts are switched off; `None` while it is not read.
    effective: Option<&'a Effective>,
}

impl<'a> Plans<'a> {
    fn new(
        session: &'a Session,
        command: InstallAction,
        all: &'a [AdapterEntry],
        journal: &'a Journal,
        named: Option<&'a [&'a AdapterEntry]>,
    ) -> Self {
        let given = named.into_iter().flatten().map(|e| e.id);
        Self {
            session,
            command,
            all,
            journal,
            named,
            flags: run_flags(given, session.scope),
            actions: Vec::new(),
            reverts: Vec::new(),
            changes: Vec::new(),
            records: Vec::new(),
            unpublished: HashSet::new(),
            notes: Vec::new(),
            stuck: Vec::new(),
            trusts: false,
            held: Vec::new(),
            effective: None,
        }
    }

    /// The version of `entry` that a newer blindhunk recorded here, which `update` leaves.
    fn newer(&self, entry: &AdapterEntry) -> Option<u32> {
        let rows = self.installed(self.base()).into_iter();
        rows.filter(|r| r.adapter == entry.id)
            .map(|r| r.adapter_version)
            .max()
            .filter(|&version| version > entry.version)
    }

    fn selected(&self, adapter: &str) -> bool {
        self.named
            .is_none_or(|named| named.iter().any(|e| e.id == adapter))
    }

    fn entry(&self, adapter: &str) -> Option<&'a AdapterEntry> {
        let all = self.all.iter();
        all.filter(|e| e.support == Support::Supported)
            .find(|e| e.id == adapter)
    }

    fn base(&self) -> &'a Path {
        &self.session.base.path
    }

    /// The installed rows below `root` of the selected hosts, the newest of a file last.
    fn installed(&self, root: &Path) -> Vec<&'a FileRow> {
        let rows = self.journal.net.installed.iter();
        rows.filter(|row| mine(row, root) && self.selected(&row.adapter))
            .collect()
    }

    /// Names what this build cannot act on.
    fn unknown_rows(&mut self) {
        for row in &self.journal.net.installed {
            if root_of(row).is_none() && Path::new(&row.path).starts_with(self.base()) {
                let note = format!(
                    "`{}` is recorded for {}, an adapter that this build does not have: it is left as it is; upgrade blindhunk",
                    cell(&row.path),
                    shown(&row.adapter)
                );
                if !self.notes.contains(&note) {
                    self.notes.push(note);
                }
            }
        }
    }

    fn other(&self, row: &FileRow) -> Option<&'a FileRow> {
        self.journal.other.iter().find(|r| same_block(r, row))
    }

    /// `hosts` without the ones that the configuration switches off; when that leaves none, why
    /// `install` with `flags` writes nothing and what to set.
    fn switched_on<'h>(
        &self,
        hosts: &[&'h AdapterEntry],
        flags: &str,
    ) -> Result<Vec<&'h AdapterEntry>, String> {
        let mut on = Vec::new();
        let (mut causes, mut cures) = (Vec::new(), Vec::new());
        for &host in hosts {
            let off = self
                .effective
                .and_then(|e| switched_off(e, host.capabilities));
            match off {
                None => on.push(host),
                Some((cause, cure)) if !causes.contains(&cause) => {
                    causes.push(cause);
                    cures.push(cure);
                }
                Some(_) => {}
            }
        }
        if !on.is_empty() || causes.is_empty() {
            return Ok(on);
        }
        Err(format!(
            "{}, so `blindhunk install{flags}` writes nothing; {} to turn it on",
            causes.join(" and "),
            cures.join(" or ")
        ))
    }

    /// Ends a promise that `install` writes; unread, the configuration may switch a host off.
    fn unless_off(&self) -> &'static str {
        match self.effective {
            Some(_) => "",
            None => " unless the configuration switches it off",
        }
    }

    /// What names the way to install, with what nothing is installed without.
    fn install_hint(&self) -> String {
        if self.named.is_none() && select(self.all, &[], self.session.scope).is_err() {
            let project = select(self.all, &[], Scope::Project).unwrap_or_default();
            let way = self.switched_on(&project, "").err().unwrap_or_else(|| {
                let unless = self.unless_off();
                format!("`blindhunk install` installs it into a repository{unless}")
            });
            return format!("no host installs at --scope user here; {way}");
        }
        let default = select(self.all, &[], self.session.scope).unwrap_or_default();
        self.install_way(self.named.unwrap_or(&default), &self.flags)
    }

    /// What names the way to install `hosts` with `flags`: `install` writes nothing where their
    /// blocks are there already.
    fn install_way(&self, hosts: &[&AdapterEntry], flags: &str) -> String {
        let on = self.switched_on(hosts, flags);
        let writable = on.as_deref().unwrap_or_default();
        if would_write(&self.session.base, writable, self.session.scope) {
            let unless = self.unless_off();
            return format!("`blindhunk install{flags}` installs it{unless}");
        }
        let recorded = hosts.iter().map(|e| e.id);
        let theirs: Vec<&str> = recorded
            .filter(|&id| self.journal.other.iter().any(|r| r.adapter == id))
            .collect();
        if !theirs.is_empty() {
            let other = other_of(self.session.scope);
            let mut command = format!("blindhunk install uninstall{}", run_flags(theirs, other));
            // The project that records them is HOME, wherever this run is.
            let base = &self.session.base.path;
            if other == Scope::Project && self.session.root.path != *base {
                let home = cell(&shell_word(&base.display().to_string()));
                command = format!("(cd {home} && {command})");
            }
            return format!(
                "the {} scope records its files: `{command}` removes there what you did not edit",
                other.as_str()
            );
        }
        on.err().unwrap_or_else(|| {
            let unless = self.unless_off();
            format!(
                "its files hold it already, with no journal row: remove its blocks and files by hand, then `blindhunk install{flags}` records what it writes{unless}"
            )
        })
    }

    /// Says for each named host that has nothing here that it is not installed.
    fn not_installed(&mut self, rows: &[&FileRow]) {
        for &entry in self.named.unwrap_or_default() {
            if !rows.iter().any(|r| r.adapter == entry.id) {
                let flags = run_flags([entry.id], self.session.scope);
                let way = self.install_way(&[entry], &flags);
                self.notes
                    .push(format!("{} is not installed here; {way}", entry.id));
            }
        }
        if self.named.is_none() && rows.is_empty() {
            self.notes.push(format!(
                "nothing is installed here; {}",
                self.install_hint()
            ));
        }
    }

    fn open(
        &self,
        root: &Rc<ScopeRoot>,
        path: &str,
        planned: Option<&Option<Vec<u8>>>,
    ) -> Result<File, CliError> {
        let rel = Path::new(path).strip_prefix(&root.path).ok();
        let rel = rel
            .and_then(Path::to_str)
            .ok_or_else(|| io_failed("name", Path::new(path), &ErrorKind::InvalidData.into()))?;
        // A preview reads a file that an interrupted publish left with two names, too.
        let at = if self.unpublished.contains(path) {
            guard_unpublished(root, rel)?
        } else {
            scope_guard(root, rel)?
        };
        let (bytes, before) = match (planned, at.found) {
            (Some(planned), _) => (planned.clone(), planned.as_deref().map(file_digest)),
            (None, Some(_)) => {
                let (bytes, digest) = walk::read_bytes(&at.root.path, &at.real()?)
                    .map_err(|e| io_failed("read", &at.path, &e))?;
                (Some(bytes), Some(digest))
            }
            (None, None) => (None, None),
        };
        Ok(File {
            at,
            before,
            bytes,
            blocks: Vec::new(),
            kept: None,
            updatable: false,
            upgrade: false,
            records: Vec::new(),
            notes: Vec::new(),
            separate: false,
        })
    }

    /// The entry of `adapter` and the format of its target that `file` is.
    fn target_of(&self, adapter: &str, file: &File) -> Option<(&'a AdapterEntry, Format)> {
        let entry = self.entry(adapter)?;
        Some((entry, entry.target_at(&file.at.path)?.format))
    }

    /// The regions that a file may hold for `row` without being the user's: the recorded one, the
    /// other scope's, and with `older` the ones that an earlier version of blindhunk wrote.
    fn expected(&self, row: &'a FileRow, format: Format, older: bool) -> Vec<&'a [u8]> {
        let mut expected: Vec<&[u8]> = row.new_region.as_deref().into_iter().collect();
        expected.extend(self.other(row).and_then(|r| r.new_region.as_deref()));
        if older && let Some(entry) = self.entry(&row.adapter) {
            let written = self.journal.net.committed.iter();
            for old in written.filter(|r| r.adapter_version < entry.version && same_block(r, row)) {
                if let Some(region) = old.new_region.as_deref() {
                    expected.push(region);
                    // The separator in the file may be another one than the one of then.
                    let lines = recorded_block(region, format).map(|found| found.lines);
                    expected.extend(lines.map(|lines| &region[lines]));
                }
            }
        }
        expected
    }

    /// The content digests that a separate file of `row` may have, as [`Self::expected`].
    fn ours(&self, row: &FileRow, digest: &str, older: bool) -> bool {
        let of = |r: &FileRow| r.post_digest.as_deref() == Some(digest);
        of(row)
            || self.other(row).is_some_and(of)
            || older
                && self.entry(&row.adapter).is_some_and(|entry| {
                    let mut written = self.journal.net.committed.iter();
                    written
                        .any(|r| r.adapter_version < entry.version && same_block(r, row) && of(r))
                })
    }

    /// The block lines, or for a separate file the content, that this build writes for `row`.
    fn written(&self, row: &FileRow, file: &File) -> Option<Vec<u8>> {
        let entry = self.entry(&row.adapter)?;
        let target = entry.target_at(&file.at.path)?;
        if target.strategy == Strategy::SeparateFile {
            let content: String = target.blocks.iter().map(|b| b.body).collect();
            return Some(content.into_bytes());
        }
        let body = target.blocks.iter().find(|b| b.id == row.block)?;
        let (version, eol) = (entry.version, block::eol(file.working()));
        let lines = block::render(target.format, entry.id, body.id, version, body.body, eol);
        Some(lines)
    }

    /// Takes over `region`, which the file holds, as what the journal records for `row`.
    fn adopt(file: &mut File, row: &FileRow, version: u32, region: Vec<u8>) {
        file.notes.push(format!(
            "{} holds this already; only the journal is brought up to it",
            named(row)
        ));
        file.records.push(FileRow {
            adapter_version: version,
            mode: file.at.found.map_or(row.mode, |found| found.mode),
            prev_region: row.new_region.clone(),
            new_region: Some(region),
            pre_digest: file.before.clone(),
            post_digest: file.before.clone(),
            created: false,
            temp: None,
            ..row.clone()
        });
    }

    /// What becomes of the block or separate file of `row` that the gate refuses for `why`.
    fn refused(&self, file: &mut File, row: &'a FileRow, why: String) {
        let written = self.written(row, file);
        let format = self.target_of(&row.adapter, file).map(|(_, format)| format);
        let digest = file_digest(file.working());
        // Whether the file holds what this build writes, and whether `update` would take it over.
        let (current, older) = match (&written, format) {
            (Some(written), _) if row.block.is_empty() => (
                file.working() == written.as_slice(),
                self.ours(row, &digest, true),
            ),
            (Some(written), Some(format)) => {
                let entry = &row.adapter;
                let gate = |expected: &[&[u8]]| {
                    let found = region_gate(file.working(), format, entry, &row.block, expected);
                    matches!(found, Gate::Ours { .. })
                };
                (gate(&[written]), gate(&self.expected(row, format, true)))
            }
            _ => (false, false),
        };
        if self.command == InstallAction::Repair && current {
            return;
        }
        if self.command == InstallAction::Uninstall && (current || older) {
            // `update` leaves a host that a newer blindhunk recorded.
            let entry = self.entry(&row.adapter);
            let note = match entry.and_then(|entry| self.newer(entry)) {
                Some(version) => {
                    file.upgrade = true;
                    format!(
                        "{} is recorded as version {version}, written by a newer blindhunk; upgrade blindhunk",
                        shown(&row.adapter)
                    )
                }
                None if self.update_takes(&file.at.path) => {
                    file.updatable = true;
                    format!("`blindhunk install update{}` takes it over", self.flags)
                }
                None => String::new(),
            };
            // Every block of the file that the gate refuses says the same.
            if !note.is_empty() && !file.notes.contains(&note) {
                file.notes.push(note);
            }
        }
        file.kept = Some(why);
    }

    /// Whether `update` would take the whole of `path` over: another block of it may be edited.
    fn update_takes(&self, path: &Path) -> bool {
        let mut probe = Plans::new(
            self.session,
            InstallAction::Update,
            self.all,
            self.journal,
            self.named,
        );
        let path = cell(&path.display().to_string());
        probe.update().is_ok()
            && !probe
                .actions
                .iter()
                .any(|a| a.path == path && a.user_modified)
    }

    /// Drops the record of `row` and leaves the file: the other scope records it too.
    fn release(&mut self, file: &mut File, row: &FileRow) {
        let other = other_of(self.session.scope);
        file.notes.push(format!(
            "the {} scope records {} here too, so it stays for `--scope {}`",
            other.as_str(),
            shown(&row.adapter),
            other.as_str()
        ));
        self.records.push(FileRow {
            prev_region: row.new_region.clone(),
            new_region: None,
            pre_digest: None,
            post_digest: None,
            created: false,
            temp: None,
            ..row.clone()
        });
    }

    fn gone(&self, file: &mut File, row: &FileRow) {
        file.notes.push(format!(
            "{} is not there; `blindhunk install repair{}` creates it again",
            named(row),
            self.flags
        ));
    }

    /// Takes the block or the separate file of `row` out of `file`.
    fn remove(&mut self, file: &mut File, row: &'a FileRow) {
        if self.other(row).is_some() {
            return self.release(file, row);
        }
        let Some((entry, format)) = self.target_of(&row.adapter, file) else {
            return;
        };
        if row.block.is_empty() {
            file.separate = true;
            let Some(bytes) = file.bytes.clone() else {
                return self.gone(file, row);
            };
            if !self.ours(row, &file_digest(&bytes), false) {
                return self.refused(file, row, DIFFERS.into());
            }
            file.change(entry.id, row.adapter_version, "", Vec::new());
            file.regions(Some(bytes), None);
            return;
        }
        let expected = self.expected(row, format, false);
        match region_gate(file.working(), format, entry.id, &row.block, &expected) {
            Gate::Gone => self.gone(file, row),
            Gate::Edited(why) => self.refused(file, row, why),
            Gate::Ours { region, end } => match block::remove(file.working(), format, region) {
                Ok(bytes) => {
                    let at = end - region.len();
                    let stayed = bytes.len() + region.len() - file.working().len();
                    file.change(entry.id, row.adapter_version, &row.block, bytes);
                    file.regions(Some(region.to_vec()), None);
                    if let Some(change) = file.blocks.last_mut() {
                        change.cut = Some((at, stayed));
                    }
                }
                Err(why) => file.kept = Some(why),
            },
        }
    }

    /// Puts `lines`, the region of another version, in place of the recorded block of `row`.
    fn swap(&self, file: &mut File, row: &'a FileRow, lines: &[u8], version: u32, older: bool) {
        let Some((entry, format)) = self.target_of(&row.adapter, file) else {
            return;
        };
        let target = block_lines(lines, format);
        let recorded = row.new_region.as_deref().unwrap_or_default();
        let separator = recorded_block(recorded, format).map_or(0, |found| found.lines.start);
        let separated = [&recorded[..separator], target].concat();
        // A file that holds what is to be written is no edit.
        let mut expected: Vec<&[u8]> = self.expected(row, format, older);
        expected.extend([separated.as_slice(), target]);
        match region_gate(file.working(), format, entry.id, &row.block, &expected) {
            Gate::Gone => self.gone(file, row),
            Gate::Edited(why) => self.refused(file, row, why),
            Gate::Ours { region, .. } => {
                match block::replace(file.working(), format, region, lines) {
                    Ok(edited) if edited.bytes == file.working() => {
                        // Also a region that lost only a line beside its block.
                        if recorded != region {
                            Self::adopt(file, row, version, region.to_vec());
                        }
                    }
                    Ok(edited) => {
                        let prev = region.to_vec();
                        file.change(entry.id, version, &row.block, edited.bytes);
                        file.regions(Some(prev), Some(edited.region));
                    }
                    Err(why) => file.kept = Some(why),
                }
            }
        }
    }

    /// Adds a block that the file does not hold.
    fn add(
        &self,
        file: &mut File,
        entry: &'a AdapterEntry,
        format: Format,
        block: &str,
        version: u32,
        body: &str,
    ) {
        match block::insert(file.working(), format, entry.id, block, version, body) {
            Ok(edited) => {
                file.change(entry.id, version, block, edited.bytes);
                file.regions(None, Some(edited.region));
            }
            Err(why) => file.kept = Some(why),
        }
    }

    /// Writes `content` as the whole of a separate file.
    fn write_whole(file: &mut File, adapter: &'static str, version: u32, content: Vec<u8>) {
        let prev = file.bytes.clone();
        file.change(adapter, version, "", content.clone());
        file.regions(prev, Some(content));
    }

    /// Records what becomes of `file`. A file is deleted only when an install created it, it is
    /// as the journal left it and nothing but the removed regions was in it (DEC-055).
    fn finish(&mut self, mut file: File) -> Result<(), CliError> {
        let path = cell(&file.at.path.display().to_string());
        if let Some(why) = file.kept {
            file.notes.insert(0, why);
            self.actions.push(Planned {
                path,
                action: Action::None,
                intended_digest: file.before.clone(),
                current_digest: file.before,
                user_modified: true,
                separate: file.separate,
                updatable: file.updatable,
                upgrade: file.upgrade,
                unread: false,
                note: Some(file.notes.join("; ")),
            });
            return Ok(());
        }
        let net = &self.journal.net;
        let name = file.at.path.to_str().unwrap_or_default();
        let removes = file.blocks.iter().any(|b| b.new_region.is_none());
        let newest = net.committed.iter().rev();
        let newest = newest
            .filter(|r| r.path == name && (r.temp.is_some() || r.post_digest.is_some()))
            .map(|r| r.post_digest.as_ref())
            .next()
            .flatten();
        let delete = removes
            && file.working().is_empty()
            && net.created.contains(name)
            && newest == file.before.as_ref()
            && !self.journal.other.iter().any(|r| r.path == name);
        if removes && file.separate && !delete {
            file.kept = Some("install did not create the file as it is now".into());
            return self.finish(file);
        }
        let block = file.blocks.first().filter(|_| !delete && !file.separate);
        let target = block.and_then(|b| self.entry(b.adapter));
        let target = target.and_then(|e| e.target_at(&file.at.path));
        if let Some(target) = target
            && let Err(error) = check_would_be(file.working(), target.format)
        {
            if self.command != InstallAction::Repair {
                return Err(in_file(&file.at.path, error));
            }
            // What the user wrote meanwhile keeps `repair` from this file, not from the others.
            file.kept = Some(error.message);
            return self.finish(file);
        }
        let mut action = Action::None;
        let mut intended = file.before.clone();
        if !file.blocks.is_empty() {
            let bytes = file.bytes.filter(|_| !delete);
            refuse_too_large(&file.at.path, bytes.as_deref())?;
            refuse_unwritable(&file.at)?;
            intended = bytes.as_deref().map(file_digest);
            let has = |prev: bool, new: bool| {
                file.blocks
                    .iter()
                    .any(|b| b.prev_region.is_some() == prev && b.new_region.is_some() == new)
            };
            action = match (&bytes, &file.before) {
                (None, _) => Action::Delete,
                _ if file.separate => Action::SeparateFile,
                (_, None) => Action::Create,
                _ if has(true, false) => Action::RemoveBlock,
                _ if has(true, true) => Action::ReplaceBlock,
                _ => Action::InsertBlock,
            };
            self.trusts |= file.blocks.iter().any(|b| {
                b.new_region.is_some()
                    && self.entry(b.adapter).is_some_and(|e| {
                        e.targets
                            .iter()
                            .any(|t| file.at.path.ends_with(t.path) && t.needs_trust())
                    })
            });
            let (mode, dir_mode) = self.session.scope.modes();
            // A file that was deleted comes back with the mode it had.
            let recorded = net.committed.iter().rev().find(|r| r.path == name);
            self.changes.push(Change {
                before: file.before.clone(),
                bytes,
                mode: file
                    .at
                    .found
                    .map_or_else(|| recorded.map_or(mode, |r| r.mode), |f| f.mode),
                gid: file.at.found.map(|f| f.gid),
                dir_mode,
                blocks: file.blocks,
                at: file.at,
            });
        }
        self.records.append(&mut file.records);
        self.actions.push(Planned {
            path,
            action,
            current_digest: file.before,
            intended_digest: intended,
            user_modified: false,
            separate: file.separate,
            updatable: false,
            upgrade: false,
            unread: false,
            note: (!file.notes.is_empty()).then(|| file.notes.join("; ")),
        });
        Ok(())
    }

    fn uninstall(&mut self) -> Result<(), CliError> {
        let rows = self.installed(self.base());
        self.not_installed(&rows);
        for path in paths(&rows) {
            let mut file = self.open(&self.session.base, path, None)?;
            for row in rows.iter().rev().filter(|r| r.path == path) {
                self.remove(&mut file, row);
                if file.kept.is_some() {
                    break;
                }
            }
            self.finish(file)?;
        }
        Ok(())
    }

    fn update(&mut self) -> Result<(), CliError> {
        let rows = self.installed(self.base());
        self.not_installed(&rows);
        let mut hosts: Vec<&AdapterEntry> = Vec::new();
        for row in &rows {
            if hosts.iter().any(|e| e.id == row.adapter) {
                continue;
            }
            let Some(entry) = self.entry(&row.adapter) else {
                continue;
            };
            match self.newer(entry) {
                // Once, however many blocks the host has.
                Some(version) => {
                    let said = format!(
                        "{} is version {version} here, written by a newer blindhunk; upgrade blindhunk",
                        entry.id
                    );
                    if !self.notes.contains(&said) {
                        self.notes.push(said);
                    }
                }
                None => hosts.push(entry),
            }
        }
        // Each file once: where the hosts write now, then where they wrote.
        let base = self.base();
        let mut files: Vec<PathBuf> = Vec::new();
        for entry in &hosts {
            let now = entry.targets.iter().map(|t| base.join(t.path));
            let was = rows.iter().filter(|r| r.adapter == entry.id);
            for path in now.chain(was.map(|r| PathBuf::from(&r.path))) {
                if !files.contains(&path) {
                    files.push(path);
                }
            }
        }
        for path in files {
            let name = path.to_str().unwrap_or_default();
            let mut file = self.open(&self.session.base, name, None)?;
            for entry in &hosts {
                let own: Vec<&FileRow> = rows
                    .iter()
                    .copied()
                    .filter(|r| r.adapter == entry.id && r.path == name)
                    .collect();
                let target = entry.target_at(&path);
                match target {
                    Some(t) if t.strategy == Strategy::SeparateFile => {
                        self.update_whole(&mut file, entry, t, own.first().copied());
                    }
                    Some(t) => {
                        for row in own.iter().rev() {
                            if !t.blocks.iter().any(|b| b.id == row.block) {
                                self.remove(&mut file, row);
                            }
                        }
                        for body in t.blocks {
                            if file.kept.is_some() {
                                break;
                            }
                            let row = own.iter().copied().find(|r| r.block == body.id);
                            self.update_block(&mut file, entry, t, body, row);
                        }
                    }
                    None => {
                        for row in own.iter().rev() {
                            self.remove(&mut file, row);
                        }
                    }
                }
                if file.kept.is_some() {
                    break;
                }
            }
            self.finish(file)?;
        }
        Ok(())
    }

    fn update_block(
        &self,
        file: &mut File,
        entry: &'a AdapterEntry,
        target: &Target,
        body: &Block,
        row: Option<&'a FileRow>,
    ) {
        let (format, version) = (target.format, entry.version);
        if let Some(row) = row {
            let eol = block::eol(file.working());
            let lines = block::render(format, entry.id, body.id, version, body.body, eol);
            return self.swap(file, row, &lines, version, true);
        }
        let path = file.at.path.to_str().unwrap_or_default();
        let others = self.journal.other.iter();
        if others
            .filter(|r| r.adapter == entry.id && r.block == body.id)
            .any(|r| r.path == path)
        {
            return;
        }
        match block::locate(file.working(), format, entry.id, body.id) {
            Located::Absent => self.add(file, entry, format, body.id, version, body.body),
            found => {
                let bytes = file.working();
                let ours = matches!(&found, Located::Present(at)
                    if std::str::from_utf8(&bytes[at.body.clone()])
                        .is_ok_and(|held| held.lines().eq(body.body.lines())));
                if !ours {
                    let name = shown(&format!("{}:{}", entry.id, body.id));
                    file.notes.push(format!(
                        "block `{name}` has no journal row; remove it by hand, then run `blindhunk install update{}`",
                        self.flags
                    ));
                }
            }
        }
    }

    fn update_whole(
        &self,
        file: &mut File,
        entry: &'a AdapterEntry,
        target: &Target,
        row: Option<&'a FileRow>,
    ) {
        file.separate = true;
        let content: String = target.blocks.iter().map(|b| b.body).collect();
        let content = content.into_bytes();
        match (row, &file.bytes) {
            (Some(row), None) => self.gone(file, row),
            (None, None) => Self::write_whole(file, entry.id, entry.version, content),
            (Some(row), Some(bytes)) => {
                let digest = file_digest(bytes);
                if *bytes == content {
                    if row.post_digest.as_deref() != Some(&digest) {
                        Self::adopt(file, row, entry.version, content);
                    }
                } else if self.ours(row, &digest, true) {
                    Self::write_whole(file, entry.id, entry.version, content);
                } else {
                    file.kept = Some(DIFFERS.into());
                }
            }
            (None, Some(bytes)) => {
                if *bytes != content {
                    file.notes
                        .push("the file holds what install did not write".into());
                }
            }
        }
    }

    /// The newest committed transaction but a `repair` with a row below this root of `of`.
    fn latest(&self, of: &dyn Fn(&str) -> bool) -> Option<&'a Entry> {
        let base = self.base();
        let changed = |row: &FileRow| is_block(row) && mine(row, base) && of(&row.adapter);
        self.journal.entries.iter().rev().find(|e| {
            e.txn.state == TxnState::Committed
                && e.txn.kind != TxnKind::Repair
                && e.rows.iter().any(changed)
        })
    }

    /// Whether `rollback --host` of `host` would change a file.
    fn rolls_back(&self, host: &AdapterEntry) -> bool {
        let base = self.base();
        let latest = self.latest(&|adapter| adapter == host.id);
        // With no row that changed a file here there is nothing for the probe to revert.
        let changed = latest.is_some_and(|e| {
            matches!(e.txn.kind, TxnKind::Install | TxnKind::Update)
                && e.rows
                    .iter()
                    .any(|r| r.adapter == host.id && r.temp.is_some() && mine(r, base))
        });
        if !changed {
            return false;
        }
        let named = [host];
        let mut probe = Plans::new(
            self.session,
            InstallAction::Rollback,
            self.all,
            self.journal,
            Some(&named),
        );
        probe.rollback().is_ok() && !probe.changes.is_empty()
    }

    /// The hosts that `rollback --host` still rolls back.
    fn still_rolls_back(&self) -> Vec<&'a str> {
        let supported = self.all.iter().filter(|e| e.support == Support::Supported);
        supported
            .filter(|e| self.rolls_back(e))
            .map(|e| e.id)
            .collect()
    }

    /// The remedy where nothing can be rolled back, and what the message then adds: it names a
    /// command only when that one writes a file, which `rollback` can then revert.
    fn way_to_a_change(&self) -> (&'static str, Option<String>) {
        let default = select(self.all, &[], self.session.scope).unwrap_or_default();
        let hosts = self.named.unwrap_or(&default);
        let on = self.switched_on(hosts, "");
        let writable = on.as_deref().unwrap_or_default();
        if would_write(&self.session.base, writable, self.session.scope) {
            let remedy = match self.effective {
                Some(_) => {
                    "nothing to roll back: the latest change was a rollback or an uninstall; run `blindhunk install{flags}` first, then {run}"
                }
                None => {
                    "nothing to roll back: the latest change was a rollback or an uninstall; run `blindhunk install{flags}` first where the configuration leaves the host on, then {run}"
                }
            };
            return (remedy, None);
        }
        let mut probe = Plans::new(
            self.session,
            InstallAction::Update,
            self.all,
            self.journal,
            self.named,
        );
        if probe.update().is_ok() && !probe.changes.is_empty() {
            return (
                "nothing to roll back: the latest change was a rollback or an uninstall; run `blindhunk install update{flags}` first, then {run}",
                None,
            );
        }
        match on {
            Err(off) if would_write(&self.session.base, hosts, self.session.scope) => (
                "nothing to roll back: the latest change was a rollback or an uninstall; turn on what the message names, run `blindhunk install{flags}`, then {run}",
                Some(off),
            ),
            _ => (
                "nothing to roll back: the latest change was a rollback or an uninstall, and there is nothing to install or update here",
                None,
            ),
        }
    }

    /// The refusal of a `rollback` whose latest change is `latest`, with the hosts that `--host`
    /// still rolls back.
    fn rollback_unavailable(&self, latest: &Entry) -> CliError {
        let mut error = CliError::new(
            ErrorCode::RollbackUnavailable,
            format!(
                "the latest change here is transaction {}, {}",
                cell(&latest.txn.id),
                match latest.txn.kind {
                    TxnKind::Uninstall => "an uninstall",
                    _ => "a rollback",
                }
            ),
        );
        let others = self.still_rolls_back();
        if others.is_empty() {
            let (remedy, off) = self.way_to_a_change();
            error.remedy = Some(remedy);
            if let Some(off) = off {
                let _ = write!(error.message, "; {off}");
            }
        } else {
            error
                .message
                .push_str("; other hosts can still be rolled back");
            error.flags = Some(Box::new(run_flags(others, self.session.scope)));
            error.remedy = Some("rerun {run}");
        }
        error
    }

    /// Reverts the newest install or update of the selected hosts below this root, and gives
    /// its ID. Without `--host` every host with committed rows here is selected, also one that is
    /// not installed any more, so that a second `rollback` reverts nothing further (AC-022).
    fn rollback(&mut self) -> Result<Option<String>, CliError> {
        let base = self.base();
        let Some(latest) = self.latest(&|adapter| self.selected(adapter)) else {
            self.notes.push(format!(
                "nothing to roll back: nothing was installed here; {}",
                self.install_hint()
            ));
            return Ok(None);
        };
        if matches!(latest.txn.kind, TxnKind::Rollback | TxnKind::Uninstall) {
            return Err(self.rollback_unavailable(latest));
        }
        let id = cell(&latest.txn.id);
        let changed = latest.rows.iter().filter(|r| is_block(r) && mine(r, base));
        let (of, rest): (Vec<&FileRow>, Vec<&FileRow>) =
            changed.partition(|r| self.selected(&r.adapter));
        let rows: Vec<&FileRow> = of.iter().copied().filter(|r| r.temp.is_some()).collect();
        let mut others: Vec<String> = Vec::new();
        for row in rest {
            let other = shown(&row.adapter);
            if !others.contains(&other) {
                others.push(other);
            }
        }
        if !others.is_empty() {
            self.notes.push(format!(
                "transaction {id} also changed {}, which is left as it is",
                others.join(", ")
            ));
        }
        let mut adopted: Vec<String> = Vec::new();
        for row in of.iter().filter(|r| r.new_region.is_some()) {
            let host = shown(&row.adapter);
            if !rows.iter().any(|r| r.adapter == row.adapter) && !adopted.contains(&host) {
                adopted.push(host);
            }
        }
        if rows.is_empty() {
            let mut note = if of.is_empty() {
                format!("nothing to roll back: transaction {id} changed nothing of these hosts")
            } else {
                format!(
                    "nothing to roll back: transaction {id} changed no file of these hosts, it only updated the journal"
                )
            };
            let others = self.still_rolls_back();
            if !others.is_empty() {
                let flags = run_flags(others, self.session.scope);
                let _ = write!(
                    note,
                    "; `blindhunk install rollback{flags}` still rolls these back"
                );
            }
            self.notes.push(note);
        } else if !adopted.is_empty() {
            self.notes.push(format!(
                "transaction {id} only took over what {} holds, so nothing of it is reverted",
                adopted.join(", ")
            ));
        }
        for path in paths(&rows) {
            let mut file = self.open(&self.session.base, path, None)?;
            for row in rows.iter().rev().filter(|r| r.path == path) {
                self.revert_row(&mut file, row);
                if file.kept.is_some() {
                    break;
                }
            }
            self.finish(file)?;
            if self.actions.last().is_some_and(|a| a.user_modified) {
                let hosts = rows.iter().filter(|r| r.path == path);
                self.held.extend(hosts.map(|r| r.adapter.as_str()));
            }
        }
        Ok(Some(latest.txn.id.clone()))
    }

    /// Undoes `row` of the rolled back transaction, gated on what the net state records.
    fn revert_row(&mut self, file: &mut File, row: &'a FileRow) {
        let mut installed = self.journal.net.installed.iter();
        let now = installed.find(|r| same_block(r, row));
        let Some((entry, format)) = self.target_of(&row.adapter, file) else {
            return;
        };
        file.separate |= row.block.is_empty();
        // The version that wrote what comes back.
        let committed = &self.journal.net.committed;
        let written_by = |region: &Vec<u8>, otherwise: u32| {
            let mut written = committed.iter();
            written
                .find(|r| same_block(r, row) && r.new_region.as_ref() == Some(region))
                .map_or(otherwise, |r| r.adapter_version)
        };
        match (&row.prev_region, &row.new_region, now) {
            (None, Some(_), Some(now)) => self.remove(file, now),
            (Some(prev), Some(_), Some(now)) if row.block.is_empty() => {
                let Some(bytes) = &file.bytes else {
                    return self.gone(file, now);
                };
                let version = written_by(prev, now.adapter_version);
                if bytes == prev {
                    if now.new_region.as_ref() != Some(prev) {
                        Self::adopt(file, now, version, prev.clone());
                    }
                } else if !self.ours(now, &file_digest(bytes), false) {
                    self.refused(file, now, DIFFERS.into());
                } else {
                    Self::write_whole(file, entry.id, version, prev.clone());
                }
            }
            (Some(prev), Some(_), Some(now)) => {
                let version = recorded_block(prev, format)
                    .map_or(now.adapter_version, |found| found.marker.version);
                self.swap(file, now, prev, version, false);
            }
            // The update dropped it: it comes back, and what is there already is taken over.
            (Some(prev), None, None) if row.block.is_empty() => match &file.bytes {
                None => Self::write_whole(file, entry.id, row.adapter_version, prev.clone()),
                Some(bytes) if bytes == prev => {
                    let version = written_by(prev, row.adapter_version);
                    Self::adopt(file, row, version, prev.clone());
                }
                Some(_) => file.kept = Some("another file is there now".into()),
            },
            (Some(prev), None, None) => {
                // With its blank line first: `uninstall` then removes that one too.
                let lines = [prev.as_slice(), block_lines(prev, format)];
                match region_gate(file.working(), format, entry.id, &row.block, &lines) {
                    Gate::Gone => self.insert_recorded(file, entry, format, row, prev),
                    Gate::Edited(why) => file.kept = Some(why),
                    Gate::Ours { region, .. } => {
                        let version = written_by(prev, row.adapter_version);
                        Self::adopt(file, row, version, region.to_vec());
                    }
                }
            }
            _ => {}
        }
    }

    /// Inserts the block that the recorded `region` of `row` holds.
    fn insert_recorded(
        &self,
        file: &mut File,
        entry: &'a AdapterEntry,
        format: Format,
        row: &FileRow,
        region: &[u8],
    ) {
        let found = recorded_block(region, format).and_then(|found| {
            let body = std::str::from_utf8(&region[found.body]).ok()?;
            Some((found.marker.version, body))
        });
        match found {
            Some((version, body)) => self.add(file, entry, format, &row.block, version, body),
            None => file.kept = Some("the journal holds no readable region".into()),
        }
    }

    /// The version of `host` that a `rollback` writes back.
    fn restored(&self, host: &str) -> Option<u32> {
        if self.command != InstallAction::Rollback {
            return None;
        }
        let mut written = self.changes.iter().flat_map(|c| &c.blocks);
        let back = written.find(|b| b.adapter == host && b.new_region.is_some())?;
        Some(back.adapter_version)
    }

    /// Whether a target here holds a block that no journal row of either scope records.
    fn unrecorded(&self) -> bool {
        let base = &self.session.base;
        let scope = self.session.scope;
        let installed = self.journal.net.installed.iter().chain(&self.journal.other);
        let supported = self.all.iter();
        let here =
            supported.filter(|e| e.support == Support::Supported && e.scopes.contains(&scope));
        let mut targets = here.flat_map(|e| e.targets.iter().map(move |t| (e, t)));
        targets.any(|(entry, target)| {
            let path = base.path.join(target.path);
            let Some(path) = path.to_str() else {
                return false;
            };
            // What the guard refuses is not looked into.
            let Ok(file) = self.open(base, path, None) else {
                return false;
            };
            target.strategy == Strategy::ManagedBlock
                && target.blocks.iter().any(|block| {
                    let found = block::locate(file.working(), target.format, entry.id, block.id);
                    !matches!(found, Located::Absent)
                        && !installed
                            .clone()
                            .any(|r| r.path == path && r.adapter == entry.id && r.block == block.id)
                })
        })
    }

    fn hosts(&self, effective: Option<&Effective>) -> Vec<Host> {
        let installed = self.installed(self.base());
        let acted = |e: &&AdapterEntry| match self.named {
            Some(named) => named.iter().any(|n| n.id == e.id),
            None => installed.iter().any(|r| r.adapter == e.id),
        };
        let all = self.all.iter();
        all.filter(|e| e.support == Support::Supported && acted(e))
            .map(|e| Host {
                id: e.id,
                version: self.restored(e.id).unwrap_or(e.version),
                requested_capabilities: effective.map_or_else(Vec::new, |effective| {
                    requested_capabilities(effective, e.capabilities)
                }),
            })
            .collect()
    }
}

/// The files of `rows`, each once, in their order.
fn paths<'r>(rows: &[&'r FileRow]) -> Vec<&'r str> {
    let mut paths: Vec<&str> = Vec::new();
    for row in rows {
        if !paths.contains(&row.path.as_str()) {
            paths.push(&row.path);
        }
    }
    paths
}

/// Removes the directories that an install created and that the deleted files leave empty,
/// the deepest first.
/// Gives what to say of each directory that stays although it should go.
// shortcut: a kill between the commit and this leaves an empty directory; record the removal in
// the journal if that ever matters.
fn prune(base: &ScopeRoot, net: &Net, changes: &[Change]) -> Vec<String> {
    let deleted: Vec<&Path> = changes
        .iter()
        .filter(|c| c.bytes.is_none())
        .map(|c| c.at.path.as_path())
        .collect();
    let mut dirs: Vec<&PathBuf> = net
        .directories
        .iter()
        .filter(|dir| deleted.iter().any(|file| file.starts_with(dir)))
        .collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse((dir.components().count(), dir.as_path())));
    dirs.dedup();
    let gone = |dir: &PathBuf| {
        let error = remove_empty_dir(base, dir).err()?;
        let dir = cell(&dir.display().to_string());
        Some(format!(
            "the directory `{dir}` was not removed: {}",
            error.message
        ))
    };
    dirs.into_iter().filter_map(gone).collect()
}

pub fn execute(
    args: &InstallArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, CliError> {
    let Some(action) = args.action else {
        return super::install::execute(args, out, err);
    };
    run(args, action, out, err).map_err(|e| with_flags(args, e))
}

/// What the text says of each of `files` after the apply; empty without one.
fn as_applied<'p>(files: impl Iterator<Item = &'p Planned>) -> String {
    let mut text = String::new();
    for file in files {
        if text.is_empty() {
            text.push_str("as applied:\n");
        }
        let _ = writeln!(text, "  {} {}", file.action.as_str(), file.path);
    }
    text
}

fn trust(trusts: bool) -> &'static str {
    if trusts { "expected" } else { "none" }
}

/// The note of how many files a plan processes and keeps, when it keeps one.
fn count(actions: &[Planned]) -> Option<String> {
    let held = actions.iter().filter(|a| a.user_modified).count();
    let all = actions.len();
    (held > 0).then(|| format!("{all} file(s) processed, {held} of them kept unchanged"))
}

fn run(
    args: &InstallArgs,
    action: InstallAction,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, CliError> {
    let all = registry::entries();
    let (session, named, config, journal) = before_plan(
        args,
        |scope| {
            (!args.host.is_empty())
                .then(|| select(&all, &args.host, scope))
                .transpose()
        },
        // Only `update` adds anything, so only it reads the configuration (DEC-055).
        |session| {
            (action == InstallAction::Update)
                .then(|| configured(args.policy.as_deref(), session))
                .transpose()
        },
        |session, transactions, files| read_journal(action, session, transactions, files),
    )?;
    // The others read it for their hints alone, so there a failure to read it is none of theirs.
    let hinted = match config {
        Some(_) => None,
        None => configured(None, &session).ok(),
    };
    let mut plans = Plans::new(&session, action, &all, &journal, named.as_deref());
    plans.effective = config.as_ref().or(hinted.as_ref()).map(|(e, _)| e);
    plans.unknown_rows();
    let mut rollback_of = None;
    let mut pending = Vec::new();
    let kind = match action {
        InstallAction::Update => plans.update().map(|()| TxnKind::Update)?,
        InstallAction::Uninstall => plans.uninstall().map(|()| TxnKind::Uninstall)?,
        InstallAction::Rollback => {
            rollback_of = plans.rollback()?;
            TxnKind::Rollback
        }
        InstallAction::Repair => {
            pending = plans.repair()?;
            if pending.is_empty()
                && plans.changes.is_empty()
                && plans.stuck.is_empty()
                && !plans.actions.iter().any(|a| a.user_modified)
            {
                plans.notes.push("nothing to repair".into());
                if plans.unrecorded() {
                    plans.notes.push("a block here has no journal row of this root: a repository that was moved, or a directory where `git init` ran later, has another journal".into());
                }
            }
            TxnKind::Repair
        }
    };
    let hosts = plans.hosts(config.as_ref().map(|(effective, _)| effective));
    let mut notes = std::mem::take(&mut plans.notes);
    // The notes before the count are still true after the apply.
    let lasting = notes.len();
    notes.extend(count(&plans.actions));
    let mut plan = Plan {
        hosts,
        scope: session.scope,
        actions: std::mem::take(&mut plans.actions),
        host_trust_prompt: trust(plans.trusts),
        notes,
        changes: std::mem::take(&mut plans.changes),
    };
    let root = cell(&session.base.path.display().to_string());
    let repo_config = config.as_ref().map_or("not read", |&(_, state)| state);
    let default_hosts = args.host.is_empty();
    let before = Report {
        root: root.clone(),
        default_hosts,
        repo_config,
        plan: &plan,
        applied: false,
        txn_id: None,
        aborted: Vec::new(),
    };
    let named = named.as_deref().unwrap_or_default();
    // A `--yes` that only drops the second name of a half-published file writes too.
    let writes = plan.actions.iter().any(|a| a.action != Action::None);
    let writes = writes || !plans.unpublished.is_empty();
    // A journal that `--yes` would change is something to apply although no file changes.
    let nothing = !writes && plans.records.is_empty() && pending.is_empty();
    announce(args, out, err, &before, named, writes, nothing)?;
    let mut faults = std::mem::take(&mut plans.stuck);
    let Applied {
        txn_id,
        aborted,
        stays,
        mut after_apply,
        put_back,
        broken,
    } = plans.apply_locked(
        &mut plan,
        &pending,
        kind,
        rollback_of.as_deref(),
        lasting,
        &mut faults,
    )?;
    // The pending files stay as they were put back, so that is told beside the error.
    if broken.is_some() {
        plan.actions = put_back;
        plan.host_trust_prompt = trust(false);
        plan.notes.truncate(lasting);
        plan.notes.extend(count(&plan.actions));
        after_apply = as_applied(plan.actions.iter().filter(|a| a.action != Action::None));
    }
    let applied = txn_id.is_some();
    let wrote = applied || !aborted.is_empty();
    let after = Report {
        root,
        default_hosts,
        repo_config,
        plan: &plan,
        applied,
        txn_id,
        aborted,
    };
    // "nothing to change" would be untrue of a repair that could put only some files back.
    let said = faults.is_empty() || args.output.format() != OutputFormat::Text;
    if (broken.is_none() && said) || wrote || !after_apply.is_empty() {
        let told = conclude(args, out, &after, &after_apply);
        if broken.is_none() {
            told?;
        }
    }
    if let Some(error) = broken {
        return Err(error);
    }
    if !faults.is_empty() {
        return Err(stuck(&stays, faults));
    }
    kept(&plan, applied, Some(action)).map_err(|mut e| {
        // The rerun of a `rollback --yes` is for the hosts whose files stayed as they were.
        if args.yes && !plans.held.is_empty() {
            let hosts = plans.held.iter().copied();
            e.flags = Some(Box::new(run_flags(hosts, session.scope)));
        }
        e
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No fixture has a target two directories deep.
    #[test]
    fn prune_removes_the_deepest_directory_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ScopeRoot::hold(tmp.path().canonicalize().unwrap()).unwrap();
        let (outer, inner) = (root.path.join("a"), root.path.join("a/b"));
        std::fs::create_dir_all(&inner).unwrap();
        let net = Net {
            directories: vec![outer.clone(), inner],
            ..Net::default()
        };
        let change = Change {
            at: scope_guard(&root, "a/b/f").unwrap(),
            before: None,
            bytes: None,
            mode: 0o644,
            gid: None,
            dir_mode: 0,
            blocks: Vec::new(),
        };
        assert_eq!(prune(&root, &net, &[change]), Vec::<String>::new());
        assert!(!outer.exists());
    }
}
