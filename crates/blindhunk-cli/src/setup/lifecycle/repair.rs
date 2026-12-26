//! What `install repair` plans, the files of the pending transactions and then what is missing,
//! and the apply under the lock, which every action of the lifecycle goes through.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::Path;
use std::rc::Rc;

use blindhunk_repo::identity::file_digest;
use blindhunk_repo::store::setup::{FileRow, TxnKind, TxnState};
use serde_json::json;

use super::{
    DIFFERS, File, Gate, Plans, as_applied, before_plan, count, paths, prune, read_journal,
    region_gate, trust,
};
use crate::cli::{CliError, ErrorCode, InstallAction, InstallArgs};
use crate::render::cell;
use crate::setup::block::shown;
use crate::setup::guard::{ScopeRoot, io_failed};
use crate::setup::install::{Action, Plan, Planned, pause_before_apply, with_flags};
use crate::setup::journal::{
    Left, apply, by_file, by_root, is_block, plan_revert, recover_pending, repair_flag, root_of,
    shown_paths, store_error, unpublished,
};
use crate::setup::registry::{self, Scope};

/// A scope root of a pending transaction, or why nothing is restored below it.
pub(super) type Below = Result<Rc<ScopeRoot>, &'static str>;

/// A transaction that `repair` finds pending.
pub(super) struct Pending {
    pub(super) id: String,
    pub(super) parts: Vec<(Below, Vec<FileRow>)>,
}

/// What the apply under the lock did.
#[derive(Default)]
pub(super) struct Applied {
    pub(super) txn_id: Option<String>,
    pub(super) aborted: Vec<String>,
    /// The pending transactions that stay so.
    pub(super) stays: Vec<String>,
    /// What the text says after the apply beyond its transactions.
    pub(super) after_apply: String,
    /// What the pending files were put back to, without what is created afterwards.
    pub(super) put_back: Vec<Planned>,
    /// The error of the journal or of the write that ended the apply half-way.
    pub(super) broken: Option<CliError>,
}

