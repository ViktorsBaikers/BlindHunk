//! Putting the files of a transaction back, and what keeps one as it is.

use std::ffi::{OsStr, OsString};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use blindhunk_repo::store::setup::FileRow;
use blindhunk_repo::walk;

use super::{
    CUT, Change, DIRECTORY, c_name, open_below, remove_empty_dir, root_of, stat_at, sync_dir,
    unlink_at, unsafe_parent, write_file,
};
use crate::cli::{CliError, ErrorCode};
use crate::render::cell;
use crate::setup::block::{self, Located};
use crate::setup::guard::{Guarded, ScopeRoot, guard_unpublished, io_failed, parents, scope_guard};
use crate::setup::registry::{self, Format, Strategy};

/// Why a target of a transaction was not put back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::setup) enum Left {
    /// It holds something else than the transaction left: it is the user's now.
    Edited,
    /// It is gone, so what the journal records of it is missing.
    Removed,
    /// It cannot be examined or written, or the scope guard refuses it.
    Stuck,
}

#[derive(Debug)]
pub(in crate::setup) struct Unreverted {
    pub error: Box<CliError>,
    pub left: Left,
}

impl From<CliError> for Unreverted {
    fn from(error: CliError) -> Self {
        Self {
            error: Box::new(error),
            left: Left::Stuck,
        }
    }
}

fn cannot(path: &str, why: &str) -> CliError {
    CliError::new(
        ErrorCode::IoError,
        format!("cannot restore `{}`: {}", cell(path), cell(why)),
    )
}

/// The first row of one file that changed it, with its path below the root, the directories on
/// the way, how many of them are missing, and the name of its temporary file.
type Journaled<'a> = (&'a FileRow, String, Vec<OsString>, usize, &'a str);

/// The temporary file of the rows of one file: its path below the scope root and its real
/// directory there; `None` when no row changed the file.
fn temp_of<'a>(root: &ScopeRoot, rows: &'a [FileRow]) -> Result<Option<Journaled<'a>>, CliError> {
    let Some(first) = rows.iter().find(|row| row.temp.is_some()) else {
        return Ok(None);
    };
    let path = Path::new(&first.path);
    let rel = path.strip_prefix(&root.path).ok().and_then(Path::to_str);
    let rel = rel.ok_or_else(|| cannot(&first.path, "it is not below the scope root"))?;
    let journaled = first.temp.as_deref().map(Path::new);
    let temp = journaled.and_then(Path::file_name).and_then(OsStr::to_str);
    let temp = temp
        .filter(|t| t.contains(".bh-tmp-"))
        .ok_or_else(|| cannot(&first.path, "the journal names no temporary file"))?;
    let (dirs, missing, _) =
        parents(&root.path, rel).map_err(|e| replaced(root, &first.path, rel).unwrap_or(e))?;
    let written = journaled.and_then(Path::parent);
    let now: PathBuf = dirs.iter().collect();
    if written != Some(&now) {
        let named = path.parent().unwrap_or(&root.path);
        let leads = if named.symlink_metadata().is_ok() {
            format!("leads to `{}` now", root.path.join(now).display())
        } else {
            "is not there".to_owned()
        };
        let why = format!(
            "a directory above it leads elsewhere now: it was written in `{}`, and `{}` {leads}",
            root.path.join(written.unwrap_or(Path::new(""))).display(),
            named.display()
        );
        return Err(put_back(&first.path, &why));
    }
    Ok(Some((first, rel.to_owned(), dirs, missing, temp)))
}

/// The fault of a file of which a directory above was moved away.
fn put_back(path: &str, why: &str) -> CliError {
    let mut error = cannot(path, &format!("{why}; put the directory back"));
    error.remedy = Some("put the directory named in the message back, then rerun {run}");
    error
}

/// The fault of the first link or file that stands where a directory of `rel` was; `None` when
/// there is none.
fn replaced(root: &ScopeRoot, path: &str, rel: &str) -> Option<CliError> {
    let mut at = root.path.clone();
    for part in Path::new(rel).parent()?.components() {
        at.push(part);
        let kind = at.symlink_metadata().ok()?.file_type();
        if kind.is_dir() {
            continue;
        }
        let what = match at.read_link() {
            Ok(to) => format!("is a link to `{}` now", to.display()),
            Err(_) => "is a file now: move it away".to_owned(),
        };
        return Some(put_back(path, &format!("`{}` {what}", at.display())));
    }
    None
}

/// Removes the journaled temporary file of one file, when it is a regular file.
fn sweep_temp(root: &ScopeRoot, rows: &[FileRow]) -> Result<(), CliError> {
    let Some((first, _, dirs, missing, temp)) = temp_of(root, rows)? else {
        return Ok(());
    };
    if missing > 0 {
        return Ok(());
    }
    let path = Path::new(&first.path);
    let failed = |e| io_failed("restore", path, &e);
    let dir = open_below(root, &dirs).map_err(|e| unsafe_parent(path, &e))?;
    let temp = c_name(OsStr::new(temp)).map_err(failed)?;
    let found = stat_at(&dir, &temp).map_err(failed)?;
    if found.is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG) {
        unlink_at(&dir, &temp, 0)
            .and_then(|()| sync_dir(&dir))
            .map_err(failed)?;
    }
    Ok(())
}

