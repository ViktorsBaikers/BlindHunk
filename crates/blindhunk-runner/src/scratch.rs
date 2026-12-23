//! Private scratch directories: a `bh-work-` directory with a guarded input import, guarded
//! artifact collection, a usage walk and removal. Nothing here follows a symlink, and nothing
//! that removes or changes modes crosses a mount point.

use crate::oci::tar::{OVER_BYTES, OVER_COUNT};
use crate::outcome::{Artifact, Cap, Skipped};
use crate::plan::{Caps, Input};
use std::ffi::{CStr, CString};
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Owner only: 0700 everywhere.
    Private,
    /// A container user reads it: 0711 parent, 0755 dirs, 0644 files (0755 when executable).
    ContainerReadable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub bytes: u64,
    pub files: u64,
    /// The length of the biggest single file seen.
    pub largest: u64,
    /// The tree is deeper than [`MAX_DEPTH`] and the walk stopped there.
    pub deep: bool,
}

/// Why a collected artifact was refused: a cap, or a guard with its reason.
enum Reject {
    Cap(Cap),
    Reason(String),
}

impl From<String> for Reject {
    fn from(reason: String) -> Self {
        Self::Reason(reason)
    }
}

impl From<&str> for Reject {
    fn from(reason: &str) -> Self {
        Self::Reason(reason.into())
    }
}

pub struct Scratch {
    dir: tempfile::TempDir,
    mode: Mode,
}

/// True when every component is a plain name: no `..`, no root, no prefix.
pub fn clean_rel(rel: &Path) -> bool {
    rel.components().all(|c| matches!(c, Component::Normal(_)))
}

fn errno_reason(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::ELOOP) => "symlink".into(),
        Some(libc::ENOTDIR) => "path crosses a non-directory or symlink".into(),
        _ => e.to_string(),
    }
}

impl Scratch {
    /// A new `bh-work-` directory under `root` holding an empty `work` directory.
    pub fn create(root: &Path, mode: Mode) -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("bh-work-")
            .tempdir_in(root)?;
        // Closed to other users; the daemon mounts what is below it, whoever reads it there.
        std::fs::set_permissions(dir.path(), Permissions::from_mode(0o700))?;
        let mut scratch = Self { dir, mode };
        // Its own removal would cross a mount that `remove_tree` refused to.
        scratch.dir.disable_cleanup(true);
        scratch.mkdirs(Path::new("work"))?;
        Ok(scratch)
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Removes the directory and says what kept it; dropping does the same silently.
    pub fn remove(&self) -> io::Result<()> {
        remove_tree(self.path())
    }

    pub fn work(&self) -> PathBuf {
        self.path().join("work")
    }

    fn dir_mode(&self) -> u32 {
        if self.mode == Mode::Private {
            0o700
        } else {
            0o755
        }
    }

    /// Creates `rel` (relative to the scratch root) and every missing parent with the mode's
    /// directory permissions, whatever the umask.
    pub fn mkdirs(&self, rel: &Path) -> io::Result<()> {
        if !clean_rel(rel) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut path = self.path().to_path_buf();
        for part in rel.components() {
            path.push(part);
            match DirBuilder::new().mode(self.dir_mode()).create(&path) {
                Ok(()) => std::fs::set_permissions(&path, Permissions::from_mode(self.dir_mode()))?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Copies each regular input file into `work`; the ones the guards refuse are returned.
    pub fn import(&self, inputs: &[Input]) -> Vec<Skipped> {
        inputs
            .iter()
            .filter_map(|input| {
                let reason = self.import_one(input).err()?;
                Some(Skipped {
                    rel: input.rel.clone(),
                    reason,
                })
            })
            .collect()
    }

    fn import_one(&self, input: &Input) -> Result<(), String> {
        if !clean_rel(&input.rel) {
            return Err("path leaves the work directory".into());
        }
        let mut source = open_source(input).map_err(|e| errno_reason(&e))?;
        let meta = source.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err("not a regular file".into());
        }
        let rel = Path::new("work").join(&input.rel);
        if let Some(parent) = rel.parent() {
            self.mkdirs(parent).map_err(|e| e.to_string())?;
        }
        let mode = match (self.mode, meta.mode() & 0o111 != 0) {
            (Mode::Private, false) => 0o600,
            (Mode::Private, true) => 0o700,
            (Mode::ContainerReadable, false) => 0o644,
            (Mode::ContainerReadable, true) => 0o755,
        };
        // `create_new` never follows a symlink and refuses an existing name.
        let mut dest = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.path().join(&rel))
            .map_err(|e| e.to_string())?;
        io::copy(&mut source, &mut dest).map_err(|e| e.to_string())?;
        dest.set_permissions(Permissions::from_mode(mode))
            .map_err(|e| e.to_string())
    }

    /// Reads each named file under `work`, walking with `O_NOFOLLOW` so a child-made symlink is
    /// refused at any depth. A missing file is simply absent; a refused one is returned with why.
    /// The third value is the first artifact cap a file ran into, if any.
    pub fn collect(
        &self,
        rels: &[PathBuf],
        caps: &Caps,
    ) -> (Vec<Artifact>, Vec<Skipped>, Option<Cap>) {
        let (mut artifacts, mut refused, mut capped) = (Vec::new(), Vec::new(), None);
        let mut total = 0u64;
        for rel in rels {
            match self.collect_one(rel, caps, artifacts.len() as u64, total) {
                Ok(Some(bytes)) => {
                    total += bytes.len() as u64;
                    artifacts.push(Artifact {
                        rel: rel.clone(),
                        bytes,
                    });
                }
                Ok(None) => {}
                Err(reject) => {
                    let reason = match reject {
                        Reject::Cap(cap) => {
                            capped = capped.or(Some(cap));
                            match cap {
                                Cap::ArtifactCount => OVER_COUNT,
                                _ => OVER_BYTES,
                            }
                            .into()
                        }
                        Reject::Reason(reason) => reason,
                    };
                    refused.push(Skipped {
                        rel: rel.clone(),
                        reason,
                    });
                }
            }
        }
        (artifacts, refused, capped)
    }

    fn collect_one(
        &self,
        rel: &Path,
        caps: &Caps,
        count: u64,
        total: u64,
    ) -> Result<Option<Vec<u8>>, Reject> {
        if !clean_rel(rel) || rel.as_os_str().is_empty() {
            return Err("path leaves the work directory".into());
        }
        let file = match self.open_nofollow(rel) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(errno_reason(&e).into()),
        };
        if !file.metadata().map_err(|e| e.to_string())?.is_file() {
            return Err("not a regular file".into());
        }
        if count >= caps.artifact_count {
            return Err(Reject::Cap(Cap::ArtifactCount));
        }
        let room = caps.artifact_bytes.saturating_sub(total);
        let mut bytes = Vec::new();
        file.take(room.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > room {
            return Err(Reject::Cap(Cap::ArtifactBytes));
        }
        Ok(Some(bytes))
    }

    /// Opens `work/<rel>` one component at a time with `openat` and `O_NOFOLLOW`.
    fn open_nofollow(&self, rel: &Path) -> io::Result<File> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY;
        let work = openat_nofollow(self.open_root()?.as_raw_fd(), b"work", flags)?;
        open_below(work, rel, libc::O_RDONLY)
    }

