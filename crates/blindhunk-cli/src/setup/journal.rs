//! The write-ahead journal of install transactions, and the only code that changes a target.
//! `FileRow::temp` of a written file is relative to the scope root, through the real directories.
//!
//! The intent, with the name of every temporary file, is committed before the first change. A
//! target is written through a temporary file beside it and an open handle of its directory, so a
//! component swapped for a link leads nowhere outside the scope root. Every ending leaves either
//! the old files and no committed transaction, or a pending transaction.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{File, Permissions};
use std::io::{self, ErrorKind, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use blindhunk_repo::identity::file_digest;
use blindhunk_repo::store::setup::{FileRow, SetupDb, Txn, TxnKind, TxnState};
use blindhunk_repo::store::{StoreError, random_hex};
use blindhunk_repo::walk;
use serde_json::json;

use super::block::{self, Located};
use super::guard::{Guarded, ScopeRoot, has_acl, io_failed, parents, scope_guard};
use super::registry::{self, Format, Scope, Strategy};
use crate::cli::{CliError, ErrorCode};
use crate::render::cell;

/// `FileRow::block` of a directory that a transaction creates; no block id can be it.
pub(super) const DIRECTORY: &str = "/";

/// The `--scope` flag of the repair of a journal.
pub(super) fn repair_flag(scope: Scope) -> &'static str {
    match scope {
        Scope::Project => "",
        Scope::User => " --scope user",
    }
}

/// The command that finishes an unfinished install of `scope`.
pub(super) fn repair_command(scope: Scope) -> String {
    format!("blindhunk install repair{}", repair_flag(scope))
}

/// Whether a journaled path names the file at `path`, whose directory is canonical.
pub(super) fn same_file(recorded: &str, path: &Path) -> bool {
    let recorded = Path::new(recorded);
    let real = |p: &Path| p.parent().and_then(|dir| dir.canonicalize().ok());
    recorded == path
        || (recorded.file_name() == path.file_name()
            && real(recorded).is_some_and(|dir| real(path) == Some(dir)))
}

/// What the transactions of one journal amount to; the rows of directories are left out.
#[derive(Default)]
pub(super) struct Net {
    /// Every row of the committed transactions, in order.
    pub committed: Vec<FileRow>,
    /// What they left installed.
    pub installed: Vec<FileRow>,
    /// The rows of pending transactions, and whether there is one.
    pub pending: Vec<FileRow>,
    pub unfinished: bool,
}

/// The one fold of a journal: `transactions` in order, and `files` reads the rows of one.
pub(super) fn replay(
    transactions: &[Txn],
    files: impl Fn(&str) -> Result<Vec<FileRow>, StoreError>,
) -> Result<Net, StoreError> {
    let mut net = Net::default();
    let mut installed = BTreeMap::new();
    for txn in transactions {
        if txn.state == TxnState::Aborted {
            continue;
        }
        let rows = files(&txn.id)?.into_iter().filter(|r| r.block != DIRECTORY);
        if txn.state == TxnState::Pending {
            net.unfinished = true;
            net.pending.extend(rows);
            continue;
        }
        for row in rows {
            let key = (row.adapter.clone(), row.block.clone(), row.path.clone());
            // A separate file has no block and no region.
            let stays = if row.block.is_empty() {
                row.post_digest.is_some()
            } else {
                row.new_region.is_some()
            };
            if stays {
                installed.insert(key, row.clone());
            } else {
                installed.remove(&key);
            }
            net.committed.push(row);
        }
    }
    net.installed = installed.into_values().collect();
    Ok(net)
}

/// One block that a change writes.
pub(super) struct BlockChange {
    pub adapter: &'static str,
    pub adapter_version: u32,
    /// Empty for a separate file.
    pub block: &'static str,
    pub prev_region: Option<Vec<u8>>,
    pub new_region: Option<Vec<u8>>,
}

/// The new content of one target.
pub(super) struct Change {
    pub at: Guarded,
    /// The digest the plan read; `None` for a file to create.
    pub before: Option<String>,
    pub bytes: Vec<u8>,
    /// The exact mode of the written file.
    pub mode: u32,
    /// The group of the file that is replaced.
    pub gid: Option<u32>,
    /// The mode of a directory that has to be created.
    pub dir_mode: u32,
    pub blocks: Vec<BlockChange>,
}

/// Where a write stopped.
pub(super) struct Failed {
    pub error: CliError,
    /// The target holds the new bytes.
    pub renamed: bool,
    /// The temporary file could not be removed.
    pub dirty: bool,
}

pub(super) fn store_error(e: StoreError) -> CliError {
    let mut error = CliError::from(e);
    error.message = cell(&error.message);
    error
}