/// Whether an interrupted hard-link publish left the target of `rows` with its temporary name too.
pub(in crate::setup) fn unpublished(root: &ScopeRoot, rows: &[FileRow]) -> bool {
    let Ok(Some((first, ..))) = temp_of(root, rows) else {
        return false;
    };
    let id = |path: &Path| path.symlink_metadata().map(|m| (m.dev(), m.ino())).ok();
    let temp = first.temp.as_deref().map(|temp| root.path.join(temp));
    let target = id(Path::new(&first.path));
    target.is_some() && temp.is_some_and(|temp| id(&temp) == target)
}

/// Undoes the rows of one file, newest first, in `bytes`. `untouched` says that the file is as the
/// transaction left it; only then does a removed region go back to where it stood. In an edited
/// file a removed region that is wholly gone stays gone, for `repair` to create again.
fn undo(
    mut bytes: Vec<u8>,
    rows: &[FileRow],
    rel: &str,
    untouched: bool,
) -> Result<Vec<u8>, String> {
    let edited = || "it was edited".to_owned();
    let mut cut = None;
    for row in rows.iter().rev() {
        if row.block == CUT {
            let text = row.prev_region.as_deref().map(std::str::from_utf8);
            cut = text.and_then(Result::ok).and_then(|text| {
                let (at, kept) = text.split_once(' ')?;
                Some((at.parse::<usize>().ok()?, kept.parse::<usize>().ok()?))
            });
            continue;
        }
        // A released record changed no file.
        if row.temp.is_none() {
            continue;
        }
        if row.block.is_empty() {
            bytes = match &row.prev_region {
                Some(prev) if untouched => prev.clone(),
                _ => return Err("it was edited, and it holds no managed blocks".into()),
            };
            continue;
        }
        let format = block_format(&row.adapter, rel)
            .ok_or_else(|| "it was edited, and it holds no managed blocks".to_owned())?;
        let found = block::locate(&bytes, format, &row.adapter, &row.block);
        let ends_with = |region: &[u8]| matches!(&found, Located::Present(at) if bytes[..at.lines.end].ends_with(region));
        bytes = match (&row.prev_region, &row.new_region) {
            (None, Some(new)) => {
                if found == Located::Absent {
                    continue;
                }
                block::remove(&bytes, format, new)?
            }
            (Some(prev), Some(new)) => {
                if ends_with(new) {
                    block::replace(&bytes, format, new, prev)?.bytes
                } else if found == Located::Absent || ends_with(prev) {
                    continue;
                } else {
                    return Err(edited());
                }
            }
            (Some(prev), None) if untouched => {
                let (at, kept) = cut
                    .take()
                    .ok_or("the journal holds no place for a region")?;
                let end = at.checked_add(kept).ok_or_else(edited)?;
                let stayed = bytes.get(at..end);
                if stayed.is_none_or(|stayed| !prev.starts_with(stayed)) {
                    return Err(edited());
                }
                [&bytes[..at], prev, &bytes[end..]].concat()
            }
            (Some(prev), None) => {
                if found == Located::Absent || ends_with(prev) {
                    continue;
                }
                return Err(edited());
            }
            (None, None) => return Err("the journal holds no region".into()),
        };
    }
    Ok(bytes)
}

/// The change that puts one target of a transaction back, or none when there is nothing to do:
/// `rows` are its journal rows, all of one file, whose absolute path lies below `root`. Only the
/// journaled regions are undone, so what the user wrote outside them stays; a file the
/// transaction created goes only while it holds exactly what was written.
pub(in crate::setup) fn plan_revert(
    root: &Rc<ScopeRoot>,
    rows: &[FileRow],
    twin: bool,
) -> Result<Option<Change>, Unreverted> {
    let Some((first, rel, ..)) = temp_of(root, rows)? else {
        return Ok(None);
    };
    let path = Path::new(&first.path);
    let failed = |e| io_failed("restore", path, &e);
    let not = |left, why: &str| Unreverted {
        error: Box::new(cannot(&first.path, why)),
        left,
    };
    let edited = |why: String| not(Left::Edited, &why);
    // `twin`: a preview of a file that an interrupted publish left with its temporary name too.
    let guarded = if twin { guard_unpublished } else { scope_guard };
    let at = guarded(root, &rel)?;
    let change = |at: Guarded, before, bytes, mode, gid| {
        Some(Change {
            at,
            before,
            bytes,
            mode,
            gid,
            dir_mode: 0,
            blocks: Vec::new(),
        })
    };
    let Some(found) = at.found else {
        if first.created {
            return Ok(None);
        }
        // The transaction deleted it: the cuts give its bytes back.
        if first.post_digest.is_none() && at.missing == 0 {
            let bytes = undo(Vec::new(), rows, &rel, true).map_err(edited)?;
            return Ok(change(at, None, Some(bytes), first.mode, None));
        }
        return Err(not(Left::Removed, "it was removed"));
    };
    let (current, digest) = walk::read_bytes(&root.path, &at.real()?).map_err(failed)?;
    if first.pre_digest.as_ref() == Some(&digest) {
        return Ok(None);
    }
    if first.post_digest.is_none() {
        return Err(not(Left::Edited, "it was written again"));
    }
    let untouched = first.post_digest.as_ref() == Some(&digest);
    let (mode, gid) = (found.mode, Some(found.gid));
    if first.created && untouched {
        return Ok(change(at, Some(digest), None, mode, gid));
    }
    let bytes = undo(current.clone(), rows, &rel, untouched).map_err(edited)?;
    if bytes == current {
        return Ok(None);
    }
    Ok(change(at, Some(digest), Some(bytes), mode, gid))
}

