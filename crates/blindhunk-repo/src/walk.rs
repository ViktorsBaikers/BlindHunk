//! No-follow filesystem reads for worktree and directory sides.
//!
//! Every content open is relative to an already verified directory descriptor with `O_NOFOLLOW`; a
//! symlink is never opened (its digest is the BLAKE3 of its link text) and only regular files are ever
//! read. Only the bytes are fd-protected: directory names come from `read_dir` on the path and are
//! lookup keys only, so a directory swapped mid-walk yields unreadable or missing entries, never bytes
//! from outside the root.

use crate::identity::file_digest;
use crate::record::{IncompleteReason, Mode};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path};

/// Largest file whose bytes are read (EDGE-006); a bigger file is `incomplete: too_large`.
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const BINARY_SCAN_BYTES: usize = 8000;
/// Directories nested deeper than this are one `unreadable` entry instead of being descended.
pub const MAX_DEPTH: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Digested {
    pub digest: String,
    pub binary: bool,
}

/// What reading one path produced; `mode` is `None` when the path is not a file, symlink or gitlink.
/// `lfs`: the bytes are a Git LFS pointer (the digest is the pointer's; the object is never fetched).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadOutcome {
    pub mode: Option<Mode>,
    pub content: Result<Digested, IncompleteReason>,
    pub lfs: bool,
}

const LFS_POINTER_PREFIX: &[u8] = b"version https://git-lfs.github.com/spec/v1";

/// Whether `bytes` open with the Git LFS pointer version line.
pub fn is_lfs_pointer(bytes: &[u8]) -> bool {
    bytes.starts_with(LFS_POINTER_PREFIX)
}

impl ReadOutcome {
    fn incomplete(mode: Option<Mode>, reason: IncompleteReason) -> Self {
        Self {
            mode,
            content: Err(reason),
            lfs: false,
        }
    }

    fn unreadable() -> Self {
        Self::incomplete(None, IncompleteReason::Unreadable)
    }
}

fn open_dir(path: &Path) -> io::Result<OwnedFd> {
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC);
    Ok(options.open(path)?.into())
}