    /// Opens the scratch root itself, without following a symlink.
    fn open_root(&self) -> io::Result<OwnedFd> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY;
        openat_nofollow(libc::AT_FDCWD, self.path().as_os_str().as_bytes(), flags)
    }

    /// Entries and bytes under the scratch directory, never following a symlink: every entry
    /// that is not a directory adds its length to `bytes`, and every entry, directories included,
    /// adds one to `files` (a directory bomb costs inodes too). Counting stops as soon as bytes
    /// pass `max_bytes` or files pass `max_files`, so one walk never visits more than
    /// `max_files + 1` entries, and it never goes deeper than [`MAX_DEPTH`] levels: a tree that
    /// deep stops the walk with `deep` set: with no cap exceeded, the run cannot be measured. This is the
    /// poll-time walk: whatever it cannot read or finds changed under it (permissions, a
    /// vanished entry, a directory swapped for a symlink) is skipped and counts as under the
    /// caps. See [`Scratch::usage_exact`] for the final one.
    pub fn usage_within(&self, max_bytes: u64, max_files: u64) -> Usage {
        self.walk(max_bytes, max_files, false)
            .expect("a lenient walk never fails")
    }

    /// The same walk run after the tree is dead and [`Scratch::open_up`] ran: only a vanished or
    /// swapped entry is skipped; anything else it cannot read, or a scratch root it cannot open,
    /// is an error naming the path, because then the caps cannot be checked.
    pub fn usage_exact(&self, max_bytes: u64, max_files: u64) -> io::Result<Usage> {
        self.walk(max_bytes, max_files, true)
    }

    /// Everything under the scratch directory.
    #[cfg(test)]
    fn usage(&self) -> io::Result<Usage> {
        self.usage_exact(u64::MAX, u64::MAX)
    }

    /// Makes the directories owner-accessible again, down to [`MAX_DEPTH`] levels (the walks stop
    /// there), so a final walk can read what a child shut. It works on open descriptors only:
    /// every directory is opened relative to its parent without following a symlink and changed
    /// through that descriptor, so nothing outside the scratch can be touched. Run it once, when
    /// the tree is dead.
    pub fn open_up(&self) {
        let Ok(root) = open_root(self.path()) else {
            return;
        };
        let mut stack = vec![root];
        while let Some(dir) = stack.last() {
            let fd = dir.fd();
            match dir.next() {
                Next::End => {
                    stack.pop();
                }
                Next::Entry(entry) if entry.is_dir() && stack.len() <= MAX_DEPTH => {
                    if let Ok(child) = open_dir_at(fd, &entry.name, true) {
                        stack.push(child);
                    }
                }
                Next::Entry(_) | Next::Unstatable(..) => {}
            }
        }
    }

    fn root_name(&self) -> CString {
        CString::new(self.path().as_os_str().as_bytes()).unwrap_or_default()
    }

    fn walk(&self, max_bytes: u64, max_files: u64, strict: bool) -> io::Result<Usage> {
        let mut usage = Usage {
            bytes: 0,
            files: 0,
            largest: 0,
            deep: false,
        };
        let gone = |e: &io::Error| {
            matches!(
                e.raw_os_error(),
                Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
            )
        };
        let unreadable = |path: &Path, e: io::Error| {
            io::Error::new(e.kind(), format!("cannot read {}: {e}", path.display()))
        };
        let root = match open_dir_at(libc::AT_FDCWD, &self.root_name(), false) {
            Ok(root) => root,
            Err(e) if strict => return Err(unreadable(self.path(), e)),
            Err(_) => return Ok(usage),
        };
        // The open directories from the root down, each with its name in its parent.
        let mut stack = vec![(root, PathBuf::new())];
        let here = |stack: &[(Dir, PathBuf)]| {
            stack
                .iter()
                .fold(self.path().to_path_buf(), |path, (_, name)| path.join(name))
        };
        while let Some((dir, _)) = stack.last() {
            let fd = dir.fd();
            match dir.next() {
                Next::End => {
                    stack.pop();
                }
                Next::Unstatable(name, e) => {
                    if strict && !gone(&e) {
                        return Err(unreadable(&here(&stack).join(path_of(&name)), e));
                    }
                }
                Next::Entry(entry) => {
                    usage.files = usage.files.saturating_add(1);
                    if entry.is_dir() {
                        if stack.len() > MAX_DEPTH {
                            usage.deep = true;
                            return Ok(usage);
                        }
                        match open_dir_at(fd, &entry.name, false) {
                            Ok(child) => stack.push((child, path_of(&entry.name))),
                            Err(e) if strict && !gone(&e) => {
                                return Err(unreadable(
                                    &here(&stack).join(path_of(&entry.name)),
                                    e,
                                ));
                            }
                            Err(_) => {}
                        }
                    } else {
                        usage.bytes = usage.bytes.saturating_add(entry.size);
                        usage.largest = usage.largest.max(entry.size);
                    }
                    if usage.bytes > max_bytes || usage.files > max_files {
                        return Ok(usage);
                    }
                }
            }
        }
        Ok(usage)
    }
}

