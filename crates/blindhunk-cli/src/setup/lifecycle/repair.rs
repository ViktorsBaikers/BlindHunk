//! What `install repair` plans: the files of the pending transactions, then what is missing.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::Path;
use std::rc::Rc;

use blindhunk_repo::identity::file_digest;
use blindhunk_repo::store::setup::{FileRow, TxnState};
use serde_json::json;

use super::{File, Gate, Plans, before_plan, paths, read_journal, region_gate};
use crate::cli::{CliError, ErrorCode, InstallAction, InstallArgs};
use crate::render::cell;
use crate::setup::block::shown;
use crate::setup::guard::{ScopeRoot, io_failed};
use crate::setup::install::{Action, Planned, with_flags};
use crate::setup::journal::{Left, by_file, by_root, is_block, plan_revert, root_of, unpublished};
use crate::setup::registry::{self, Scope};

/// A transaction that `repair` finds pending.
pub(super) struct Pending {
    pub(super) id: String,
    /// Its rows by scope root; `None` for a root that is not there any more.
    pub(super) parts: Vec<(Option<Rc<ScopeRoot>>, Vec<FileRow>)>,
}

impl<'a> Plans<'a> {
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
                let gone = if at == base {
                    None
                } else if at.symlink_metadata().is_err_and(absent) {
                    Some("which is not there any more")
                } else if self.session.scope == Scope::Project && replaced(&at, &self.session.id)? {
                    Some("where another directory stands now")
                } else {
                    None
                };
                let root = if at == base {
                    Some(Rc::clone(&self.session.base))
                } else if let Some(gone) = gone {
                    let then = if alone {
                        "it is only marked aborted"
                    } else {
                        "nothing is restored there"
                    };
                    self.notes.push(format!(
                        "transaction {id} changed files below `{shown_at}`, {gone}: {then}"
                    ));
                    None
                } else {
                    self.notes.push(format!(
                        "transaction {id} changed files below `{shown_at}`, and is repaired there"
                    ));
                    let held = ScopeRoot::hold(at.clone());
                    Some(held.map_err(|e| {
                        let mut error = io_failed("open", &at, &e);
                        error.remedy = Some(MAKE_WRITABLE);
                        error
                    })?)
                };
                if let Some(root) = &root {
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
                    (_, None) => Action::Create,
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
        let Some(entry) = self.entry(&row.adapter) else {
            return;
        };
        let Some((format, _)) = self.format(&row.adapter, file) else {
            return;
        };
        let Some(region) = row.new_region.as_deref() else {
            return;
        };
        if row.block.is_empty() {
            file.separate = true;
            match &file.bytes {
                None => Self::write_whole(file, entry.id, row.adapter_version, region.to_vec()),
                Some(bytes) if !self.ours(row, &file_digest(bytes), true) => {
                    let why = "the file differs from the one that the journal records";
                    self.refused(file, row, why.into());
                }
                Some(_) => {}
            }
            return;
        }
        let expected = self.expected(row, format, true);
        match region_gate(file.working(), format, entry.id, &row.block, &expected) {
            Gate::Gone => self.insert_recorded(file, entry, format, row, region),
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
            let Some(root) = root.as_ref().filter(|r| r.path != self.base()) else {
                continue;
            };
            let only = rows.iter().map(|r| r.path.as_str()).collect();
            self.recreate(root, Some(&only), planned);
        }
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
    paths::refuse_unsure_root(&found)?;
    Ok(found.path != at || paths::root_id(&found).map_err(failed)? != id)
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
    error.details = Some(json!({"txn_id": pending.first()}));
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
        let gone = gone.filter(|(root, _)| root.is_none());
        for rows in gone.flat_map(|(_, rows)| by_file(rows)) {
            if let Some(row) = rows.iter().find(|row| row.temp.is_some()) {
                let path = cell(&row.path);
                let why = "is gone with its worktree and is only marked aborted";
                left.push(format!("`{path}` {why}"));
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