/// Puts one target of a transaction back as [`plan_revert`] says; the temporary file of the rows
/// is removed first. `step` is the number of the file, for the test hooks.
pub(super) fn revert_renamed(
    root: &Rc<ScopeRoot>,
    rows: &[FileRow],
    step: Option<usize>,
) -> Result<(), Unreverted> {
    // Before the guard: an interrupted hard-link publish leaves the target with two names.
    sweep_temp(root, rows)?;
    let Some(change) = plan_revert(root, rows, false)? else {
        return Ok(());
    };
    let temp = rows.iter().find_map(|row| row.temp.as_deref());
    let temp = temp.map(Path::new).and_then(Path::file_name);
    let temp = temp.and_then(OsStr::to_str).unwrap_or_default();
    write_file(&change, temp, step).map_err(|failed| (*failed.error).into())
}

/// The rows of a transaction file by file, in the order the files were first written.
pub(in crate::setup) fn by_file(rows: &[FileRow]) -> Vec<Vec<FileRow>> {
    let mut files: Vec<Vec<FileRow>> = Vec::new();
    for row in rows.iter().filter(|row| row.block != DIRECTORY) {
        match files.iter_mut().find(|file| file[0].path == row.path) {
            Some(file) => file.push(row.clone()),
            None => files.push(vec![row.clone()]),
        }
    }
    files
}

/// The rows of one transaction by the scope root that they lie below: a `repair` can write over
/// several roots of a shared journal (DEC-055). A directory goes with the deepest root that holds
/// it; rows of an adapter that this build does not have are in no group.
pub(in crate::setup) fn by_root(rows: &[FileRow]) -> Vec<(PathBuf, Vec<FileRow>)> {
    let mut roots: Vec<(PathBuf, Vec<FileRow>)> = Vec::new();
    for row in rows.iter().filter(|row| row.block != DIRECTORY) {
        let Some(root) = root_of(row) else { continue };
        match roots.iter_mut().find(|(at, _)| at == root) {
            Some((_, of)) => of.push(row.clone()),
            None => roots.push((root.to_owned(), vec![row.clone()])),
        }
    }
    for row in rows.iter().filter(|row| row.block == DIRECTORY) {
        let holds = roots
            .iter_mut()
            .filter(|(root, _)| Path::new(&row.path).starts_with(root))
            .max_by_key(|(root, _)| root.components().count());
        if let Some((_, of)) = holds {
            of.push(row.clone());
        }
    }
    roots
}

/// Puts the files of the pending transaction `rows` back below `root`, the last written first,
/// and gives each one that was not. The directories that it made go once no file is left pending.
pub(in crate::setup) fn recover_pending(
    root: &Rc<ScopeRoot>,
    rows: &[FileRow],
) -> Vec<(String, Unreverted)> {
    let mut faults = Vec::new();
    for (n, file) in by_file(rows).iter().rev().enumerate() {
        if let Err(fault) = revert_renamed(root, file, Some(n + 1)) {
            faults.push((file[0].path.clone(), fault));
        }
    }
    if faults.iter().all(|(_, fault)| fault.left != Left::Stuck) {
        for row in rows.iter().rev().filter(|row| row.block == DIRECTORY) {
            if let Err(error) = remove_empty_dir(root, Path::new(&row.path)) {
                faults.push((row.path.clone(), error.into()));
            }
        }
    }
    faults
}

/// The format of the managed blocks that `adapter` keeps in `rel`.
fn block_format(adapter: &str, rel: &str) -> Option<Format> {
    let entry = registry::get(adapter)?;
    let target = entry.targets.iter().find(|t| t.path == rel)?;
    (target.strategy == Strategy::ManagedBlock).then_some(target.format)
}