impl<'a> Plans<'a> {
    /// Applies `plan` under the install lock, without which it does nothing: the files of the
    /// `pending` transactions are put back, those are marked aborted, `repair` plans again and
    /// then writes. `faults` become what stays stuck; `lasting` counts the notes of the plan that
    /// stay true.
    pub(super) fn apply_locked(
        &mut self,
        plan: &mut Plan,
        pending: &[Pending],
        kind: TxnKind,
        rollback_of: Option<&str>,
        lasting: usize,
        faults: &mut Vec<CliError>,
    ) -> Result<Applied, CliError> {
        let session = self.session;
        let mut done = Applied::default();
        let Some((store, _lock)) = &session.locked else {
            return Ok(done);
        };
        pause_before_apply();
        let db = store.setup(session.journal()).map_err(store_error)?;
        // The files are put back first, then the transaction is marked aborted.
        faults.clear();
        let mut repaired = false;
        let mut reverts = std::mem::take(&mut self.reverts);
        for txn in pending {
            if done.broken.is_some() {
                break;
            }
            let mut stuck = false;
            for (root, rows) in &txn.parts {
                let Ok(root) = root else { continue };
                for (path, fault) in recover_pending(root, rows) {
                    if fault.left == Left::Removed {
                        continue;
                    }
                    stuck |= fault.left == Left::Stuck;
                    // Also one that was edited after the preview read it.
                    let edited = fault.left == Left::Edited;
                    let now = self.open(root, &path, None).ok().map(|file| file.before);
                    let path = cell(&path);
                    for action in reverts.iter_mut().filter(|a| a.path == path) {
                        // A fault can come after the write: then the file holds what was meant.
                        let written = now.as_ref().is_some_and(|n| *n == action.intended_digest);
                        if written && !edited {
                            continue;
                        }
                        action.user_modified |= edited;
                        if edited || now.is_some() {
                            action.unread = now.is_none();
                            action.current_digest = now.clone().flatten();
                        }
                        action.action = Action::None;
                        action.intended_digest.clone_from(&action.current_digest);
                        action.note = Some(fault.error.message.clone());
                    }
                    if !edited {
                        faults.push(*fault.error);
                    }
                }
            }
            if stuck {
                done.stays.push(cell(&txn.id));
            } else if let Err(e) = db.abort(&txn.id) {
                let (name, flag) = (session.scope.as_str(), repair_flag(session.scope));
                let id = cell(&txn.id);
                let mut error = store_error(e);
                error.message = format!(
                    "transaction {id} of the {name} scope could not be marked aborted, so it may be pending (`blindhunk install repair{flag} --yes` ends it): {}",
                    error.message
                );
                let rows: Vec<FileRow> = txn.parts.iter().flat_map(|(_, r)| r.clone()).collect();
                error.details = Some(Box::new(json!({"txn_id": id, "paths": shown_paths(&rows)})));
                error.pending = Some(flag);
                // The abort may have reached the disk in spite of the error.
                error.unsure = true;
                done.broken = Some(error);
            } else {
                done.aborted.push(cell(&txn.id));
                repaired |= txn.parts.iter().any(|(root, _)| root.is_ok());
            }
        }
        // Planned again from what the files hold now, and reported so.
        if self.command == InstallAction::Repair {
            self.unpublished.clear();
            self.actions = reverts;
            done.put_back.clone_from(&self.actions);
            self.trusts = false;
            if done.stays.is_empty() && done.broken.is_none() {
                self.missing(pending, &HashMap::new());
            }
            faults.append(&mut self.stuck);
            let before = std::mem::replace(&mut plan.actions, std::mem::take(&mut self.actions));
            let what = |a: &Planned| (a.path.clone(), a.action, a.intended_digest.clone());
            // While a file is stuck this is all that says what was written.
            let written = |a: &&Planned| a.action != Action::None;
            let differs = !before.iter().map(what).eq(plan.actions.iter().map(what));
            if !done.stays.is_empty() {
                done.after_apply = as_applied(plan.actions.iter().filter(written));
            } else if differs {
                done.after_apply = as_applied(plan.actions.iter());
            }
            plan.changes = std::mem::take(&mut self.changes);
            plan.host_trust_prompt = trust(self.trusts);
            plan.notes.truncate(lasting);
            plan.notes.extend(count(&plan.actions));
        }
        let writes = !plan.changes.is_empty() || !self.records.is_empty();
        if done.broken.is_none() && done.stays.is_empty() && (writes || repaired) {
            let records = &self.records;
            match apply(
                &db,
                session.scope,
                &plan.changes,
                records,
                kind,
                rollback_of,
            ) {
                Ok(txn) => {
                    for note in prune(&session.base, &self.journal.net, &plan.changes) {
                        let _ = writeln!(done.after_apply, "note: {note}");
                        plan.notes.push(note);
                    }
                    done.txn_id = Some(txn);
                }
                Err(error) => done.broken = Some(error),
            }
        }
        Ok(done)
    }

