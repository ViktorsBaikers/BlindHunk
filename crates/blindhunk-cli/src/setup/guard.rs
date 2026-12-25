//! The scope guard: the only way to a target of an install (INV-002, INV-004).

use std::ffi::CString;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use blindhunk_repo::walk;

use super::registry;
use crate::cli::{CliError, ErrorCode};
use crate::render::cell;

pub(super) fn io_failed(what: &str, path: &Path, e: &io::Error) -> CliError {
    let path = cell(&path.display().to_string());
    CliError::new(
        ErrorCode::IoError,
        format!("cannot {what} `{path}`: {}", cell(&e.to_string())),
    )
}

/// A scope root, held open so that no other directory can take its identity: all of a transaction
/// happens below the same one (DEC-049).
#[derive(Debug)]
pub(super) struct ScopeRoot {
    pub path: PathBuf,
    held: File,
    /// Whether a `.git` file of the root is read, for the directory that it names.
    reads_git_file: bool,
}

fn open_dir(path: &Path) -> io::Result<File> {
    let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    OpenOptions::new().read(true).custom_flags(flags).open(path)
}

impl ScopeRoot {
    /// Holds the canonical directory `path`.
    pub fn hold(path: PathBuf) -> io::Result<Rc<Self>> {
        Self::held(path, true)
    }

    /// The same for a preview below a home, where `doctor` opens no file that is not a probe: a
    /// `.git` file of the root is not read, and no target behind a link is judged there (DEC-053).
    pub fn hold_leaving_git_file(path: PathBuf) -> io::Result<Rc<Self>> {
        Self::held(path, false)
    }

    fn held(path: PathBuf, reads_git_file: bool) -> io::Result<Rc<Self>> {
        let held = open_dir(&path)?;
        Ok(Rc::new(Self {
            path,
            held,
            reads_git_file,
        }))
    }

    /// A new handle of the root; `ESTALE` when another directory has its name now.
    pub fn open(&self) -> io::Result<OwnedFd> {
        let now = open_dir(&self.path)?;
        let (held, found) = (self.held.metadata()?, now.metadata()?);
        if (held.dev(), held.ino()) == (found.dev(), found.ino()) {
            Ok(now.into())
        } else {
            Err(io::Error::from_raw_os_error(libc::ESTALE))
        }
    }
}

/// An existing target.
#[derive(Clone, Copy, Debug)]
pub(super) struct Found {
    pub mode: u32,
    pub gid: u32,
}

/// A target that the scope guard let through.
#[derive(Debug)]
pub(super) struct Guarded {
    pub root: Rc<ScopeRoot>,
    /// The target as the registry names it, below `root`: what the journal and messages name.
    pub path: PathBuf,
    /// The real parent directories below `root`, links resolved; the last `missing` are not there.
    pub dirs: Vec<OsString>,
    pub missing: usize,
    pub name: OsString,
    pub found: Option<Found>,
}

impl Guarded {
    /// The real file below the root.
    fn below(&self) -> PathBuf {
        let mut path: PathBuf = self.dirs.iter().collect();
        path.push(&self.name);
        path
    }

    pub fn real_path(&self) -> PathBuf {
        self.root.path.join(self.below())
    }

    /// The real file below the root, as `walk::read_bytes` takes it.
    pub fn real(&self) -> Result<String, CliError> {
        let below = self.below().into_os_string().into_string();
        below.map_err(|_| io_failed("name", &self.path, &ErrorKind::InvalidData.into()))
    }
}

fn unsafe_path(path: &Path, why: &str) -> CliError {
    CliError::new(
        ErrorCode::UnsafePath,
        format!("`{}` {why}", cell(&path.display().to_string())),
    )
}

/// Why a target is refused, and the directory when it is one that stands in the way.
#[derive(Debug)]
pub(super) struct Refusal {
    /// Boxed, so that a refusal is small to pass.
    pub error: Box<CliError>,
    pub dir: Option<PathBuf>,
}

impl Refusal {
    fn of(dir: &Path, error: CliError) -> Self {
        Self {
            error: Box::new(error),
            dir: Some(dir.to_owned()),
        }
    }
}

impl From<CliError> for Refusal {
    fn from(error: CliError) -> Self {
        Self {
            error: Box::new(error),
            dir: None,
        }
    }
}

impl From<Refusal> for CliError {
    fn from(refusal: Refusal) -> Self {
        *refusal.error
    }
}

pub(super) fn denied(path: &Path, why: &str) -> CliError {
    CliError::new(
        ErrorCode::IoError,
        format!("`{}` {why}", cell(&path.display().to_string())),
    )
}