fn unsafe_parent(path: &Path, e: &io::Error) -> CliError {
    if e.raw_os_error() == Some(libc::ESTALE) {
        return CliError::new(
            ErrorCode::ConcurrentEdit,
            format!(
                "the scope root of `{}` was replaced",
                cell(&path.display().to_string())
            ),
        );
    }
    // What `O_NOFOLLOW|O_DIRECTORY` gives for a link or a file in the place of a directory.
    if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
        CliError::new(
            ErrorCode::UnsafePath,
            format!(
                "a directory above `{}` was replaced by a link or a file",
                cell(&path.display().to_string())
            ),
        )
    } else {
        io_failed("open the directory of", path, e)
    }
}

fn concurrent(path: &Path) -> CliError {
    CliError::new(
        ErrorCode::ConcurrentEdit,
        format!(
            "`{}` changed after the plan was made",
            cell(&path.display().to_string())
        ),
    )
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| ErrorKind::InvalidInput.into())
}

fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

fn openat(dir: &OwnedFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated and `dir` is an open descriptor; the mode is the one
    // variadic argument that `O_CREAT` reads.
    let fd = check(unsafe {
        libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600 as libc::c_uint)
    })?;
    // SAFETY: `fd` is a fresh descriptor nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The entry `name` of `dir`, a link not followed; `None` when there is none.
fn stat_at(dir: &OwnedFd, name: &CStr) -> io::Result<Option<libc::stat>> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    let flags = libc::AT_SYMLINK_NOFOLLOW;
    // SAFETY: `name` is NUL-terminated, `dir` is open and `st` is writable for one `stat`.
    let rc = unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), flags) };
    match check(rc) {
        // SAFETY: `fstatat` returned 0, so it filled `st`.
        Ok(_) => Ok(Some(unsafe { st.assume_init() })),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[allow(clippy::useless_conversion, reason = "`mode_t` is 16 bits on macOS")]
fn mode_of(st: &libc::stat) -> u32 {
    u32::from(st.st_mode) & 0o7777
}

fn unlink_at(dir: &OwnedFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and `dir` is an open descriptor.
    check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) }).map(drop)
}

fn sync_dir(dir: &OwnedFd) -> io::Result<()> {
    File::from(dir.try_clone()?).sync_all()
}

/// The directory `dirs` below `root`, each step refusing a link.
fn open_below(root: &ScopeRoot, dirs: &[OsString]) -> io::Result<OwnedFd> {
    let mut at = root.open()?;
    for dir in dirs {
        at = openat(&at, &c_name(dir)?, libc::O_RDONLY | libc::O_DIRECTORY)?;
    }
    Ok(at)
}

/// Writes the bytes of a temporary file and gives it its group and exact mode.
fn fill(temp: OwnedFd, change: &Change) -> io::Result<()> {
    let mut file = File::from(temp);
    file.write_all(&change.bytes)?;
    // A default ACL of the directory must add no access, and the next install refuses a file with
    // an ACL.
    #[cfg(target_os = "linux")]
    // SAFETY: the name is NUL-terminated and `file` is open; a failure leaves the ACL there, which
    // only happens where there is none to remove.
    unsafe {
        libc::fremovexattr(file.as_raw_fd(), c"system.posix_acl_access".as_ptr());
    }
    // The group first: changing it clears the set-id bits.
    if let Some(gid) = change.gid {
        std::os::unix::fs::fchown(&file, None, Some(gid))?;
    }
    file.set_permissions(Permissions::from_mode(change.mode))?;
    file.sync_all()
}

/// The target of `change` in its directory, when it still is as the plan read it.
fn unchanged(change: &Change, held: &OwnedFd, name: &CStr) -> Result<OwnedFd, CliError> {
    let at = &change.at;
    let dir = open_below(&at.root, &at.dirs).map_err(|e| unsafe_parent(&at.path, &e))?;
    let id = |fd: &OwnedFd| -> io::Result<(u64, u64)> {
        let meta = File::from(fd.try_clone()?).metadata()?;
        Ok((meta.dev(), meta.ino()))
    };
    let failed = |e| io_failed("examine", &at.path, &e);
    if id(&dir).map_err(failed)? != id(held).map_err(failed)? {
        return Err(concurrent(&at.path));
    }
    // The stat comes after the bytes: what changes while they are read is seen.
    let read = change.before.as_ref().map(|digest| {
        at.real().is_ok_and(|real| {
            walk::read_bytes(&at.root.path, &real).is_ok_and(|(_, found)| found == *digest)
        })
    });
    let now = stat_at(&dir, name).map_err(failed)?;
    let same = match (read, now) {
        (None, None) => true,
        (Some(read), Some(st)) => {
            // SAFETY: `geteuid` cannot fail.
            let user = unsafe { libc::geteuid() };
            st.st_mode & libc::S_IFMT == libc::S_IFREG
                && st.st_nlink == 1
                && mode_of(&st) == change.mode
                && st.st_uid == user
                && change.gid.is_none_or(|gid| st.st_gid == gid)
                && !has_acl(&at.real_path()).map_err(failed)?
                && read
        }
        _ => false,
    };
    if same {
        Ok(dir)
    } else {
        Err(concurrent(&at.path))
    }
}