/// How many levels of directories below the scratch root the walks and the removal keep open at
/// once. The walks stop at a deeper tree, which leaves the run unmeasured, and the removal moves what
/// is deeper up to the root first, so descriptors and stack stay bounded whatever a child builds.
pub const MAX_DEPTH: usize = 128;

fn path_of(name: &CStr) -> PathBuf {
    PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()))
}

/// An open directory stream, closed on drop.
struct Dir(*mut libc::DIR);

impl Drop for Dir {
    fn drop(&mut self) {
        // SAFETY: the stream came from a successful `fdopendir` and is closed exactly once.
        unsafe { libc::closedir(self.0) };
    }
}

/// An entry of a directory other than `.` and `..`, from `fstatat` without following a symlink.
struct Entry {
    name: CString,
    mode: libc::mode_t,
    size: u64,
}

impl Entry {
    fn is_dir(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }
}

enum Next {
    Entry(Entry),
    /// The entry's name, and why it could not be examined.
    Unstatable(CString, io::Error),
    End,
}

impl Dir {
    fn from_fd(fd: OwnedFd) -> io::Result<Self> {
        let raw = fd.into_raw_fd();
        // SAFETY: `raw` is an open directory descriptor; on success `fdopendir` owns it.
        let handle = unsafe { libc::fdopendir(raw) };
        if handle.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed, so `raw` is still ours to close.
            unsafe { libc::close(raw) };
            return Err(e);
        }
        Ok(Self(handle))
    }

    fn fd(&self) -> libc::c_int {
        // SAFETY: `self.0` is an open directory stream.
        unsafe { libc::dirfd(self.0) }
    }

    fn next(&self) -> Next {
        loop {
            // SAFETY: `self.0` is an open directory stream owned by this value.
            let entry = unsafe { libc::readdir(self.0) };
            if entry.is_null() {
                return Next::End;
            }
            // SAFETY: `d_name` is a NUL-terminated name inside the live entry.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_owned();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            // SAFETY: `stat` is plain data; an all-zero value is valid for `fstatat` to fill.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: the stream's descriptor is open, `name` is NUL-terminated, `st` is valid.
            let rc = unsafe {
                libc::fstatat(self.fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW)
            };
            if rc != 0 {
                return Next::Unstatable(name, io::Error::last_os_error());
            }
            return Next::Entry(Entry {
                name,
                mode: st.st_mode,
                size: u64::try_from(st.st_size).unwrap_or(0),
            });
        }
    }
}

/// Access for a directory that is only searched, so one the user may enter but not list will do.
#[cfg(target_os = "linux")]
const SEARCH: libc::c_int = libc::O_PATH;
#[cfg(not(target_os = "linux"))]
const SEARCH: libc::c_int = libc::O_RDONLY;