    /// What `repair` does to the files of the pending transactions, without doing it: the content
    /// that each file gets goes into `planned`.
    fn pending(
        &mut self,
        planned: &mut HashMap<String, Option<Vec<u8>>>,
    ) -> Result<Vec<Pending>, CliError> {
        let mut all = Vec::new();
        let entries = self.journal.entries.iter();
        for entry in entries.filter(|e| e.txn.state == TxnState::Pending) {
            let rows = &entry.rows;
            let changed = || rows.iter().filter(|r| is_block(r));
            let unknown: Vec<String> = changed()
                .filter(|r| root_of(r).is_none())
                .map(|r| shown(&r.adapter))
                .collect();
            let id = cell(&entry.txn.id);
            if !unknown.is_empty() {
                let mut error = CliError::new(
                    ErrorCode::AdapterUnsupported,
                    format!(
                        "transaction {id} holds rows of {}, which this build does not have, so it stays pending",
                        unknown.join(", ")
                    ),
                );
                error.remedy = Some(UPGRADE_FIRST);
                return Err(error);
            }
            let base = self.base();
            let groups = by_root(rows);
            let alone = groups.len() < 2;
            let mut parts = Vec::new();
            for (at, rows) in groups {
                let shown_at = cell(&at.display().to_string());
                let absent = |e: std::io::Error| {
                    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                };
                let missing = |path: &Path| path.symlink_metadata().is_err_and(absent);
                // A file that the transaction creates or deletes says nothing by being absent, and
                // a link in the place of the root keeps the transaction pending (DEC-058 (1)).
                let emptied = || {
                    let files = || rows.iter().filter(|r| is_block(r));
                    let deletes = |r: &FileRow| r.pre_digest.is_some() && r.post_digest.is_none();
                    !at.is_symlink()
                        && files().any(|r| r.pre_digest.is_some())
                        && !files().any(deletes)
                        && files().all(|r| {
                            let temp = r.temp.as_deref().map(|temp| at.join(temp));
                            missing(Path::new(&r.path)) && temp.is_none_or(|temp| missing(&temp))
                        })
                };
                let user = self.session.scope == Scope::User;
                // Why, in the note and for each file of the doctor preview.
                let gone = if at == base {
                    None
                } else if missing(&at) {
                    let why = match user {
                        true => "is gone with its home directory",
                        false => "is gone with its worktree",
                    };
                    Some(("which is not there any more", why))
                } else if self.session.scope == Scope::Project && replaced(&at, &self.session.id)? {
                    Some((
                        "where another directory stands now",
                        "has another directory in place of its worktree",
                    ))
                } else if emptied() {
                    // Another worktree may have taken the path (DEC-059 (8)).
                    Some(match user {
                        true => (
                            "where none of them is there any more, so the home directory may have moved",
                            "is missing, as its home directory may have moved,",
                        ),
                        false => (
                            "where none of them is there any more, so the worktree may have moved",
                            "is missing, as its worktree may have moved,",
                        ),
                    })
                } else {
                    None
                };
                let root = if at == base {
                    Ok(Rc::clone(&self.session.base))
                } else if let Some((gone, why)) = gone {
                    let then = if alone {
                        "it is only marked aborted"
                    } else {
                        "nothing is restored there"
                    };
                    self.notes.push(format!(
                        "transaction {id} changed files below `{shown_at}`, {gone}: {then}"
                    ));
                    Err(why)
                } else {
                    self.notes.push(format!(
                        "transaction {id} changed files below `{shown_at}`, and is repaired there"
                    ));
                    let held = ScopeRoot::hold(at.clone());
                    Ok(held.map_err(|e| {
                        let mut error = io_failed("open", &at, &e);
                        error.remedy = Some(MAKE_WRITABLE);
                        error
                    })?)
                };
                if let Ok(root) = &root {
                    for rows in by_file(&rows).iter().rev() {
                        self.pending_file(root, rows, planned);
                    }
                }
                parts.push((root, rows));
            }
            all.push(Pending {
                id: entry.txn.id.clone(),
                parts,
            });
        }
        Ok(all)
    }

    fn pending_file(
        &mut self,
        root: &Rc<ScopeRoot>,
        rows: &[FileRow],
        planned: &mut HashMap<String, Option<Vec<u8>>>,
    ) {
        let Some(first) = rows.iter().find(|r| r.temp.is_some()) else {
            return;
        };
        let path = cell(&first.path);
        // A publish was interrupted: the file still has its temporary name too, so the guard
        // refuses it until `--yes` removes that name.
        let twin = unpublished(root, rows);
        if twin {
            self.unpublished.insert(first.path.clone());
        }
        let (current, unread) = match self.open(root, &first.path, None) {
            Ok(file) => (file.before, false),
            Err(_) => (None, true),
        };
        let mut listed = Planned {
            path,
            action: Action::None,
            intended_digest: current.clone(),
            current_digest: current,
            user_modified: false,
            separate: first.block.is_empty(),
            updatable: false,
            upgrade: false,
            unread,
            note: None,
        };
        let temp = first.temp.as_deref().map(|temp| root.path.join(temp));
        let temp = temp.filter(|temp| temp.symlink_metadata().is_ok_and(|at| at.is_file()));
        let reverted = plan_revert(root, rows, twin);
        // A repair removes it also beside a file that it keeps, but not from where it is stuck.
        if let Some(temp) = temp
            && !matches!(&reverted, Err(fault) if fault.left == Left::Stuck)
        {
            let temp = cell(&temp.display().to_string());
            self.notes
                .push(format!("`--yes` removes the temporary file `{temp}`"));
        }
        match reverted {
            Ok(None) => {}
            Ok(Some(change)) => {
                listed.intended_digest = change.bytes.as_deref().map(file_digest);
                listed.action = match (&change.bytes, &change.before) {
                    (None, _) => Action::Delete,
                    (_, None) => {
                        listed.note = Some(RECORDED_HERE.to_owned());
                        Action::Create
                    }
                    _ if listed.separate => Action::SeparateFile,
                    _ => Action::ReplaceBlock,
                };
                planned.insert(first.path.clone(), change.bytes);
            }
            Err(fault) => {
                listed.user_modified = fault.left == Left::Edited;
                listed.note = Some(fault.error.message.clone());
                if fault.left == Left::Stuck {
                    self.stuck.push(*fault.error);
                }
            }
        }
        self.actions.push(listed);
    }