/// Puts the bytes of `change` at its target: temporary file, re-check, rename (a new file is
/// hard-linked, which never replaces one) and directory sync. `step` is the number of the rename
/// in a transaction, for the test hooks.
pub(super) fn write_file(change: &Change, temp: &str, step: Option<usize>) -> Result<(), Failed> {
    let at = &change.at;
    let early = |error| Failed {
        error,
        renamed: false,
        dirty: false,
    };
    let dir = open_below(&at.root, &at.dirs).map_err(|e| early(unsafe_parent(&at.path, &e)))?;
    let names = c_name(&at.name).and_then(|name| Ok((name, c_name(OsStr::new(temp))?)));
    let (name, temp) = names.map_err(|e| early(io_failed("name", &at.path, &e)))?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    // A file that is there already is not ours: it is neither written nor removed.
    let file = openat(&dir, &temp, flags)
        .map_err(|e| early(io_failed("create a temporary file for", &at.path, &e)))?;
    let mut renamed = false;
    let written = (|| {
        let failed = |e| io_failed("write", &at.path, &e);
        fill(file, change).map_err(failed)?;
        if let Some(n) = step {
            kill_before_rename(n);
            touch_before_rename(n, &at.real_path());
        }
        let held = unchanged(change, &dir, &name)?;
        let fd = held.as_raw_fd();
        // SAFETY: both names are NUL-terminated and `held` is an open directory.
        let moved = check(unsafe {
            if change.before.is_some() {
                libc::renameat(fd, temp.as_ptr(), fd, name.as_ptr())
            } else {
                libc::linkat(fd, temp.as_ptr(), fd, name.as_ptr(), 0)
            }
        });
        match moved {
            Ok(_) => renamed = true,
            Err(e) if change.before.is_none() && e.kind() == ErrorKind::AlreadyExists => {
                return Err(concurrent(&at.path));
            }
            Err(e) => return Err(failed(e)),
        }
        if let Some(n) = step {
            kill_after_rename(n);
            fail_after_rename(n).map_err(failed)?;
        }
        if change.before.is_none() {
            remove_temp(&held, &temp, step).map_err(failed)?;
        }
        sync_dir(&held).map_err(failed)
    })();
    written.map_err(|error| {
        let dirty = remove_temp(&dir, &temp, step).is_err_and(|e| e.kind() != ErrorKind::NotFound);
        Failed {
            error,
            renamed,
            dirty,
        }
    })
}

/// Removes the temporary file of the `step`-th rename.
fn remove_temp(dir: &OwnedFd, name: &CStr, step: Option<usize>) -> io::Result<()> {
    if let Some(n) = step {
        fail_unlink(n)?;
    }
    unlink_at(dir, name, 0)
}

/// Creates the directories of `change` that are not there, each recorded in `made` once it exists.
fn make_dirs(change: &Change, made: &mut Vec<PathBuf>) -> Result<(), CliError> {
    let at = &change.at;
    let present = at.dirs.len() - at.missing;
    for end in present..at.dirs.len() {
        let path = at
            .root
            .path
            .join(at.dirs[..end].iter().collect::<PathBuf>());
        let new = path.join(&at.dirs[end]);
        if made.contains(&new) {
            continue;
        }
        let failed = |e| io_failed("create the directory", &new, &e);
        let parent =
            open_below(&at.root, &at.dirs[..end]).map_err(|e| unsafe_parent(&at.path, &e))?;
        let name = c_name(&at.dirs[end]).map_err(failed)?;
        // SAFETY: `name` is NUL-terminated and `parent` is an open directory.
        match check(unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) }) {
            Ok(_) => made.push(new.clone()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Err(concurrent(&new)),
            Err(e) => return Err(failed(e)),
        }
        openat(&parent, &name, libc::O_RDONLY | libc::O_DIRECTORY)
            .and_then(|dir| {
                let dir = File::from(dir);
                dir.set_permissions(Permissions::from_mode(change.dir_mode))?;
                dir.sync_all()
            })
            .and_then(|()| sync_dir(&parent))
            .map_err(failed)?;
    }
    Ok(())
}

/// Removes the directory `path` below `root` when it is empty; one that holds something stays.
pub(super) fn remove_empty_dir(root: &ScopeRoot, path: &Path) -> Result<(), CliError> {
    let failed = |e| io_failed("remove the directory", path, &e);
    let below = path
        .strip_prefix(&root.path)
        .ok()
        .filter(|p| p.file_name().is_some());
    let Some(below) = below else {
        return Err(failed(ErrorKind::InvalidInput.into()));
    };
    let mut dirs: Vec<OsString> = below.iter().map(OsStr::to_owned).collect();
    let name = dirs.pop().unwrap_or_default();
    let removed = open_below(root, &dirs).and_then(|parent| {
        unlink_at(&parent, &c_name(&name)?, libc::AT_REMOVEDIR)?;
        sync_dir(&parent)
    });
    match removed {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => Ok(()),
        other => other.map_err(failed),
    }
}