/// Refuses to write `bytes`, which would be more than [`walk::read_bytes`] takes.
pub(super) fn refuse_too_large(path: &Path, bytes: Option<&[u8]>) -> Result<(), CliError> {
    let over = |b: &[u8]| u64::try_from(b.len()).map_or(true, |len| len > walk::MAX_FILE_BYTES);
    if bytes.is_some_and(over) {
        let why = "would be larger than 16 MiB, so it could not be read again";
        return Err(denied(path, why));
    }
    Ok(())
}

/// The real directories above `rel` below the canonical `root`, how many of the last ones are
/// missing, and the file name. A linked directory counts where it leads, which must be inside.
pub(super) fn parents(
    root: &Path,
    rel: &str,
) -> Result<(Vec<OsString>, usize, OsString), CliError> {
    Ok(walk_down(root, rel)?)
}

fn walk_down(root: &Path, rel: &str) -> Result<(Vec<OsString>, usize, OsString), Refusal> {
    let mut parts: Vec<&str> = rel.split('/').collect();
    let name = parts.pop().unwrap_or_default();
    if parts
        .iter()
        .chain([&name])
        .any(|p| matches!(*p, "" | "." | ".."))
    {
        let error = unsafe_path(&root.join(rel), "is not a plain path below the root");
        return Err(error.into());
    }
    let mut real = root.to_owned();
    let mut missing = 0;
    for part in parts {
        let next = real.join(part);
        if missing > 0 {
            missing += 1;
            real = next;
            continue;
        }
        match std::fs::symlink_metadata(&next) {
            Ok(m) if m.is_symlink() => {
                let to = next.canonicalize();
                match to {
                    Ok(to) if to.starts_with(root) && to.is_dir() => real = to,
                    _ => {
                        let why =
                            "is a link that does not lead to a directory inside the scope root";
                        return Err(Refusal::of(&next, unsafe_path(&next, why)));
                    }
                }
            }
            Ok(m) if m.is_dir() => real = next,
            Ok(_) => return Err(Refusal::of(&next, denied(&next, "is not a directory"))),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                missing = 1;
                real = next;
            }
            Err(e) => return Err(Refusal::of(&real, io_failed("examine", &next, &e))),
        }
    }
    let below = real.strip_prefix(root).unwrap_or(Path::new(""));
    let dirs = below.iter().map(OsString::from).collect();
    Ok((dirs, missing, name.into()))
}

/// Whether the file has a POSIX access ACL, which a rename would drop.
#[cfg(target_os = "linux")]
pub(super) fn has_acl(path: &Path) -> io::Result<bool> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let name = c"system.posix_acl_access";
    // SAFETY: both strings are NUL-terminated; a size of 0 writes nothing.
    let size = unsafe { libc::lgetxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
    if size >= 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENODATA | libc::ENOTSUP) => Ok(false),
        _ => Err(error),
    }
}

/// POSIX ACLs are not extended attributes here.
#[cfg(not(target_os = "linux"))]
pub(super) fn has_acl(_: &Path) -> io::Result<bool> {
    Ok(false)
}

fn in_groups(gid: u32) -> bool {
    // SAFETY: `getegid` cannot fail.
    if gid == unsafe { libc::getegid() } {
        return true;
    }
    // SAFETY: a size of 0 writes nothing and gives the count.
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    let mut groups = vec![0; usize::try_from(count).unwrap_or(0)];
    // SAFETY: `groups` is writable for `count` IDs.
    let found = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
    groups.truncate(usize::try_from(found).unwrap_or(0));
    groups.contains(&gid)
}

/// The directories below `root` that no target lies in, by where they lead: the names alone say
/// nothing when one of them is a link, or `.git` a file that names the repository's directory.
/// One that holds `root` itself would refuse every target, and is left out.
fn kept_out(scope: &ScopeRoot) -> Vec<PathBuf> {
    let root = scope.path.as_path();
    let git = root.join(".git");
    // A file of git that names a directory.
    let line = |file: &Path| {
        let small = file
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= 4096);
        small.then(|| std::fs::read_to_string(file).ok()).flatten()
    };
    let named = scope
        .reads_git_file
        .then(|| line(&git))
        .flatten()
        .and_then(|text| Some(root.join(text.strip_prefix("gitdir:")?.trim())));
    // A linked worktree's directory names the shared repository directory in `commondir`.
    let common = named
        .as_ref()
        .and_then(|dir| Some(dir.join(line(&dir.join("commondir"))?.trim())));
    [".git", ".ssh", ".aws", ".config/gh"]
        .map(|name| root.join(name))
        .into_iter()
        .chain(named)
        .chain(common)
        .filter_map(|dir| dir.canonicalize().ok())
        .filter(|dir| !root.starts_with(dir))
        .collect()
}

