//! The only reader of home files, limited to the declared probe paths.

use super::registry::{declares_probe, is_denied};
use std::ffi::{CStr, CString};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[derive(Debug)]
pub enum ProbeError {
    /// No registry entry declares the path.
    Undeclared,
    /// The path names a credential file.
    Denied,
    Missing,
    /// A component below the home is a symlink.
    Symlink,
    /// Not a regular file, or a parent that is not a directory.
    NotRegular,
    TooLarge,
    /// The size changed while the file was read.
    Changed,
    Io(io::Error),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Undeclared => "not a declared probe path",
            Self::Denied => "a credential path",
            Self::Missing => "no such file",
            Self::Symlink => "a symlink below the home",
            Self::NotRegular => "not a regular file",
            Self::TooLarge => "larger than 1 MiB",
            Self::Changed => "changed while it was read",
            Self::Io(e) => return e.fmt(f),
        })
    }
}

impl std::error::Error for ProbeError {}

const MAX_BYTES: u64 = 1 << 20;

/// Reads the declared probe `rel` below `home`, following no link below the home. Nothing is
/// opened unless `rel` is declared and is not a credential path.
pub fn read(home: &Path, rel: &str) -> Result<Vec<u8>, ProbeError> {
    if !declares_probe(rel) {
        return Err(ProbeError::Undeclared);
    }
    if is_denied(rel) {
        return Err(ProbeError::Denied);
    }
    // A relative home would be read below the working directory, which may be the repository.
    if !home.is_absolute() {
        return Err(ProbeError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the home directory is not an absolute path",
        )));
    }
    record_open(&home.join(rel));
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC);
    let mut at: OwnedFd = options.open(home).map_err(io_error)?.into();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        let name = CString::new(part).map_err(|_| ProbeError::Undeclared)?;
        let kind = match parts.peek() {
            Some(_) => libc::O_DIRECTORY,
            // O_NONBLOCK: opening a FIFO must not wait for a writer.
            None => libc::O_NONBLOCK | libc::O_NOCTTY,
        };
        at = openat(&at, &name, kind).map_err(|e| refusal(&at, &name, kind, e))?;
    }
    let file = File::from(at);
    let meta = file.metadata().map_err(ProbeError::Io)?;
    if !meta.is_file() {
        return Err(ProbeError::NotRegular);
    }
    if meta.len() > MAX_BYTES {
        return Err(ProbeError::TooLarge);
    }
    contents(file, meta.len())
}

fn contents(file: impl Read, size: u64) -> Result<Vec<u8>, ProbeError> {
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(ProbeError::Io)?;
    match bytes.len() as u64 {
        read if read > MAX_BYTES => Err(ProbeError::TooLarge),
        read if read != size => Err(ProbeError::Changed),
        _ => Ok(bytes),
    }
}

fn io_error(e: io::Error) -> ProbeError {
    if e.kind() == io::ErrorKind::NotFound {
        ProbeError::Missing
    } else {
        ProbeError::Io(e)
    }
}

fn openat(dir: &OwnedFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    let flags = flags | libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    // SAFETY: `name` is NUL-terminated and `dir` is an open descriptor.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so `fd` is a fresh descriptor nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Why `name` could not be opened: the error number alone does not tell a link from a file that
/// stands where a directory should.
fn refusal(dir: &OwnedFd, name: &CStr, kind: libc::c_int, error: io::Error) -> ProbeError {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    let flags = libc::AT_SYMLINK_NOFOLLOW;
    // SAFETY: `name` is NUL-terminated, `dir` is open and `st` is writable for one `stat`.
    if unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), flags) } != 0 {
        return io_error(error);
    }
    // SAFETY: `fstatat` returned 0, so it filled `st`.
    let found = unsafe { st.assume_init() }.st_mode & libc::S_IFMT;
    let wanted = if kind & libc::O_DIRECTORY != 0 {
        libc::S_IFDIR
    } else {
        libc::S_IFREG
    };
    match found {
        libc::S_IFLNK => ProbeError::Symlink,
        found if found != wanted => ProbeError::NotRegular,
        _ => io_error(error),
    }
}

/// The open recorder of the discovery tests (AC-004).
#[cfg(feature = "test-hooks")]
fn record_open(path: &Path) {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    if let Some(log) = std::env::var_os("BLINDHUNK_TEST_OPEN_LOG") {
        let line = [path.as_os_str().as_bytes(), b"\n"].concat();
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(log)
            .and_then(|mut file| file.write_all(&line))
            .expect("write the open log");
    }
}

#[cfg(not(feature = "test-hooks"))]
fn record_open(_: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undeclared_path_is_refused() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        for name in [".codex/config.toml", ".netrc", "notes.txt"] {
            std::fs::write(home.path().join(name), "x").unwrap();
        }
        assert_eq!(read(home.path(), ".codex/config.toml").unwrap(), b"x");
        // A home that does not exist: the refusal comes before anything is opened.
        let absent = Path::new("/nonexistent/bh-probe-home");
        for rel in [
            ".netrc",
            "notes.txt",
            ".codex",
            ".codex/../.netrc",
            "./.codex/config.toml",
            "/etc/passwd",
            "",
        ] {
            for home in [home.path(), absent] {
                let got = read(home, rel);
                assert!(
                    matches!(got, Err(ProbeError::Undeclared)),
                    "{rel:?}: {got:?}"
                );
            }
        }
        for home in ["", "."] {
            let got = read(Path::new(home), ".codex/config.toml");
            assert!(matches!(got, Err(ProbeError::Io(_))), "{home:?}: {got:?}");
        }
    }

    #[test]
    fn a_file_that_changes_size_while_read_is_refused() {
        assert_eq!(contents(&b"abc"[..], 3).unwrap(), b"abc");
        for (bytes, size) in [(&b"abcd"[..], 3), (b"ab", 3)] {
            let got = contents(bytes, size);
            assert!(matches!(got, Err(ProbeError::Changed)), "{size}: {got:?}");
        }
        let got = contents(io::repeat(b'x'), MAX_BYTES);
        assert!(matches!(got, Err(ProbeError::TooLarge)), "{got:?}");
    }
}