/// Journals `changes` as one transaction, writes them and commits it. On a failure the files that
/// were renamed are put back; when that cannot be done in full the transaction stays pending.
/// The caller holds the install lock of the scope.
pub(super) fn apply(
    db: &SetupDb,
    scope: Scope,
    changes: &[Change],
    kind: TxnKind,
    rollback_of: Option<&str>,
) -> Result<String, CliError> {
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut files = Vec::with_capacity(changes.len());
    for change in changes {
        let at = &change.at;
        let text = |path: &Path| {
            let text = path.to_str().map(str::to_owned);
            text.ok_or_else(|| io_failed("journal", path, &ErrorKind::InvalidData.into()))
        };
        for end in at.dirs.len() - at.missing..at.dirs.len() {
            let dir = at
                .root
                .path
                .join(at.dirs[..=end].iter().collect::<PathBuf>());
            if seen.insert(dir.clone()) {
                rows.push(FileRow {
                    adapter: change.blocks.first().map_or("", |b| b.adapter).to_owned(),
                    adapter_version: change.blocks.first().map_or(0, |b| b.adapter_version),
                    block: DIRECTORY.to_owned(),
                    path: text(&dir)?,
                    mode: change.dir_mode,
                    pre_digest: None,
                    post_digest: None,
                    prev_region: None,
                    new_region: None,
                    created: true,
                    temp: None,
                });
            }
        }
        let name = at.name.to_string_lossy();
        let temp = format!(".{name}.bh-tmp-{}", random_hex().map_err(store_error)?);
        let below = at.dirs.iter().collect::<PathBuf>().join(&temp);
        let below = text(&below)?;
        let post = file_digest(&change.bytes);
        let mut own = Vec::with_capacity(change.blocks.len());
        for block in &change.blocks {
            own.push(FileRow {
                adapter: block.adapter.to_owned(),
                adapter_version: block.adapter_version,
                block: block.block.to_owned(),
                path: text(&at.path)?,
                mode: change.mode,
                pre_digest: change.before.clone(),
                post_digest: Some(post.clone()),
                prev_region: block.prev_region.clone(),
                new_region: block.new_region.clone(),
                created: change.before.is_none(),
                temp: Some(below.clone()),
            });
        }
        rows.extend(own.iter().cloned());
        files.push((change, temp, own));
    }

    let (name, flag) = (scope.as_str(), repair_flag(scope));
    let id = db.begin(kind, rollback_of, &rows).map_err(|e| {
        let busy = matches!(e, StoreError::Busy(_));
        let mut error = store_error(e);
        if !busy {
            error.message = format!(
                "cannot journal the change, and a transaction of the {name} scope may be pending (`blindhunk install repair{flag}` previews it): {}",
                error.message
            );
        }
        error
    })?;
    let mut made = Vec::new();
    let mut renamed = Vec::new();
    let mut dirty = false;
    let failed = files
        .iter()
        .enumerate()
        .find_map(|(n, (change, temp, own))| {
            if let Err(error) = make_dirs(change, &mut made) {
                return Some(error);
            }
            match write_file(change, temp, Some(n + 1)) {
                Ok(()) => {
                    renamed.push((&change.at.root, own));
                    None
                }
                Err(failed) => {
                    if failed.renamed {
                        renamed.push((&change.at.root, own));
                    }
                    dirty |= failed.dirty;
                    Some(failed.error)
                }
            }
        });
    let paths = || shown_paths(&rows);
    let Some(error) = failed else {
        // The files stay: had the commit reached the disk in spite of the error, undoing them
        // would leave a committed transaction that lies.
        return match db.commit(&id) {
            Ok(()) => Ok(id),
            Err(e) => {
                let mut error = store_error(e);
                error.message = format!(
                    "the files are written, but transaction {id} of the {name} scope could not be marked committed, so it may be pending (`blindhunk install repair{flag} --yes` returns them if it is): {}",
                    error.message
                );
                error.details = Some(json!({"txn_id": id, "paths": paths()}));
                error.pending = Some(flag);
                // The commit may have reached the disk in spite of the error.
                error.unsure = true;
                Err(error)
            }
        };
    };
    let mut faults = Vec::new();
    for (root, own) in renamed.iter().rev() {
        faults.extend(revert_renamed(root, own).err());
    }
    let root = changes.first().map(|c| Rc::clone(&c.at.root));
    for dir in made.iter().rev() {
        faults.extend(
            root.as_deref()
                .and_then(|root| remove_empty_dir(root, dir).err()),
        );
    }
    let mut why: Vec<String> = faults.into_iter().map(|f| f.message).collect();
    let mut error = error;
    if !dirty && why.is_empty() {
        match db.abort(&id) {
            Ok(()) => return Err(error),
            Err(e) => {
                why.push(store_error(e).message);
                // The abort may have reached the disk in spite of the error.
                error.unsure = true;
            }
        }
    }
    let is = if error.unsure { "may be" } else { "stays" };
    error.message = format!(
        "{}; the change could not be undone and recorded in full, so transaction {id} of the {name} scope {is} pending (`blindhunk install repair{flag} --yes` repairs it){}{}",
        error.message,
        if why.is_empty() { "" } else { ": " },
        why.join("; ")
    );
    error.details = Some(json!({"txn_id": id, "paths": paths()}));
    error.pending = Some(flag);
    Err(error)
}