/// Lets a target of `rel` below the canonical `root` be written only when it stays inside the
/// root, and replacing it takes nothing from anyone: no link, one name, no ACL, the user's own
/// file in a group of the user, and writable.
pub(super) fn scope_guard(root: &Rc<ScopeRoot>, rel: &str) -> Result<Guarded, CliError> {
    Ok(guard_target(root, rel)?)
}

/// [`scope_guard`], keeping the directory of a refusal.
pub(super) fn guard_target(root: &Rc<ScopeRoot>, rel: &str) -> Result<Guarded, Refusal> {
    guard(root, rel, 1)
}

/// [`scope_guard`] for a preview of a file that an interrupted publish left with its temporary
/// name too: it has two names until `repair` removes that one.
pub(super) fn guard_unpublished(root: &Rc<ScopeRoot>, rel: &str) -> Result<Guarded, CliError> {
    Ok(guard(root, rel, 2)?)
}

fn guard(root: &Rc<ScopeRoot>, rel: &str, names: u64) -> Result<Guarded, Refusal> {
    let (dirs, missing, name) = walk_down(&root.path, rel)?;
    let mut at = Guarded {
        root: Rc::clone(root),
        path: root.path.join(rel),
        dirs,
        missing,
        name,
        found: None,
    };
    if at.path.to_str().is_none() {
        return Err(denied(&at.path, "is not a UTF-8 path").into());
    }
    // Where a link leads counts, not the name the registry gives.
    let below = at.below();
    let git = below.iter().any(|part| part.eq_ignore_ascii_case(".git"));
    let real = at.real_path();
    if git
        || registry::is_denied(&below.to_string_lossy())
        || kept_out(root).iter().any(|dir| real.starts_with(dir))
    {
        let error = unsafe_path(&at.path, "leads into `.git` or to a credential path");
        return Err(error.into());
    }
    if at.missing > 0 {
        return Ok(at);
    }
    let meta = match std::fs::symlink_metadata(&real) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(at),
        Err(e) => {
            let error = io_failed("examine", &at.path, &e);
            let dir = real.parent().unwrap_or(&root.path);
            return Err(Refusal::of(dir, error));
        }
    };
    if !meta.is_file() {
        return Err(unsafe_path(&at.path, "is a link or not a regular file").into());
    }
    if meta.nlink() > names {
        return Err(unsafe_path(&at.path, "has more than one hard link").into());
    }
    if has_acl(&real).map_err(|e| io_failed("examine", &at.path, &e))? {
        return Err(unsafe_path(&at.path, "has an access control list").into());
    }
    // SAFETY: `geteuid` cannot fail.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(denied(&at.path, "is owned by another user").into());
    }
    if !in_groups(meta.gid()) {
        return Err(denied(&at.path, "belongs to a group that you are not in").into());
    }
    if meta.mode() & 0o200 == 0 {
        return Err(denied(&at.path, "is not writable by its owner").into());
    }
    at.found = Some(Found {
        mode: meta.mode() & 0o7777,
        gid: meta.gid(),
    });
    Ok(at)
}

/// Refuses a target that the plan writes when the apply could not: it opens every directory on
/// the way for reading, and makes a file beside the target, or a directory below the last one
/// that is there.
pub(super) fn refuse_unwritable(at: &Guarded) -> Result<(), Refusal> {
    let read = libc::R_OK | libc::X_OK;
    let mut dir = at.root.path.clone();
    may(&dir, read, "is not readable")?;
    for part in &at.dirs[..at.dirs.len() - at.missing] {
        dir.push(part);
        may(&dir, read, "is not readable")?;
    }
    may(&dir, libc::W_OK, "is not writable")
}