/// Opens the file at `rel` below `dir` one component at a time, following no symlink; the
/// directories on the way are opened with `access`.
fn open_below(mut dir: OwnedFd, rel: &Path, access: libc::c_int) -> io::Result<File> {
    let parts: Vec<&[u8]> = rel.components().map(|c| c.as_os_str().as_bytes()).collect();
    let (last, parents) = parts.split_last().ok_or(io::ErrorKind::InvalidInput)?;
    for part in parents {
        dir = openat_nofollow(dir.as_raw_fd(), part, access | libc::O_DIRECTORY)?;
    }
    openat_nofollow(dir.as_raw_fd(), last, libc::O_RDONLY | libc::O_NONBLOCK).map(File::from)
}

/// Opens an input's source, following no symlink below its snapshot root.
fn open_source(input: &Input) -> io::Result<File> {
    let below = input.source.strip_prefix(&input.root).ok();
    let below = below.filter(|rel| clean_rel(rel)).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "not below its snapshot root")
    })?;
    // The way to the root is the caller's, symlinks and all.
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(SEARCH | libc::O_DIRECTORY)
        .open(&input.root)?;
    open_below(root.into(), below, SEARCH)
}

/// `openat(dirfd, name, flags)` that never follows a symlink and closes on exec.
fn openat_nofollow(dirfd: libc::c_int, name: &[u8], flags: libc::c_int) -> io::Result<OwnedFd> {
    let name = CString::new(name).map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: `name` is NUL-terminated and outlives the call; `dirfd` is open or AT_FDCWD.
    let fd = unsafe {
        libc::openat(
            dirfd,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `openat_nofollow` that fails with `EXDEV` on a mount point (`openat2`, `RESOLVE_NO_XDEV`).
/// Where the kernel or its sandbox lacks the call, the mount ids of the directory and its parent
/// are compared instead, and an id that cannot be read counts as another mount.
#[cfg(target_os = "linux")]
fn openat_same_mount(dirfd: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: `open_how` is plain data, and zero is valid for the fields not set here.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_NOFOLLOW | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_XDEV;
    // SAFETY: `name` is NUL-terminated, `how` is valid for the size passed, `dirfd` is open.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dirfd,
            name.as_ptr(),
            &how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd >= 0 {
        // SAFETY: `fd` is a fresh descriptor that nothing else owns.
        return Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) });
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENOSYS | libc::EPERM) => {
            let fd = openat_nofollow(dirfd, name.to_bytes(), flags)?;
            match (mount_id(fd.as_raw_fd()), mount_id(dirfd)) {
                (Some(child), Some(parent)) if child == parent => Ok(fd),
                _ => Err(io::Error::from_raw_os_error(libc::EXDEV)),
            }
        }
        _ => Err(e),
    }
}

#[cfg(target_os = "linux")]
fn mount_id(fd: libc::c_int) -> Option<u64> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).ok()?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
}

#[cfg(not(target_os = "linux"))]
fn openat_same_mount(dirfd: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    openat_nofollow(dirfd, name.to_bytes(), flags)
}

/// Opens the directory `name` of `parent` without following a symlink. With `fix`, the directory
/// must be on the same mount, one without read permission is first made accessible, and every
/// directory opened gets mode 0700, both through the descriptor, never through a path.
fn open_dir_at(parent: libc::c_int, name: &CStr, fix: bool) -> io::Result<Dir> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY;
    if !fix {
        return Dir::from_fd(openat_nofollow(parent, name.to_bytes(), flags)?);
    }
    let fd = match openat_same_mount(parent, name, flags) {
        Err(e) if e.raw_os_error() == Some(libc::EACCES) => {
            make_openable(parent, name)?;
            openat_same_mount(parent, name, flags)?
        }
        opened => opened?,
    };
    // SAFETY: `fd` is an open descriptor; a failure leaves the mode as it was.
    unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) };
    Dir::from_fd(fd)
}