/// The files of a transaction, each once, printable.
fn shown_paths(rows: &[FileRow]) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for row in rows.iter().filter(|row| row.block != DIRECTORY) {
        let path = cell(&row.path);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// The scope root that a file row was journaled below, when this build knows its target.
pub(super) fn root_of(row: &FileRow) -> Option<&Path> {
    let path = Path::new(&row.path);
    let targets = registry::get(&row.adapter)?.targets;
    let target = targets.iter().find(|t| path.ends_with(t.path))?;
    path.ancestors()
        .nth(Path::new(target.path).components().count())
}

/// `recovery_pending` while a transaction of the journal of `scope` is pending; `files` reads its
/// rows, `root` is the scope root of this run and `locked` says that no installer can be running.
pub(super) fn refuse_if_pending(
    pending: &[Txn],
    files: impl Fn(&str) -> Result<Vec<FileRow>, StoreError>,
    scope: Scope,
    root: &Path,
    locked: bool,
) -> Result<(), CliError> {
    let Some(txn) = pending.first() else {
        return Ok(());
    };
    let rows = files(&txn.id).map_err(store_error)?;
    // Linked worktrees share the journal of the project scope: the repair runs where the files
    // are. The user scope follows HOME, whatever the directory.
    let other = rows
        .iter()
        .filter(|row| row.block != DIRECTORY)
        .find_map(root_of)
        .filter(|found| *found != root)
        .map(|found| {
            let found = cell(&found.display().to_string());
            match scope {
                Scope::Project => format!(" in `{found}`"),
                Scope::User => format!(" with HOME set to `{found}`"),
            }
        });
    let (state, once) = if locked {
        ("interrupted and pending", "")
    } else {
        ("interrupted or still running", "once no install runs, ")
    };
    let mut error = CliError::new(
        ErrorCode::RecoveryPending,
        format!(
            "transaction {} ({}, {} scope) is {state}; {once}`{} --yes`{} repairs it",
            cell(&txn.id),
            txn.kind.as_str(),
            scope.as_str(),
            repair_command(scope),
            other.unwrap_or_default(),
        ),
    );
    error.pending = Some(repair_flag(scope));
    error.details = Some(json!({"txn_id": cell(&txn.id), "paths": shown_paths(&rows)}));
    Err(error)
}

/// Puts one target of a transaction back: `rows` are its journal rows, all of one file, whose
/// absolute path lies below `root`. Only the journaled regions are taken out, so what the user
/// wrote outside them stays; a file the transaction created goes only while it holds exactly what
/// was written. The temporary file of the rows is removed first.
pub(super) fn revert_renamed(root: &Rc<ScopeRoot>, rows: &[FileRow]) -> Result<(), CliError> {
    let Some(first) = rows.first() else {
        return Ok(());
    };
    let path = Path::new(&first.path);
    let failed = |e| io_failed("restore", path, &e);
    let cannot = |why: &str| {
        CliError::new(
            ErrorCode::IoError,
            format!("cannot restore `{}`: {}", cell(&first.path), cell(why)),
        )
    };
    let rel = path.strip_prefix(&root.path).ok().and_then(Path::to_str);
    let rel = rel.ok_or_else(|| cannot("it is not below the scope root"))?;
    let journaled = first.temp.as_deref().map(Path::new);
    let temp = journaled.and_then(Path::file_name).and_then(OsStr::to_str);
    let temp = temp.filter(|t| t.contains(".bh-tmp-"));
    // Before the guard: an interrupted hard-link publish leaves the target with two names.
    if let Some(temp) = temp {
        let (dirs, missing, _) = parents(&root.path, rel)?;
        let written = journaled.and_then(Path::parent);
        if written != Some(&dirs.iter().collect::<PathBuf>()) {
            return Err(cannot("a directory above it leads elsewhere now"));
        }
        if missing == 0 {
            let dir = open_below(root, &dirs).map_err(|e| unsafe_parent(path, &e))?;
            let temp = c_name(OsStr::new(temp)).map_err(failed)?;
            let found = stat_at(&dir, &temp).map_err(failed)?;
            if found.is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG) {
                unlink_at(&dir, &temp, 0)
                    .and_then(|()| sync_dir(&dir))
                    .map_err(failed)?;
            }
        }
    }
    let at = scope_guard(root, rel)?;
    let Some(found) = at.found else {
        return if first.created {
            Ok(())
        } else {
            Err(cannot("it was removed"))
        };
    };
    let (current, digest) = walk::read_bytes(&root.path, &at.real()?).map_err(failed)?;
    if first.pre_digest.as_ref() == Some(&digest) {
        return Ok(());
    }
    let remove = |at: &Guarded| {
        open_below(&at.root, &at.dirs)
            .and_then(|dir| {
                unlink_at(&dir, &c_name(&at.name)?, 0)?;
                sync_dir(&dir)
            })
            .map_err(failed)
    };
    if first.created && first.post_digest.as_ref() == Some(&digest) {
        return remove(&at);
    }
    let mut bytes = current;
    for row in rows.iter().rev() {
        let format = block_format(&row.adapter, rel)
            .ok_or_else(|| cannot("it was edited, and it holds no managed blocks"))?;
        bytes = match (&row.prev_region, &row.new_region) {
            (None, Some(new)) => {
                if block::locate(&bytes, format, &row.adapter, &row.block) == Located::Absent {
                    continue;
                }
                block::remove(&bytes, format, new).map_err(|why| cannot(&why))?
            }
            _ => return Err(cannot("the journal holds no region to remove")),
        };
    }
    if file_digest(&bytes) == digest {
        return Ok(());
    }
    let temp = temp.ok_or_else(|| cannot("the journal names no temporary file"))?;
    let change = Change {
        at,
        before: Some(digest),
        bytes,
        mode: found.mode,
        gid: Some(found.gid),
        dir_mode: 0,
        blocks: Vec::new(),
    };
    write_file(&change, temp, None).map_err(|failed| failed.error)
}

