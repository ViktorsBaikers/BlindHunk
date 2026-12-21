//! Private scratch directories: a `bh-work-` directory with a guarded input import, guarded
//! artifact collection, a usage walk and removal. Nothing here follows a symlink.

use crate::outcome::{Artifact, Skipped};
use crate::plan::{Caps, Input};
use std::ffi::CString;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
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
        let parent = match mode {
            Mode::Private => 0o700,
            Mode::ContainerReadable => 0o711,
        };
        std::fs::set_permissions(dir.path(), Permissions::from_mode(parent))?;
        let scratch = Self { dir, mode };
        scratch.mkdirs(Path::new("work"))?;
        Ok(scratch)
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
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
        let mut source = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&input.source)
            .map_err(|e| errno_reason(&e))?;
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
    pub fn collect(&self, rels: &[PathBuf], caps: &Caps) -> (Vec<Artifact>, Vec<Skipped>) {
        let (mut artifacts, mut refused) = (Vec::new(), Vec::new());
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
                Err(reason) => refused.push(Skipped {
                    rel: rel.clone(),
                    reason,
                }),
            }
        }
        (artifacts, refused)
    }

    fn collect_one(
        &self,
        rel: &Path,
        caps: &Caps,
        count: u64,
        total: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        if !clean_rel(rel) || rel.as_os_str().is_empty() {
            return Err("path leaves the work directory".into());
        }
        let file = match self.open_nofollow(rel) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(errno_reason(&e)),
        };
        if !file.metadata().map_err(|e| e.to_string())?.is_file() {
            return Err("not a regular file".into());
        }
        if count >= caps.artifact_count {
            return Err("artifact count cap exceeded".into());
        }
        let room = caps.artifact_bytes.saturating_sub(total);
        let mut bytes = Vec::new();
        file.take(room.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > room {
            return Err("artifact bytes cap exceeded".into());
        }
        Ok(Some(bytes))
    }

    /// Opens `work/<rel>` one component at a time with `openat` and `O_NOFOLLOW`.
    fn open_nofollow(&self, rel: &Path) -> io::Result<File> {
        let open = |dirfd: libc::c_int, name: &[u8], flags: libc::c_int| -> io::Result<OwnedFd> {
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
        };
        let mut dir = open(
            libc::AT_FDCWD,
            self.path().as_os_str().as_bytes(),
            libc::O_RDONLY | libc::O_DIRECTORY,
        )?;
        let parts: Vec<&[u8]> = std::iter::once(&b"work"[..])
            .chain(rel.components().map(|c| c.as_os_str().as_bytes()))
            .collect();
        let (last, parents) = parts.split_last().expect("work is always present");
        for part in parents {
            dir = open(dir.as_raw_fd(), part, libc::O_RDONLY | libc::O_DIRECTORY)?;
        }
        open(dir.as_raw_fd(), last, libc::O_RDONLY | libc::O_NONBLOCK).map(File::from)
    }

    /// Bytes and file count under the scratch directory, from `lstat` only. Unreadable
    /// subdirectories are skipped.
    pub fn usage(&self) -> io::Result<Usage> {
        fn walk(dir: &Path, usage: &mut Usage) -> io::Result<()> {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let meta = entry.metadata()?;
                if meta.is_dir() {
                    let _ = walk(&entry.path(), usage);
                } else {
                    usage.files += 1;
                    usage.bytes += meta.len();
                }
            }
            Ok(())
        }
        let mut usage = Usage { bytes: 0, files: 0 };
        walk(self.path(), &mut usage)?;
        Ok(usage)
    }
}

/// Makes every directory under `path` owner-accessible so removal can list it.
fn open_up(path: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_dir() {
        let _ = std::fs::set_permissions(path, Permissions::from_mode(0o700));
        if let Ok(entries) = std::fs::read_dir(path) {
            entries.flatten().for_each(|e| open_up(&e.path()));
        }
    }
}

impl Drop for Scratch {
    /// `remove_dir_all` does not follow symlinks; a child that chmods its directories shut
    /// cannot keep the scratch alive.
    fn drop(&mut self) {
        if std::fs::remove_dir_all(self.path()).is_err() {
            open_up(self.path());
            let _ = std::fs::remove_dir_all(self.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            source: src.path().join(rel.rsplit('/').next().unwrap()),
        };
        assert!(
            scratch
                .import(&[input("tool"), input("a/b/data")])
                .is_empty()
        );
        assert_eq!(mode(scratch.path()), 0o711);
        assert_eq!(mode(&scratch.work().join("a/b")), 0o755);
        assert_eq!(mode(&scratch.work().join("a/b/data")), 0o644);
        assert_eq!(mode(&scratch.work().join("tool")), 0o755);
        assert_eq!(
            scratch.usage().unwrap(),
            Usage {
                bytes: 15,
                files: 2
            }
        );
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
        let (got, refused) = scratch.collect(&rels, &caps(2, 100));
        assert_eq!(
            (got.len(), refused[0].reason.as_str()),
            (2, "artifact count cap exceeded")
        );
        let (got, refused) = scratch.collect(&rels, &caps(9, 9));
        assert_eq!(
            (got.len(), refused[0].reason.as_str()),
            (2, "artifact bytes cap exceeded")
        );
    }
}