/// Refuses `dir`, as `why` says, unless this process may do `mode` with it.
fn may(dir: &Path, mode: libc::c_int, why: &str) -> Result<(), Refusal> {
    let examine = |e| Refusal::of(dir, io_failed("examine", dir, &e));
    let path = CString::new(dir.as_os_str().as_bytes()).map_err(|e| examine(e.into()))?;
    // SAFETY: the path is NUL-terminated.
    let rc = unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), mode, libc::AT_EACCESS) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EACCES | libc::EPERM | libc::EROFS) => Err(Refusal::of(dir, denied(dir, why))),
        _ => Err(examine(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::setup::journal::{Change, write_file};
    #[cfg(target_os = "linux")]
    use blindhunk_repo::identity::file_digest;
    use std::ffi::CString;
    use std::ffi::OsStr;
    use std::fs;
    use std::io::Write as _;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    /// Sets the extended attribute `name` to a POSIX ACL with a named user; false where the file
    /// system has no ACLs.
    #[cfg(target_os = "linux")]
    fn set_acl(path: &Path, name: &std::ffi::CStr) -> bool {
        let mut acl = 2u32.to_le_bytes().to_vec();
        // The owner, user 1, the group, the mask and the others.
        let none = u32::MAX;
        for (tag, perm, id) in [
            (1u16, 6u16, none),
            (2, 6, 1u32),
            (4, 4, none),
            (16, 6, none),
            (32, 4, none),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: both strings are NUL-terminated and `acl` is readable for its length.
        let rc = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        if rc != 0 {
            // `EINVAL`: the named user has no mapping in this user namespace.
            let error = io::Error::last_os_error();
            let code = error.raw_os_error();
            assert!(
                matches!(code, Some(libc::ENOTSUP | libc::EINVAL)),
                "{error}"
            );
        }
        rc == 0
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn acl_xattr_is_unsafe_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let held = ScopeRoot::hold(root.clone()).unwrap();
        let file = root.join("AGENTS.md");
        fs::write(&file, "x").unwrap();
        assert!(scope_guard(&held, "AGENTS.md").unwrap().found.is_some());
        if !set_acl(&file, c"system.posix_acl_access") {
            let _ = io::stderr().write_all(b"NOT-RUN: no POSIX ACL with user 1 can be set here\n");
            return;
        }
        let error = scope_guard(&held, "AGENTS.md").unwrap_err();
        assert_eq!(error.code, ErrorCode::UnsafePath);
        assert!(
            error.message.contains("access control list"),
            "{}",
            error.message
        );

        // A default ACL of the directory must not reach the file that replaces one without.
        fs::remove_file(&file).unwrap();
        fs::write(&file, "x").unwrap();
        assert!(set_acl(&root, c"system.posix_acl_default"));
        let at = scope_guard(&held, "AGENTS.md").unwrap();
        let change = Change {
            before: Some(file_digest(b"x")),
            bytes: Some(b"y".to_vec()),
            mode: at.found.unwrap().mode,
            gid: at.found.map(|f| f.gid),
            dir_mode: 0o755,
            blocks: Vec::new(),
            at,
        };
        assert!(write_file(&change, ".t", None).is_ok());
        assert_eq!(fs::read(&file).unwrap(), b"y");
        assert!(!has_acl(&file).unwrap());

        // Nor a file it creates: the next install would refuse it.
        let at = scope_guard(&held, "new.md").unwrap();
        let change = Change {
            before: None,
            bytes: Some(b"y".to_vec()),
            mode: 0o644,
            gid: None,
            dir_mode: 0o755,
            blocks: Vec::new(),
            at,
        };
        assert!(write_file(&change, ".n", None).is_ok());
        assert!(scope_guard(&held, "new.md").is_ok());
    }

    #[test]
    fn a_target_that_is_no_plain_file_in_a_plain_directory_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("root");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("directory")).unwrap();
        fs::write(root.join("file"), "x").unwrap();
        symlink("file", root.join("to-file")).unwrap();
        let fifo = CString::new(root.join("fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let held = ScopeRoot::hold(root.clone()).unwrap();
        for (rel, code) in [
            ("directory", ErrorCode::UnsafePath),
            ("fifo", ErrorCode::UnsafePath),
            ("file/x", ErrorCode::IoError),
            ("to-file/x", ErrorCode::UnsafePath),
            ("../x", ErrorCode::UnsafePath),
            ("a//b", ErrorCode::UnsafePath),
            ("./x", ErrorCode::UnsafePath),
            ("", ErrorCode::UnsafePath),
        ] {
            assert_eq!(scope_guard(&held, rel).unwrap_err().code, code, "{rel}");
        }
        // Not left for the open to report.
        let error = scope_guard(&held, "file/x").unwrap_err();
        assert!(
            error.message.contains("is not a directory"),
            "{}",
            error.message
        );
        let odd = root.join(OsStr::from_bytes(b"odd\xff"));
        if fs::create_dir(&odd).is_err() {
            let _ = io::stderr().write_all(b"NOT-RUN: the file system takes only UTF-8 names\n");
            return;
        }
        let held = ScopeRoot::hold(odd).unwrap();
        let error = scope_guard(&held, "x").unwrap_err();
        assert_eq!(error.code, ErrorCode::IoError);
        assert!(error.message.contains("UTF-8"), "{}", error.message);
    }
}