/// The format of the managed blocks that `adapter` keeps in `rel`.
fn block_format(adapter: &str, rel: &str) -> Option<Format> {
    let entry = registry::get(adapter)?;
    let target = entry.targets.iter().find(|t| t.path == rel)?;
    (target.strategy == Strategy::ManagedBlock).then_some(target.format)
}

#[cfg(feature = "test-hooks")]
fn hook_is(name: &str, n: usize) -> bool {
    std::env::var(name).is_ok_and(|v| v == n.to_string())
}

#[cfg(feature = "test-hooks")]
fn kill_before_rename(n: usize) {
    if hook_is("BLINDHUNK_TEST_INSTALL_KILL_BEFORE_RENAME", n) {
        std::process::abort();
    }
}

#[cfg(not(feature = "test-hooks"))]
fn kill_before_rename(_: usize) {}

#[cfg(feature = "test-hooks")]
fn kill_after_rename(n: usize) {
    if hook_is("BLINDHUNK_TEST_INSTALL_KILL_AFTER_RENAME", n) {
        std::process::abort();
    }
}

#[cfg(not(feature = "test-hooks"))]
fn kill_after_rename(_: usize) {}

#[cfg(feature = "test-hooks")]
fn fail_after_rename(n: usize) -> io::Result<()> {
    if hook_is("BLINDHUNK_TEST_INSTALL_FAIL_AFTER_RENAME", n) {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    Ok(())
}

#[cfg(not(feature = "test-hooks"))]
fn fail_after_rename(_: usize) -> io::Result<()> {
    Ok(())
}

#[cfg(feature = "test-hooks")]
fn fail_unlink(n: usize) -> io::Result<()> {
    if hook_is("BLINDHUNK_TEST_INSTALL_FAIL_UNLINK", n) {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    Ok(())
}

#[cfg(not(feature = "test-hooks"))]
fn fail_unlink(_: usize) -> io::Result<()> {
    Ok(())
}

#[cfg(feature = "test-hooks")]
fn touch_before_rename(n: usize, path: &Path) {
    if hook_is("BLINDHUNK_TEST_INSTALL_TOUCH_BEFORE_RENAME", n) {
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .and_then(|mut file| file.write_all(b"\n"))
            .expect("touch the target");
    }
}

#[cfg(not(feature = "test-hooks"))]
fn touch_before_rename(_: usize, _: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use blindhunk_repo::store::setup::SetupScope;
    use blindhunk_repo::store::{Location, Store};
    use std::fs;
    use std::os::unix::fs::symlink;

    fn held(path: &Path) -> Rc<ScopeRoot> {
        ScopeRoot::hold(path.to_owned()).unwrap()
    }

    fn setup() -> (tempfile::TempDir, PathBuf, SetupDb) {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().canonicalize().unwrap();
        let root = at.join("root");
        fs::create_dir(&root).unwrap();
        let store = Store::open(&Location {
            data: at.join("data"),
            cache: at.join("cache"),
        })
        .unwrap();
        let db = store.setup(SetupScope::User).unwrap();
        (tmp, root, db)
    }

    /// The change that appends the `agents-md` block to `AGENTS.md`, or creates the file.
    fn agents(root: &Path) -> Change {
        let at = scope_guard(&held(root), "AGENTS.md").unwrap();
        let current = fs::read(&at.path).ok();
        let edited = block::insert(
            current.as_deref().unwrap_or_default(),
            Format::Markdown,
            "agents-md",
            "main",
            1,
            "text\n",
        )
        .unwrap();
        Change {
            before: current.as_deref().map(file_digest),
            bytes: edited.bytes,
            mode: at.found.map_or(0o644, |f| f.mode),
            gid: at.found.map(|f| f.gid),
            dir_mode: 0o755,
            blocks: vec![BlockChange {
                adapter: "agents-md",
                adapter_version: 1,
                block: "main",
                prev_region: None,
                new_region: Some(edited.region),
            }],
            at,
        }
    }

    #[test]
    fn a_revert_keeps_the_users_edit_and_clears_an_interrupted_publish() {
        let (_tmp, root, db) = setup();
        let file = root.join("AGENTS.md");
        // An existing file that the user edits after the install.
        fs::write(&file, "mine").unwrap();
        let id = apply(
            &db,
            Scope::Project,
            &[agents(&root)],
            TxnKind::Install,
            None,
        )
        .unwrap();
        let rows = db.files(&id).unwrap();
        fs::write(&file, [&fs::read(&file).unwrap()[..], b"later\n"].concat()).unwrap();
        revert_renamed(&held(&root), &rows).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"mine\nlater\n");
        // Once more: nothing is left to take out.
        revert_renamed(&held(&root), &rows).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"mine\nlater\n");

        // A created file with its temporary file still linked to it.
        fs::remove_file(&file).unwrap();
        let id = apply(
            &db,
            Scope::Project,
            &[agents(&root)],
            TxnKind::Install,
            None,
        )
        .unwrap();
        let rows = db.files(&id).unwrap();
        let temp = root.join(rows[0].temp.as_deref().unwrap());
        fs::hard_link(&file, &temp).unwrap();
        revert_renamed(&held(&root), &rows).unwrap();
        assert!(!file.exists() && !temp.exists());
    }

    #[test]
    fn a_revert_that_fails_leaves_the_transaction_pending_and_says_so() {
        let (_tmp, root, db) = setup();
        fs::write(root.join("AGENTS.md"), "mine").unwrap();
        fs::write(root.join("second.md"), "x").unwrap();
        let mut first = agents(&root);
        // No adapter of this name keeps a block, so the block cannot be taken out again.
        first.blocks[0].adapter = "nosuch";
        let written = first.bytes.clone();
        let mut second = agents(&root);
        second.at = scope_guard(&held(&root), "second.md").unwrap();
        second.before = Some("not the digest".into());
        let error = apply(
            &db,
            Scope::Project,
            &[first, second],
            TxnKind::Install,
            None,
        );
        let error = error.unwrap_err();
        assert_eq!(error.code, ErrorCode::ConcurrentEdit);
        let pending = db.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert!(error.message.contains("stays pending"), "{}", error.message);
        assert_eq!(error.pending, Some(""), "{}", error.message);
        assert_eq!(error.details.unwrap()["txn_id"], pending[0].id.as_str());
        assert_eq!(fs::read(root.join("AGENTS.md")).unwrap(), written);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    }

    #[test]
    fn a_directory_swapped_for_a_link_after_the_guard_is_not_written_through() {
        let (tmp, root, db) = setup();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        for dir in ["present", "created"] {
            if dir == "present" {
                fs::create_dir(root.join(dir)).unwrap();
            }
            let mut change = agents(&root);
            change.at = scope_guard(&held(&root), &format!("{dir}/new.md")).unwrap();
            if dir == "present" {
                fs::remove_dir(root.join(dir)).unwrap();
            }
            symlink(&outside, root.join(dir)).unwrap();
            let error = apply(&db, Scope::Project, &[change], TxnKind::Install, None).unwrap_err();
            let expected = if dir == "present" {
                ErrorCode::UnsafePath
            } else {
                ErrorCode::ConcurrentEdit
            };
            assert_eq!(error.code, expected, "{dir}");
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "{dir}");
            assert!(db.pending().unwrap().is_empty(), "{dir}");
        }
    }

    #[test]
    fn a_revert_keeps_a_created_file_that_was_emptied() {
        let (_tmp, root, db) = setup();
        let id = apply(
            &db,
            Scope::Project,
            &[agents(&root)],
            TxnKind::Install,
            None,
        )
        .unwrap();
        let file = root.join("AGENTS.md");
        fs::write(&file, "").unwrap();
        revert_renamed(&held(&root), &db.files(&id).unwrap()).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"");
    }

    #[test]
    fn a_revert_notices_a_parent_link_that_leads_elsewhere() {
        let (_tmp, root, db) = setup();
        for dir in ["real", "other"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        symlink("real", root.join("dir")).unwrap();
        let mut change = agents(&root);
        change.at = scope_guard(&held(&root), "dir/new.md").unwrap();
        let id = apply(&db, Scope::Project, &[change], TxnKind::Install, None).unwrap();
        fs::remove_file(root.join("dir")).unwrap();
        symlink("other", root.join("dir")).unwrap();
        let mut rows = db.files(&id).unwrap();
        // The registry knows no `dir/new.md`; the revert of a created file needs no format.
        rows.retain(|row| row.block != DIRECTORY);
        let error = revert_renamed(&held(&root), &rows).unwrap_err();
        assert!(
            error.message.contains("leads elsewhere"),
            "{}",
            error.message
        );
        assert!(root.join("real/new.md").exists());
    }

    #[test]
    fn a_replaced_scope_root_is_not_written() {
        let (tmp, root, db) = setup();
        fs::write(root.join("AGENTS.md"), "mine").unwrap();
        let change = agents(&root);
        let aside = tmp.path().join("aside");
        fs::rename(&root, &aside).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("AGENTS.md"), "mine").unwrap();
        let error = apply(&db, Scope::Project, &[change], TxnKind::Install, None).unwrap_err();
        assert_eq!(error.code, ErrorCode::ConcurrentEdit, "{}", error.message);
        for dir in [&root, &aside] {
            assert_eq!(fs::read(dir.join("AGENTS.md")).unwrap(), b"mine");
        }
        assert!(db.pending().unwrap().is_empty());
    }

    /// A supplementary group of this process that is not `own` and has a mapping here.
    fn other_group(own: Option<u32>) -> Option<u32> {
        let mut groups = [0; 64];
        // SAFETY: `getgroups` writes at most the length it is given into the live array.
        let n = unsafe { libc::getgroups(64, groups.as_mut_ptr()) };
        let file = tempfile::NamedTempFile::new().unwrap();
        let n = usize::try_from(n).ok()?;
        groups[..n].iter().copied().find(|&g| {
            Some(g) != own && std::os::unix::fs::fchown(file.as_file(), None, Some(g)).is_ok()
        })
    }

    /// What someone else does to a target between the plan and the rename keeps its hands off it.
    #[test]
    fn a_target_that_is_not_as_planned_is_not_replaced() {
        type Act = fn(&Path);
        let cases: [(&str, Act); 5] = [
            ("group", |_| {}),
            ("mode", |file| {
                fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap()
            }),
            ("hard link", |file| {
                fs::hard_link(file, file.with_extension("other")).unwrap()
            }),
            ("directory", |file| {
                fs::remove_file(file).unwrap();
                fs::create_dir(file).unwrap();
            }),
            ("link", |file| {
                fs::rename(file, file.with_extension("other")).unwrap();
                symlink(file.with_extension("other"), file).unwrap();
            }),
        ];
        for (name, act) in cases {
            let (_tmp, root, db) = setup();
            let dir = root.join("sub");
            fs::create_dir(&dir).unwrap();
            let file = dir.join("AGENTS.md");
            fs::write(&file, "mine").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
            let mut change = agents(&root);
            change.at = scope_guard(&held(&root), "sub/AGENTS.md").unwrap();
            change.before = Some(file_digest(b"mine"));
            change.mode = 0o644;
            change.gid = change.at.found.map(|f| f.gid);
            if name == "group" {
                // As planned for another group than the file has now.
                let Some(other) = other_group(change.gid) else {
                    let _ = io::stderr().write_all(b"NOT-RUN: no supplementary group\n");
                    continue;
                };
                change.gid = Some(other);
            }
            act(&file);
            let error = apply(&db, Scope::Project, &[change], TxnKind::Install, None);
            let error = error.expect_err(name);
            assert_eq!(error.code, ErrorCode::ConcurrentEdit, "{name}");
            if name != "directory" {
                assert_eq!(fs::read(&file).unwrap(), b"mine", "{name}");
            }
            assert!(db.pending().unwrap().is_empty(), "{name}");
        }
    }

    #[test]
    fn a_replaced_file_keeps_its_set_id_mode() {
        let (_tmp, root, db) = setup();
        let file = root.join("AGENTS.md");
        fs::write(&file, "mine").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o6750)).unwrap();
        let change = agents(&root);
        let mode = change.mode;
        apply(&db, Scope::Project, &[change], TxnKind::Install, None).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o7777, mode);
    }
}