/// Opens `name` of `dir` read-only; a link is not followed.
pub fn openat(dir: &OwnedFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    let flags = flags | libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    // SAFETY: `name` is NUL-terminated and `dir` is an open descriptor; the new descriptor is owned
    // only when the call succeeded.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The entry `name` of `dir`, a link not followed.
pub fn lstat_at(dir: &OwnedFd, name: &CStr) -> io::Result<libc::stat> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `name` is NUL-terminated, `dir` is open and `st` is writable for one `stat`.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatat` returned 0, so it filled `st`.
    Ok(unsafe { st.assume_init() })
}

fn read_link_at(dir: &OwnedFd, name: &CStr) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 4096];
    loop {
        // SAFETY: `name` is NUL-terminated and `buf` is writable for `buf.len()` bytes.
        let n = unsafe {
            libc::readlinkat(
                dir.as_raw_fd(),
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        let n = usize::try_from(n).map_err(|_| io::Error::last_os_error())?;
        if n < buf.len() {
            buf.truncate(n);
            return Ok(buf);
        }
        buf.resize(buf.len() * 2, 0);
    }
}

#[allow(
    clippy::unnecessary_cast,
    reason = "`st_dev`/`st_ino` widths differ by platform; the casts are no-ops on Linux only"
)]
fn read_regular(dir: &OwnedFd, name: &CStr, st: &libc::stat) -> ReadOutcome {
    let mode = if st.st_mode & 0o100 != 0 {
        Mode::Executable
    } else {
        Mode::File
    };
    let too_large = || ReadOutcome::incomplete(Some(mode), IncompleteReason::TooLarge);
    if u64::try_from(st.st_size).is_ok_and(|size| size > MAX_FILE_BYTES) {
        return too_large();
    }
    // O_NONBLOCK: a file swapped for a FIFO after the lstat must not block the open.
    let Ok(fd) = openat(dir, name, libc::O_NONBLOCK) else {
        return ReadOutcome::unreadable();
    };
    let file = File::from(fd);
    let Ok(opened) = file.metadata() else {
        return ReadOutcome::unreadable();
    };
    if !opened.is_file() || (opened.dev(), opened.ino()) != (st.st_dev as u64, st.st_ino as u64) {
        return ReadOutcome::unreadable();
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return ReadOutcome::unreadable();
    }
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return too_large();
    }
    ReadOutcome {
        mode: Some(mode),
        content: Ok(Digested {
            digest: file_digest(&bytes),
            binary: bytes.iter().take(BINARY_SCAN_BYTES).any(|b| *b == 0),
        }),
        lfs: is_lfs_pointer(&bytes),
    }
}

/// Reads one non-directory entry below `dir`; errors only when the entry cannot be examined.
fn read_at(dir: &OwnedFd, name: &CStr) -> io::Result<ReadOutcome> {
    let st = lstat_at(dir, name)?;
    Ok(match st.st_mode & libc::S_IFMT {
        libc::S_IFLNK => match read_link_at(dir, name) {
            Ok(text) => ReadOutcome {
                mode: Some(Mode::Symlink),
                content: Ok(Digested {
                    digest: file_digest(&text),
                    binary: false,
                }),
                lfs: false,
            },
            Err(_) => ReadOutcome::unreadable(),
        },
        libc::S_IFREG => read_regular(dir, name, &st),
        // FIFOs, sockets and devices are never opened.
        _ => ReadOutcome::unreadable(),
    })
}

/// Longest link text [`read_link`] gives.
pub const MAX_LINK_BYTES: usize = 4096;

fn within(text: Vec<u8>, cap: usize) -> io::Result<Vec<u8>> {
    if text.len() > cap {
        let why = format!("link text is longer than {cap} bytes");
        return Err(io::Error::new(io::ErrorKind::InvalidData, why));
    }
    Ok(text)
}

/// The text of the symlink `rel` below `root`, at most [`MAX_LINK_BYTES`] (`InvalidData` above).
/// Nothing is followed: a symlink in a parent position is an error, as is an entry that is no
/// symlink (`InvalidInput`).
pub fn read_link(root: &Path, rel: &str) -> io::Result<Vec<u8>> {
    let (dir, name) = open_parent(root, rel)?;
    within(read_link_at(&dir, &name)?, MAX_LINK_BYTES)
}

/// Reads `rel` (relative, `/`-separated, no `..`) below `root`; a symlink in a parent position or a
/// missing path is an error.
pub fn read_file(root: &Path, rel: &str) -> io::Result<ReadOutcome> {
    let (dir, name) = open_parent(root, rel)?;
    read_at(&dir, &name)
}

/// The verified parent directory of `rel` below `root`, and its file name.
fn open_parent(root: &Path, rel: &str) -> io::Result<(OwnedFd, CString)> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, format!("invalid path `{rel}`"));
    let parts: Vec<&str> = rel.split('/').collect();
    let Some((last, parents)) = parts.split_last() else {
        return Err(invalid());
    };
    if Path::new(rel)
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(invalid());
    }
    let mut dir = open_dir(root)?;
    for part in parents {
        let name = CString::new(*part).map_err(|_| invalid())?;
        dir = openat(&dir, &name, libc::O_DIRECTORY)?;
    }
    Ok((dir, CString::new(*last).map_err(|_| invalid())?))
}

/// Name as a string; invalid UTF-8 bytes become `\xHH`. Not injective on its own (a valid name may
/// literally spell `\xHH`), so `walk` makes non-UTF-8 keys unique.
pub(crate) fn display_name(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        for b in chunk.invalid() {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

fn walk(
    dir: &OwnedFd,
    path: &Path,
    prefix: &str,
    depth: usize,
    // `false`: names only, every file entry is a placeholder.
    read: bool,
    out: &mut BTreeMap<String, ReadOutcome>,
) -> io::Result<()> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path)? {
        names.push(entry?.file_name());
    }
    // Valid names first, so a non-UTF-8 name that displays like one yields and gets a distinct key.
    let invalid = |n: &OsString| std::str::from_utf8(n.as_bytes()).is_err();
    names.sort_by(|a, b| (invalid(a), a.as_bytes()).cmp(&(invalid(b), b.as_bytes())));
    for name in names {
        let bytes = name.as_bytes();
        if depth == 0 && bytes == b".git" {
            continue;
        }
        let mut rel = format!("{prefix}{}", display_name(bytes));
        if invalid(&name) {
            while out.contains_key(&rel) {
                rel.push('\\');
            }
            out.insert(
                rel,
                ReadOutcome::incomplete(None, IncompleteReason::NonUtf8Path),
            );
            continue;
        }
        let Ok(cname) = CString::new(bytes) else {
            out.insert(rel, ReadOutcome::unreadable());
            continue;
        };
        let is_dir =
            lstat_at(dir, &cname).is_ok_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFDIR);
        if !is_dir {
            let outcome = if read {
                read_at(dir, &cname).unwrap_or_else(|_| ReadOutcome::unreadable())
            } else {
                ReadOutcome::unreadable()
            };
            out.insert(rel, outcome);
            continue;
        }
        if depth >= MAX_DEPTH {
            out.insert(rel, ReadOutcome::unreadable());
            continue;
        }
        let Ok(sub) = openat(dir, &cname, libc::O_DIRECTORY) else {
            out.insert(rel, ReadOutcome::unreadable());
            continue;
        };
        if lstat_at(&sub, c".git").is_ok() {
            out.insert(
                rel,
                ReadOutcome::incomplete(None, IncompleteReason::NestedRepository),
            );
            continue;
        }
        let child = path.join(&name);
        if walk(&sub, &child, &format!("{rel}/"), depth + 1, read, out).is_err() {
            out.insert(rel, ReadOutcome::unreadable());
        }
    }
    Ok(())
}

/// Every file, symlink and special entry below `root` (a directory path the caller canonicalized),
/// keyed by `/`-separated relative path. The root `.git` entry is skipped; a subdirectory holding
/// `.git` is one `nested_repository` entry and is not descended.
pub fn read_tree(root: &Path) -> io::Result<BTreeMap<String, ReadOutcome>> {
    let dir = open_dir(root)?;
    let mut out = BTreeMap::new();
    walk(&dir, root, "", 0, true, &mut out)?;
    Ok(out)
}

/// The bytes of one regular file below `root` and their `file_digest`, both from one no-follow
/// open. Refuses a symlink, a special file or a directory (`InvalidInput`) and a file above
/// `MAX_FILE_BYTES` (`FileTooLarge`).
pub fn read_bytes(root: &Path, rel: &str) -> io::Result<(Vec<u8>, String)> {
    let (dir, name) = open_parent(root, rel)?;
    let refused = |kind, what| io::Error::new(kind, format!("`{rel}` {what}"));
    let special = || refused(io::ErrorKind::InvalidInput, "is not a regular file");
    let too_large = || refused(io::ErrorKind::FileTooLarge, "is larger than 16 MiB");
    // lstat first: a symlink, FIFO or device is never opened.
    if lstat_at(&dir, &name)?.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(special());
    }
    // O_NONBLOCK: a file swapped for a FIFO after the lstat must not block the open.
    let file = File::from(openat(&dir, &name, libc::O_NONBLOCK)?);
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(special());
    }
    if opened.len() > MAX_FILE_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large());
    }
    let digest = file_digest(&bytes);
    Ok((bytes, digest))
}

/// The `read_tree` keys of `root`, in the same order, without opening a file.
pub fn list_names(root: &Path) -> io::Result<Vec<String>> {
    let dir = open_dir(root)?;
    let mut out = BTreeMap::new();
    walk(&dir, root, "", 0, false, &mut out)?;
    Ok(out.into_keys().collect())
}

/// What inotify saw, for the tests that observe which files are opened or unlinked.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod inotify {
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{ErrorKind, Read};
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// The `mask` events on the entries of `dirs` while `run` runs, in order: event bits and name.
    pub(crate) fn watch(dirs: &[&Path], mask: u32, run: impl FnOnce()) -> Vec<(u32, String)> {
        // SAFETY: takes no pointer.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: `fd` is open and nothing else owns it.
        let mut events = unsafe { File::from_raw_fd(fd) };
        for dir in dirs {
            let name = CString::new(dir.as_os_str().as_bytes()).unwrap();
            // SAFETY: `name` is NUL-terminated and `fd` is open.
            let watch = unsafe { libc::inotify_add_watch(fd, name.as_ptr(), mask) };
            assert!(watch >= 0, "{}", std::io::Error::last_os_error());
        }
        run();
        let (mut out, mut buf) = (Vec::new(), [0; 4096]);
        loop {
            let got = match events.read(&mut buf) {
                Ok(n) => &buf[..n],
                Err(e) if e.kind() == ErrorKind::WouldBlock => return out,
                Err(e) => panic!("{e}"),
            };
            // `struct inotify_event`: wd, mask, cookie, len (4 bytes each), then `len` bytes.
            let mut at = 0;
            while at < got.len() {
                let word = |i| u32::from_ne_bytes(got[at + i..at + i + 4].try_into().unwrap());
                let (bits, len) = (word(4), word(12) as usize);
                assert_eq!(bits & libc::IN_Q_OVERFLOW, 0, "events were lost");
                let name = got[at + 16..at + 16 + len]
                    .split(|&b| b == 0)
                    .next()
                    .unwrap();
                out.push((bits, String::from_utf8_lossy(name).into_owned()));
                at += 16 + len;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn tree_skips_root_git_and_stops_at_nested_repositories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref").unwrap();
        fs::create_dir_all(root.join("sub/.git")).unwrap();
        fs::write(root.join("sub/a.rs"), "x").unwrap();
        fs::create_dir(root.join("plain")).unwrap();
        fs::write(root.join("plain/b.rs"), "y").unwrap();
        let bad = std::ffi::OsStr::from_bytes(b"bad\xffname");
        fs::write(root.join(bad), "z").unwrap();
        let tree = read_tree(root).unwrap();
        let keys: Vec<&str> = tree.keys().map(String::as_str).collect();
        assert_eq!(keys, ["bad\\xffname", "plain/b.rs", "sub"]);
        assert_eq!(tree["sub"].content, Err(IncompleteReason::NestedRepository));
        assert_eq!(
            tree["bad\\xffname"].content,
            Err(IncompleteReason::NonUtf8Path)
        );
    }

    #[test]
    fn colliding_display_names_keep_both_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let (literal, raw) = (b"a\\xffb".as_slice(), b"a\xffb".as_slice());
        fs::write(
            tmp.path().join(std::ffi::OsStr::from_bytes(literal)),
            "valid",
        )
        .unwrap();
        fs::write(tmp.path().join(std::ffi::OsStr::from_bytes(raw)), "raw").unwrap();
        let tree = read_tree(tmp.path()).unwrap();
        assert_eq!(tree.len(), 2, "{tree:?}");
        let complete: Vec<&String> = tree
            .iter()
            .filter(|(_, o)| o.content.is_ok())
            .map(|(k, _)| k)
            .collect();
        assert_eq!(complete, ["a\\xffb"], "the valid name keeps its real path");
        let other = tree.values().find(|o| o.content.is_err()).unwrap();
        assert_eq!(other.content, Err(IncompleteReason::NonUtf8Path));
    }

    #[test]
    fn deep_trees_stop_at_the_depth_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let chain = vec!["d"; MAX_DEPTH + 40].join("/");
        fs::create_dir_all(tmp.path().join(&chain)).unwrap();
        fs::write(tmp.path().join(&chain).join("f"), "x").unwrap();
        fs::write(tmp.path().join("top"), "y").unwrap();
        let tree = read_tree(tmp.path()).unwrap();
        let capped = vec!["d"; MAX_DEPTH + 1].join("/");
        let keys: Vec<&str> = tree.keys().map(String::as_str).collect();
        assert_eq!(keys, [capped.as_str(), "top"]);
        assert_eq!(tree[&capped].content, Err(IncompleteReason::Unreadable));
    }

    #[test]
    fn read_file_refuses_symlinked_parents_and_missing_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("root"), tmp.path().join("outside"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("f"), "secret").unwrap();
        symlink(&outside, root.join("link")).unwrap();
        fs::write(root.join("f"), "ok").unwrap();
        assert!(read_file(&root, "f").unwrap().content.is_ok());
        assert!(read_file(&root, "link/f").is_err());
        assert!(read_file(&root, "gone").is_err());
        assert!(read_file(&root, "../outside/f").is_err());
    }

    #[test]
    fn read_link_is_bounded_and_never_follows() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("root"), tmp.path().join("outside"));
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink("../../outside/f", root.join("sub/link")).unwrap();
        symlink("x", outside.join("l")).unwrap();
        symlink("sub", root.join("inside")).unwrap();
        symlink(&outside, root.join("out")).unwrap();
        fs::write(root.join("f"), "x").unwrap();
        assert_eq!(read_link(&root, "sub/link").unwrap(), b"../../outside/f");
        assert_eq!(
            read_link(&root, "out").unwrap(),
            outside.as_os_str().as_bytes()
        );
        assert_eq!(MAX_LINK_BYTES, 4096);
        // The longest text that Linux stores.
        let long = "a".repeat(MAX_LINK_BYTES - 1);
        symlink(&long, root.join("long")).unwrap();
        assert_eq!(read_link(&root, "long").unwrap(), long.as_bytes());
        assert_eq!(
            within(vec![b'a'; MAX_LINK_BYTES], MAX_LINK_BYTES)
                .unwrap()
                .len(),
            MAX_LINK_BYTES
        );
        let over = within(vec![b'a'; MAX_LINK_BYTES + 1], MAX_LINK_BYTES).unwrap_err();
        assert_eq!(over.kind(), io::ErrorKind::InvalidData);
        let kind = |rel: &str| read_link(&root, rel).unwrap_err().kind();
        assert_eq!(kind("f"), io::ErrorKind::InvalidInput);
        assert_eq!(kind("sub"), io::ErrorKind::InvalidInput);
        assert_eq!(kind("gone"), io::ErrorKind::NotFound);
        // A link in a parent position is not followed, whether it stays inside or not.
        for rel in ["inside/link", "out/l"] {
            assert_eq!(kind(rel), io::ErrorKind::NotADirectory, "{rel}");
        }
        for rel in ["../outside/l", "/etc/mtab", "sub/../sub/link", "sub/link\0"] {
            assert_eq!(kind(rel), io::ErrorKind::InvalidInput, "{rel:?}");
        }
        assert!(read_link(&root, "sub/link/").is_err());
        assert!(read_link(&root, "").is_err());
    }

    #[test]
    fn read_bytes_matches_read_file_digest_and_refuses_links() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("root"), tmp.path().join("outside"));
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("f"), "secret").unwrap();
        fs::write(root.join("sub/f"), b"a\0b\r\n").unwrap();
        fs::write(root.join("empty"), "").unwrap();
        for (rel, want) in [("sub/f", b"a\0b\r\n".as_slice()), ("empty", b"")] {
            let (bytes, digest) = read_bytes(&root, rel).unwrap();
            assert_eq!(bytes, want);
            assert_eq!(
                digest,
                read_file(&root, rel).unwrap().content.unwrap().digest
            );
        }
        let kind = |rel: &str| read_bytes(&root, rel).unwrap_err().kind();
        assert_eq!(kind("gone"), io::ErrorKind::NotFound);
        assert_eq!(kind("gone/f"), io::ErrorKind::NotFound);
        assert_eq!(kind("sub"), io::ErrorKind::InvalidInput);
        symlink(outside.join("f"), root.join("link")).unwrap();
        symlink("sub/f", root.join("inside")).unwrap();
        symlink(&outside, root.join("dirlink")).unwrap();
        assert_eq!(kind("link"), io::ErrorKind::InvalidInput);
        assert_eq!(kind("inside"), io::ErrorKind::InvalidInput);
        assert!(read_bytes(&root, "dirlink/f").is_err());
        for rel in [
            "",
            "../outside/f",
            "/etc/hostname",
            "sub/../empty",
            "sub/f\0",
        ] {
            assert!(read_bytes(&root, rel).is_err(), "{rel:?}");
        }
        let fifo = CString::new(root.join("fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(kind("fifo"), io::ErrorKind::InvalidInput);
        let big = File::create(root.join("big")).unwrap();
        big.set_len(MAX_FILE_BYTES).unwrap();
        assert_eq!(
            read_bytes(&root, "big").unwrap().0.len() as u64,
            MAX_FILE_BYTES
        );
        big.set_len(MAX_FILE_BYTES + 1).unwrap();
        assert_eq!(kind("big"), io::ErrorKind::FileTooLarge);
    }

    /// `IN_OPEN` sees every open; Linux only, so other systems rely on the code.
    #[cfg(target_os = "linux")]
    #[test]
    fn list_names_opens_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("sub/deeper")).unwrap();
        for file in ["top", "sub/a", "sub/deeper/b"] {
            fs::write(root.join(file), "x").unwrap();
        }
        let dirs = [root, &root.join("sub"), &root.join("sub/deeper")];
        let opened = |run: &dyn Fn()| -> Vec<String> {
            inotify::watch(&dirs, libc::IN_OPEN, run)
                .into_iter()
                .filter(|(bits, _)| bits & libc::IN_ISDIR == 0)
                .map(|(_, name)| name)
                .collect()
        };
        assert_eq!(
            opened(&|| drop(list_names(root).unwrap())),
            Vec::<String>::new()
        );
        // The watch does see a reader.
        let mut read = opened(&|| drop(read_tree(root).unwrap()));
        read.sort();
        read.dedup();
        assert_eq!(read, ["a", "b", "top"]);
    }

    #[test]
    fn list_names_equals_read_tree_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref").unwrap();
        fs::create_dir_all(root.join("sub/.git")).unwrap();
        fs::write(root.join("sub/a.rs"), "x").unwrap();
        fs::create_dir_all(root.join("plain/empty")).unwrap();
        fs::write(root.join("plain/b.rs"), "y").unwrap();
        fs::write(root.join(std::ffi::OsStr::from_bytes(b"bad\xffname")), "z").unwrap();
        symlink("plain", root.join("link")).unwrap();
        let fifo = CString::new(root.join("fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // Listed although unreadable: no file is opened.
        fs::write(root.join("locked"), "s").unwrap();
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let names = list_names(root).unwrap();
        let tree: Vec<String> = read_tree(root).unwrap().into_keys().collect();
        assert_eq!(names, tree);
        assert_eq!(
            names,
            [
                "bad\\xffname",
                "fifo",
                "link",
                "locked",
                "plain/b.rs",
                "sub"
            ]
        );
    }
}