    /// Creates again what the net state records below `root` and no file holds; `only` limits the
    /// files, `planned` is what a preview of the pending files leaves in them.
    fn recreate(
        &mut self,
        root: &Rc<ScopeRoot>,
        only: Option<&HashSet<&str>>,
        planned: &HashMap<String, Option<Vec<u8>>>,
    ) {
        let mut rows = self.installed(&root.path);
        rows.retain(|r| only.is_none_or(|only| only.contains(r.path.as_str())));
        for path in paths(&rows) {
            let listed = cell(path);
            // A file that a pending transaction left to the user is not written.
            let held = |a: &Planned| a.path == listed && a.user_modified;
            if self.actions.iter().any(held) {
                continue;
            }
            let mut file = match self.open(root, path, planned.get(path)) {
                Ok(file) => file,
                Err(error) => {
                    self.stuck.push(error);
                    continue;
                }
            };
            for row in rows.iter().filter(|r| r.path == path) {
                self.recreate_row(&mut file, row);
                if file.kept.is_some() {
                    break;
                }
            }
            let reverted = self.actions.iter().any(|a| a.path == listed);
            if reverted && file.blocks.is_empty() && file.kept.is_none() {
                continue;
            }
            if let Err(error) = self.finish(file) {
                self.stuck.push(error);
            } else if reverted && let Some(last) = self.actions.pop() {
                // One entry for each file: from what it holds now to what both steps leave.
                if let Some(first) = self.actions.iter_mut().find(|a| a.path == listed) {
                    first.action = last.action;
                    first.intended_digest = last.intended_digest;
                    first.note = last.note.or_else(|| first.note.take());
                    first.user_modified |= last.user_modified;
                    first.updatable |= last.updatable;
                    // Removed and created again as it was: nothing happens to it.
                    if first.intended_digest == first.current_digest {
                        first.action = Action::None;
                    }
                }
            }
        }
    }

    fn recreate_row(&self, file: &mut File, row: &'a FileRow) {
        let Some((entry, format)) = self.target_of(&row.adapter, file) else {
            return;
        };
        let Some(region) = row.new_region.as_deref() else {
            return;
        };
        if row.block.is_empty() {
            file.separate = true;
            match &file.bytes {
                None => {
                    recorded_here(file);
                    Self::write_whole(file, entry.id, row.adapter_version, region.to_vec());
                }
                Some(bytes) if !self.ours(row, &file_digest(bytes), true) => {
                    self.refused(file, row, DIFFERS.into());
                }
                Some(_) => {}
            }
            return;
        }
        let expected = self.expected(row, format, true);
        match region_gate(file.working(), format, entry.id, &row.block, &expected) {
            Gate::Gone => {
                recorded_here(file);
                self.insert_recorded(file, entry, format, row, region);
            }
            Gate::Edited(why) => self.refused(file, row, why),
            Gate::Ours { .. } => {}
        }
    }

    /// The whole of `repair` that reads: the pending files, then what is missing.
    pub(super) fn repair(&mut self) -> Result<Vec<Pending>, CliError> {
        let mut planned = HashMap::new();
        let pending = self.pending(&mut planned)?;
        self.reverts.clone_from(&self.actions);
        // With a file stuck, `--yes` puts files back and creates nothing.
        if self.stuck.is_empty() {
            self.missing(&pending, &planned);
        }
        Ok(pending)
    }

    pub(super) fn missing(
        &mut self,
        pending: &[Pending],
        planned: &HashMap<String, Option<Vec<u8>>>,
    ) {
        self.recreate(&self.session.base, None, planned);
        // A transaction of another scope root can have left that root without blocks.
        for (root, rows) in pending.iter().flat_map(|txn| &txn.parts) {
            let Ok(root) = root else { continue };
            if root.path == self.base() {
                continue;
            }
            let only = rows.iter().map(|r| r.path.as_str()).collect();
            self.recreate(root, Some(&only), planned);
        }
    }
}

const RECORDED_HERE: &str = "an install at this path recorded it";

/// The note on a file that gets again what a row records: the path may hold another repository by
/// now (DEC-059 (7)).
fn recorded_here(file: &mut File) {
    if !file.notes.iter().any(|held| held == RECORDED_HERE) {
        file.notes.push(RECORDED_HERE.to_owned());
    }
}