/// `open_dir_at` with `fix` for a whole path: only its last component must not be a mount point,
/// as the path to it may well cross some.
fn open_root(path: &Path) -> io::Result<Dir> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let parent = CString::new(parent.as_os_str().as_bytes())?;
    let name = CString::new(name.as_bytes())?;
    // Only searched, so a temp root the user may enter but not list will do.
    let flags = SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: `parent` is NUL-terminated.
    let fd = unsafe { libc::open(parent.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor that nothing else owns.
    let parent = unsafe { OwnedFd::from_raw_fd(fd) };
    open_dir_at(parent.as_raw_fd(), &name, true)
}

/// Gives the directory `name` of `parent` owner access although it cannot be opened for reading.
/// It is pinned with `O_PATH | O_NOFOLLOW`, confirmed to be a directory by `fstat`, and changed
/// through `/proc/self/fd`, so a symlink swapped in meanwhile is never followed.
#[cfg(target_os = "linux")]
fn make_openable(parent: libc::c_int, name: &CStr) -> io::Result<()> {
    let pinned = openat_same_mount(parent, name, libc::O_PATH)?;
    // SAFETY: `stat` is plain data and `fstat` fills it from an open descriptor.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `pinned` is open and `st` is valid for writes.
    if unsafe { libc::fstat(pinned.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    let link = CString::new(format!("/proc/self/fd/{}", pinned.as_raw_fd()))
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: `link` is NUL-terminated and names the pinned directory.
    if unsafe { libc::chmod(link.as_ptr(), 0o700) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Without `O_PATH`: `fchmodat` with `AT_SYMLINK_NOFOLLOW` after a no-follow `fstatat` check.
#[cfg(not(target_os = "linux"))]
fn make_openable(parent: libc::c_int, name: &CStr) -> io::Result<()> {
    // SAFETY: `stat` is plain data and `fstatat` fills it.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `name` is NUL-terminated, `st` is valid for writes.
    let rc = unsafe { libc::fstatat(parent, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    // SAFETY: `name` is NUL-terminated; the flag stops a symlink from being followed.
    if unsafe { libc::fchmodat(parent, name.as_ptr(), 0o700, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The first mount point at or under `dir` in the text of a `mountinfo` file.
fn mounted_under(mountinfo: &[u8], dir: &Path) -> Option<PathBuf> {
    mountinfo.split(|b| *b == b'\n').find_map(|line| {
        let point = line.split(|b| *b == b' ').nth(4)?;
        // Space, tab, newline and backslash are written as `\ooo`.
        let mut plain = Vec::with_capacity(point.len());
        let mut rest = point;
        while let Some((&byte, tail)) = rest.split_first() {
            let octal = tail
                .get(..3)
                .filter(|_| byte == b'\\')
                .and_then(|digits| u8::from_str_radix(std::str::from_utf8(digits).ok()?, 8).ok());
            plain.push(octal.unwrap_or(byte));
            rest = &tail[if octal.is_some() { 3 } else { 0 }..];
        }
        let point = PathBuf::from(std::ffi::OsStr::from_bytes(&plain));
        point.starts_with(dir).then_some(point)
    })
}

#[cfg(target_os = "linux")]
fn mount_table() -> io::Result<Vec<u8>> {
    std::fs::read("/proc/self/mountinfo")
}

/// No mount table to read here.
#[cfg(not(target_os = "linux"))]
fn mount_table() -> io::Result<Vec<u8>> {
    Ok(Vec::new())
}

/// Removes `path` and everything under it without recursion, without following a symlink and
/// with a bounded number of descriptors. A directory that would sit deeper than [`MAX_DEPTH`]
/// is first renamed up into the root, and the moved trees are emptied from there, one after the
/// other, so any depth ends in the same few levels. A symlink or file put in the directory's
/// place is removed as itself.
///
/// Nothing is removed when the mount table lists a mount at or under `path` or cannot be read,
/// and a mount that appears during the walk is not entered. An error says what is left.
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    remove_tree_checked(path, mount_table())
}

fn remove_tree_checked(path: &Path, mounts: io::Result<Vec<u8>>) -> io::Result<()> {
    let gone = |e: io::Error| match e.kind() {
        io::ErrorKind::NotFound => Ok(()),
        _ => Err(e),
    };
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return std::fs::remove_file(path).or_else(gone),
        Err(e) => return gone(e),
    }
    let mounts = mounts.map_err(|e| {
        io::Error::other(format!(
            "cannot read the mount table, so nothing under {} was removed: {e}",
            path.display()
        ))
    })?;
    // The table holds resolved paths.
    if let Some(point) = mounted_under(&mounts, &path.canonicalize()?) {
        return Err(io::Error::other(format!(
            "a mount at {} keeps {}: nothing was removed; unmount it and delete the directory",
            point.display(),
            path.display()
        )));
    }
    let crossed = |e: io::Error| {
        io::Error::new(
            e.kind(),
            format!("cannot remove all of {}: {e}", path.display()),
        )
    };
    let root = open_root(path).map_err(crossed)?;
    // SAFETY: `dup` of an open descriptor; the copy stays open while the root stream is closed.
    let anchor = unsafe { libc::dup(root.fd()) };
    if anchor < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `anchor` is a fresh descriptor that nothing else owns.
    let anchor = unsafe { OwnedFd::from_raw_fd(anchor) };
    let mut moved: Vec<CString> = Vec::new();
    let mut count = 0u64;
    empty(root, anchor.as_raw_fd(), &mut moved, &mut count).map_err(crossed)?;
    while let Some(name) = moved.pop() {
        if let Ok(dir) = open_dir_at(anchor.as_raw_fd(), &name, true) {
            empty(dir, anchor.as_raw_fd(), &mut moved, &mut count).map_err(crossed)?;
            // SAFETY: `name` is NUL-terminated and `anchor` is open.
            unsafe { libc::unlinkat(anchor.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
        }
    }
    drop(anchor);
    std::fs::remove_dir(path).or_else(gone).map_err(crossed)
}

/// Staging names tried per over-deep directory before it is left where it is.
const STAGING_TRIES: usize = 64;

/// True when `rename` failed because the target name is held, by anything.
fn is_taken(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EEXIST | libc::ENOTEMPTY | libc::ENOTDIR | libc::EISDIR)
    )
}

/// Renames `from` to `to` without ever replacing an existing entry: `RENAME_NOREPLACE` on Linux,
/// and an existence check first where that is not available (the owner is gone by then, so
/// nothing races it).
fn rename_new(
    from_dir: libc::c_int,
    from: &CStr,
    to_dir: libc::c_int,
    to: &CStr,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: both names are NUL-terminated and both directories are open.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                from_dir,
                from.as_ptr(),
                to_dir,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) {
            return Err(e);
        }
    }
    // SAFETY: `stat` is plain data, for which all zeroes is a valid value.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: the name is NUL-terminated and `st` outlives the call.
    let seen = unsafe { libc::fstatat(to_dir, to.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if seen == 0 {
        return Err(io::Error::from_raw_os_error(libc::EEXIST));
    }
    // SAFETY: both names are NUL-terminated and both directories are open.
    if unsafe { libc::renameat(from_dir, from.as_ptr(), to_dir, to.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Deletes everything inside `top`, not `top` itself. Directories deeper than [`MAX_DEPTH`] are
/// renamed into `anchor` (the root of the tree, on the same filesystem) and listed in `moved`.
/// Stops with `EXDEV` at a mount point; anything else that cannot go is left for the caller's
/// `rmdir` to report.
fn empty(
    top: Dir,
    anchor: libc::c_int,
    moved: &mut Vec<CString>,
    count: &mut u64,
) -> io::Result<()> {
    let mounted = |e: &io::Error| e.raw_os_error() == Some(libc::EXDEV);
    let mut stack = vec![(top, CString::default())];
    while let Some((dir, _)) = stack.last() {
        let fd = dir.fd();
        match dir.next() {
            Next::End => {
                let (_, name) = stack.pop().expect("the stream was just read");
                if let Some((parent, _)) = stack.last() {
                    // SAFETY: `name` is NUL-terminated and the parent stream is open.
                    unsafe { libc::unlinkat(parent.fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
                }
            }
            Next::Unstatable(name, _) => {
                // SAFETY: `name` is NUL-terminated and `fd` is open.
                unsafe { libc::unlinkat(fd, name.as_ptr(), 0) };
            }
            Next::Entry(entry) if !entry.is_dir() => {
                // SAFETY: as above.
                unsafe { libc::unlinkat(fd, entry.name.as_ptr(), 0) };
            }
            Next::Entry(entry) if stack.len() > MAX_DEPTH => {
                // Opening it first gives it owner access, which renaming a directory to another
                // parent needs.
                let opened = open_dir_at(fd, &entry.name, true);
                if let Err(e) = &opened
                    && mounted(e)
                {
                    return opened.map(drop);
                }
                if opened.is_ok() {
                    // The names are guessable, so a child may have taken some: the next one is
                    // tried, a bounded number of times, and nothing existing is replaced.
                    for _ in 0..STAGING_TRIES {
                        *count += 1;
                        let up = CString::new(format!(".bh-deep-{}-{count}", std::process::id()))
                            .unwrap_or_default();
                        match rename_new(fd, &entry.name, anchor, &up) {
                            Ok(()) => {
                                moved.push(up);
                                break;
                            }
                            Err(e) if is_taken(&e) => {}
                            Err(_) => break,
                        }
                    }
                }
            }
            Next::Entry(entry) => match open_dir_at(fd, &entry.name, true) {
                Ok(child) => stack.push((child, entry.name)),
                Err(e) if mounted(&e) => return Err(e),
                Err(_) => {}
            },
        }
    }
    Ok(())
}

impl Drop for Scratch {
    /// Removal never follows a symlink and does not recurse: a child that chmods its
    /// directories shut, or builds them very deep, cannot keep the scratch alive or overflow
    /// the stack.
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_symlinked_parent_of_an_input_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("root"), tmp.path().join("outside"));
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(root.join("a/b/in"), "fine").unwrap();
        std::fs::write(outside.join("secret"), "secret").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let scratch = Scratch::create(tmp.path(), Mode::Private).unwrap();
        let input = |rel: &str| Input {
            rel: rel.into(),
            root: root.clone(),
            source: root.join(rel),
        };
        let renamed = Input {
            rel: "a.py".into(),
            ..input("link/secret")
        };
        let outsider = Input {
            rel: "out".into(),
            root: root.clone(),
            source: outside.join("secret"),
        };
        let skipped = scratch.import(&[input("a/b/in"), input("link/secret"), renamed, outsider]);
        let refused: Vec<_> = skipped.iter().map(|s| s.rel.to_str().unwrap()).collect();
        assert_eq!(refused, ["link/secret", "a.py", "out"]);
        let said = |n: usize, why: &str| skipped[n].reason.contains(why);
        assert!(said(0, "symlink") && said(1, "symlink"), "{skipped:?}");
        assert!(said(2, "not below its snapshot root"), "{skipped:?}");
        let copied = std::fs::read_to_string(scratch.path().join("work/a/b/in"));
        assert_eq!(copied.unwrap(), "fine");
        assert!(!scratch.path().join("work/link").exists());
    }

    #[test]
    fn a_listed_or_unreadable_mount_table_removes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let tree = root.join("a tree");
        std::fs::create_dir_all(tree.join("deep\\er")).unwrap();
        std::fs::write(tree.join("keep"), "x").unwrap();
        let line = |point: &Path| {
            let point = point.to_str().unwrap();
            let point = point.replace('\\', "\\134").replace(' ', "\\040");
            format!("36 35 0:1 / {point} rw shared:1 - tmpfs none rw\n").into_bytes()
        };
        for mounted in [tree.clone(), tree.join("deep\\er")] {
            let e = remove_tree_checked(&tree, Ok(line(&mounted))).unwrap_err();
            assert!(e.to_string().contains("mount"), "{e}");
        }
        let unreadable = Err(io::ErrorKind::PermissionDenied.into());
        assert!(remove_tree_checked(&tree, unreadable).is_err());
        assert!(tree.join("keep").exists());
        // A sibling that merely shares the prefix, and the parent, are not under it.
        let other = [line(&root.join("a tree2")), line(&root)].concat();
        remove_tree_checked(&tree, Ok(other)).unwrap();
        assert!(!tree.exists());
    }

    /// Makes this thread, and what it spawns, see a system call fail: a sandbox or an older kernel.
    #[cfg(target_os = "linux")]
    fn refuse(call: libc::c_long, errno: libc::c_int) {
        let stmt = |code: u32, k: u32, jf: u8| libc::sock_filter {
            code: code as u16,
            jt: 0,
            jf,
            k,
        };
        let mut filter = [
            stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
            stmt(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, call as u32, 1),
            stmt(
                libc::BPF_RET | libc::BPF_K,
                libc::SECCOMP_RET_ERRNO | errno as u32,
                0,
            ),
            stmt(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW, 0),
        ];
        let program = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_mut_ptr(),
        };
        // SAFETY: both calls take integers and a filter program that outlives them.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
            let mode = libc::SECCOMP_MODE_FILTER;
            assert_eq!(libc::prctl(libc::PR_SET_SECCOMP, mode, &program), 0);
        }
    }

    /// The walk alone, as if the table had missed the mount: run in a private mount namespace.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_walk_does_not_enter_a_mount() {
        const CASE: &str = "BH_NAMESPACE_CASE";
        if std::env::var_os(CASE).is_none() {
            let unshare = |args: &[&str]| {
                let mut command = std::process::Command::new("unshare");
                command
                    .args(["-Umr", "--propagation", "private"])
                    .args(args);
                command.env(CASE, "1").output()
            };
            if !unshare(&["true"]).is_ok_and(|o| o.status.success()) {
                assert!(
                    std::env::var_os("BLINDHUNK_REQUIRE_USERNS").is_none(),
                    "user namespaces are required but unavailable"
                );
                std::io::Write::write_all(
                    &mut std::io::stderr(),
                    b"NOT-RUN: no unprivileged user and mount namespace\n",
                )
                .unwrap();
                return;
            }
            let exe = std::env::current_exe().unwrap();
            let name = "scratch::tests::the_walk_does_not_enter_a_mount";
            for kernel in ["openat2", "no-openat2"] {
                let mut command = std::process::Command::new("unshare");
                command.args(["-Umr", "--propagation", "private"]);
                command.arg(&exe).args([name, "--exact", "--nocapture"]);
                let out = command.env(CASE, kernel).output().unwrap();
                let said = String::from_utf8_lossy(&out.stdout);
                assert!(
                    out.status.success() && said.contains("1 passed"),
                    "{kernel}: {said}"
                );
            }
            return;
        }
        if std::env::var(CASE).unwrap() == "no-openat2" {
            refuse(libc::SYS_openat2, libc::ENOSYS);
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (victim, tree) = (root.join("victim"), root.join("tree"));
        let target = tree.join("a/mnt");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(victim.join("keep"), "x").unwrap();
        std::fs::set_permissions(&victim, Permissions::from_mode(0o000)).unwrap();
        let run = |program: &str, args: &[&Path]| {
            let status = std::process::Command::new(program).args(args).status();
            assert!(status.unwrap().success(), "{program}");
        };
        run("mount", &[Path::new("--bind"), &victim, &target]);
        let e = remove_tree_checked(&tree, Ok(Vec::new())).unwrap_err();
        assert!(e.to_string().contains("cannot remove all"), "{e}");
        assert_eq!(mode(&victim), 0o000);
        run("umount", &[&target]);
        std::fs::set_permissions(&victim, Permissions::from_mode(0o700)).unwrap();
        assert!(victim.join("keep").exists());
        remove_tree_checked(&tree, Ok(Vec::new())).unwrap();
        assert!(!tree.exists());
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn container_readable_modes_and_usage() {
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("tool"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(src.path().join("tool"), Permissions::from_mode(0o700)).unwrap();
        std::fs::write(src.path().join("data"), "12345").unwrap();
        let root = tempfile::tempdir().unwrap();
        let scratch = Scratch::create(root.path(), Mode::ContainerReadable).unwrap();
        let input = |rel: &str| Input {
            rel: rel.into(),
            root: src.path().into(),
            source: src.path().join(rel.rsplit('/').next().unwrap()),
        };
        assert!(
            scratch
                .import(&[input("tool"), input("a/b/data")])
                .is_empty()
        );
        assert_eq!(mode(scratch.path()), 0o700);
        assert_eq!(mode(&scratch.work().join("a/b")), 0o755);
        assert_eq!(mode(&scratch.work().join("a/b/data")), 0o644);
        assert_eq!(mode(&scratch.work().join("tool")), 0o755);
        assert_eq!(
            scratch.usage().unwrap(),
            Usage {
                bytes: 15,
                files: 5,
                largest: 10,
                deep: false
            }
        );
        let stopped = scratch.usage_within(11, u64::MAX);
        assert!(stopped.bytes > 11, "{stopped:?}");
        assert_eq!(scratch.usage_within(u64::MAX, 4).files, 5);
        assert_eq!(scratch.usage_within(u64::MAX, 5).bytes, 15);
        let dup = scratch.import(&[input("tool")]);
        assert_eq!(
            dup.len(),
            1,
            "a name already present is refused, not overwritten"
        );
        let path = scratch.path().to_path_buf();
        drop(scratch);
        assert!(!path.exists());
    }

    #[test]
    fn walk_counts_directories_stops_at_the_cap_and_skips_or_names_what_it_cannot_read() {
        let root = tempfile::tempdir().unwrap();
        let scratch = Scratch::create(root.path(), Mode::Private).unwrap();
        for n in 0..50 {
            scratch.mkdirs(Path::new(&format!("work/d{n}"))).unwrap();
        }
        // `work` plus 50 directories; the walk stops at the first entry past the cap.
        assert_eq!(scratch.usage().unwrap().files, 51);
        assert_eq!(scratch.usage_within(u64::MAX, 3).files, 4);
        // A symlink to a big tree is one entry, never followed.
        std::os::unix::fs::symlink("/usr", scratch.work().join("link")).unwrap();
        assert_eq!(scratch.usage().unwrap().files, 52);
        // A shut directory is skipped by the poll walk and fatal for the exact one, which names
        // it; once opened up the exact walk reads it.
        let shut = scratch.work().join("d7");
        std::fs::write(shut.join("f"), "12345").unwrap();
        std::fs::set_permissions(&shut, Permissions::from_mode(0o000)).unwrap();
        assert_eq!(scratch.usage_within(u64::MAX, u64::MAX).files, 52);
        let e = scratch.usage().unwrap_err();
        assert!(e.to_string().contains("work/d7"), "{e}");
        assert!(scratch.usage_exact(u64::MAX, 3).is_ok());
        scratch.open_up();
        assert_eq!(scratch.usage().unwrap().files, 53);
        // A scratch root that is gone cannot be walked at all.
        let path = scratch.path().to_path_buf();
        std::fs::remove_dir_all(&path).unwrap();
        assert!(
            scratch
                .usage()
                .unwrap_err()
                .to_string()
                .contains("bh-work-")
        );
        assert_eq!(scratch.usage_within(u64::MAX, u64::MAX).files, 0);
    }

    /// Builds `levels` nested directories named `d` under `parent` with descriptors only.
    fn chain(parent: &Path, levels: usize) {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        let first = CString::new(parent.as_os_str().as_bytes()).unwrap();
        // SAFETY: plain syscalls on NUL-terminated names and descriptors this function owns.
        unsafe {
            let mut fd = libc::open(first.as_ptr(), flags);
            assert!(fd >= 0);
            for _ in 0..levels {
                assert_eq!(libc::mkdirat(fd, c"d".as_ptr(), 0o700), 0);
                let next = libc::openat(fd, c"d".as_ptr(), flags);
                libc::close(fd);
                assert!(next >= 0);
                fd = next;
            }
            libc::close(fd);
        }
    }

    /// A tree thousands of levels deep, on a 256 KiB stack: the walks stop at the depth limit,
    /// opening up reaches no deeper, and removal empties it all.
    #[test]
    fn deep_trees_need_neither_stack_nor_descriptors() {
        let root = tempfile::tempdir().unwrap();
        let scratch = Scratch::create(root.path(), Mode::Private).unwrap();
        chain(&scratch.work(), 3000);
        let path = scratch.path().to_path_buf();
        std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(move || {
                let usage = scratch.usage_within(u64::MAX, u64::MAX);
                assert!(
                    usage.deep && usage.files <= MAX_DEPTH as u64 + 2,
                    "{usage:?}"
                );
                assert!(scratch.usage_exact(u64::MAX, u64::MAX).unwrap().deep);
                scratch.open_up();
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(!path.exists(), "the deep scratch was left behind");
    }

    #[test]
    fn collect_enforces_count_and_byte_caps() {
        let root = tempfile::tempdir().unwrap();
        let scratch = Scratch::create(root.path(), Mode::Private).unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(scratch.work().join(name), "xxxx").unwrap();
        }
        let rels: Vec<PathBuf> = ["a", "b", "c"].map(PathBuf::from).to_vec();
        let caps = |count, bytes| Caps {
            artifact_count: count,
            artifact_bytes: bytes,
            ..Caps::default()
        };
        let (got, refused, capped) = scratch.collect(&rels, &caps(2, 100));
        assert_eq!(
            (got.len(), refused[0].reason.as_str(), capped),
            (2, "artifact count cap exceeded", Some(Cap::ArtifactCount))
        );
        let (got, refused, capped) = scratch.collect(&rels, &caps(9, 9));
        assert_eq!(
            (got.len(), refused[0].reason.as_str(), capped),
            (2, "artifact bytes cap exceeded", Some(Cap::ArtifactBytes))
        );
        let (_, _, capped) = scratch.collect(&rels, &caps(9, 100));
        assert_eq!(capped, None);
    }
}