/// Whether the directory `at`, a root of the project journal `id`, has another root ID now: what
/// stands there is not the worktree that the rows are of. A link there is left to the scope guard.
fn replaced(at: &Path, id: &str) -> Result<bool, CliError> {
    if !at.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return Ok(false);
    }
    let failed = |e| paths::git_failed(&e);
    let found = paths::repo_root(at).map_err(failed)?;
    // Without a sure root nothing tells whose it is, so the transaction stays pending.
    paths::refuse_unsure_root(&found).map_err(|mut error| {
        let at = cell(&at.display().to_string());
        let out = format!("; if `{at}` is not needed any more, removing that directory leads out");
        error.message.push_str(&out);
        error
    })?;
    // A link above it leads to the same directory, not to another one.
    let real = at.canonicalize().map_err(|e| io_failed("open", at, &e))?;
    Ok(found.path != real || paths::root_id(&found).map_err(failed)? != id)
}

const UPGRADE_FIRST: &str =
    "upgrade blindhunk to a version that has the adapters named in the message, then rerun {run}";

const MAKE_WRITABLE: &str = "make each path named in the message one that can be examined and written, a plain file inside the scope root, then rerun {run}";

/// The error of the files that `repair` could not put back or create.
pub(super) fn stuck(pending: &[String], faults: Vec<CliError>) -> CliError {
    let mut faults = faults.into_iter();
    let mut error = faults
        .next()
        .unwrap_or_else(|| CliError::new(ErrorCode::IoError, "a file could not be restored"));
    for fault in faults {
        error.message.push_str("; ");
        error.message.push_str(&fault.message);
    }
    if !pending.is_empty() {
        error.message = format!(
            "transaction {} stays pending: {}",
            pending.join(", "),
            error.message
        );
    }
    error.details = Some(Box::new(json!({"txn_id": pending.first()})));
    // A fault that knows its own way out keeps it, and a lost race needs a rerun only.
    if error.code != ErrorCode::ConcurrentEdit {
        error.remedy.get_or_insert(MAKE_WRITABLE);
    }
    error
}

/// The files that `install repair --yes` would write now, from the plan that its preview makes.
/// Nothing is written; `args` asks for no `--yes`.
pub(in crate::setup) fn repair_files(
    args: &InstallArgs,
) -> Result<(Vec<String>, Vec<String>), CliError> {
    let all = registry::entries();
    let action = InstallAction::Repair;
    let plan = || {
        let (session, _, (), journal) = before_plan(
            args,
            |_| Ok(()),
            |_| Ok(()),
            |session, transactions, files| read_journal(action, session, transactions, files),
        )?;
        let mut plans = Plans::new(&session, action, &all, &journal, None);
        plans.unknown_rows();
        let pending = plans.repair()?;
        let written = plans.actions.iter().filter(|a| a.action != Action::None);
        let written = written.map(|a| a.path.clone()).collect();
        // Apart from them what the repair keeps or does not put back, each with its cause.
        let reverts = &plans.reverts;
        let noted = |a: &Planned| reverts.iter().any(|r| r.path == a.path && r.note.is_some());
        let unput = plans.actions.iter().filter(|a| a.action == Action::None);
        let unput = unput.filter(|a| a.user_modified || noted(a));
        let mut left: Vec<String> = unput
            .map(|a| {
                let what = ["is not put back", "is kept"][usize::from(a.user_modified)];
                let why = cell(a.note.as_deref().unwrap_or_default());
                format!("`{}` {what}: {why}", a.path)
            })
            .collect();
        let gone = pending.iter().flat_map(|txn| &txn.parts);
        for (why, rows) in gone.filter_map(|(root, rows)| Some((root.as_ref().err()?, rows))) {
            for rows in by_file(rows) {
                if let Some(row) = rows.iter().find(|row| row.temp.is_some()) {
                    let path = cell(&row.path);
                    left.push(format!("`{path}` {why} and is only marked aborted"));
                }
            }
        }
        // With a pending file stuck the transaction stays open, so no deleted block is created
        // again; a file that is stuck beside them stops no other one.
        let mut stuck = plans.stuck.iter();
        if stuck.any(|e| reverts.iter().any(|r| r.note.as_ref() == Some(&e.message))) {
            let note = "no other deleted block is created again while a file cannot be changed";
            left.push(note.to_owned());
        } else {
            left.extend(plans.stuck.iter().map(|e| cell(&e.message)));
        }
        Ok((written, left))
    };
    plan().map_err(|e| with_flags(args, e).in_command("install repair"))
}
