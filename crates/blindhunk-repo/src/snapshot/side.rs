//! One side of a comparison: path → mode and raw-byte digest, or the reason the digest is unknown.
//!
//! Tree and index bytes come from `cat-file --batch` (no filters); worktree bytes come straight
//! from disk through the no-follow reader in `walk.rs`.

use crate::git::{AttrSource, Git, GitError, IndexEntry, MAX_BLOB_BYTES};
use crate::identity::{self, Content, FileEntry, file_digest};
use crate::record::{ClassIdentities, IncompleteReason, Mode};
use crate::walk::{self, Digested, ReadOutcome};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const BINARY_SCAN_BYTES: usize = 8000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideEntry {
    pub path: String,
    pub mode: Mode,
    pub content: Result<Digested, IncompleteReason>,
    /// The git object (blob or gitlink commit) behind the entry; `None` for bytes read from disk.
    /// Two opaque entries are the same only when they name the same object.
    pub oid: Option<String>,
    /// The path is not valid UTF-8 (`path` is escaped); the digest is kept when the bytes were read.
    pub non_utf8: bool,
}

/// Entries by path, plus what only some readers can tell: which paths hold an LFS pointer (the
/// digest is the pointer's) and which carry `linguist-generated`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Side {
    entries: BTreeMap<String, SideEntry>,
    lfs: HashSet<String>,
    generated: HashSet<String>,
}

impl Side {
    /// A later entry replaces an earlier one with the same path, except that a non-UTF-8 path whose
    /// escaped name collides keeps both (the later one gains trailing backslashes).
    pub fn from_entries(mut entries: Vec<SideEntry>) -> Self {
        // Valid names first, so a colliding non-UTF-8 name is the one that moves.
        entries.sort_by_key(|e| e.non_utf8);
        let mut map = BTreeMap::new();
        for mut entry in entries {
            if entry.non_utf8 {
                while map.contains_key(&entry.path) {
                    entry.path.push('\\');
                }
            }
            map.insert(entry.path.clone(), entry);
        }
        Self {
            entries: map,
            ..Self::default()
        }
    }

    /// Records the paths (record-ready text) that hold an LFS pointer or are generated.
    pub fn with_marks(
        mut self,
        lfs: impl IntoIterator<Item = String>,
        generated: impl IntoIterator<Item = String>,
    ) -> Self {
        self.lfs.extend(lfs);
        self.generated.extend(generated);
        self
    }

    /// Keeps the entries `keep` accepts; the marks stay with them.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.entries.retain(|path, _| keep(path));
    }

    pub fn is_lfs_pointer(&self, path: &str) -> bool {
        self.lfs.contains(path)
    }

    pub fn is_generated(&self, path: &str) -> bool {
        self.generated.contains(path)
    }

    pub fn get(&self, path: &str) -> Option<&SideEntry> {
        self.entries.get(path)
    }

    pub fn iter(&self) -> impl Iterator<Item = &SideEntry> {
        self.entries.values()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn identities(&self) -> ClassIdentities {
        let files: Vec<FileEntry<'_>> = self
            .iter()
            .map(|e| FileEntry {
                path: &e.path,
                mode: e.mode,
                content: match &e.content {
                    Ok(d) => Content::Digest(&d.digest),
                    Err(reason) => Content::Incomplete(*reason, e.oid.as_deref()),
                },
            })
            .collect();
        identity::class_identities(&files)
    }

    /// What `walk::read_file` would have observed, for the staleness check.
    pub fn observed(&self) -> BTreeMap<String, ReadOutcome> {
        self.entries
            .iter()
            .map(|(path, e)| {
                let outcome = ReadOutcome {
                    mode: Some(e.mode),
                    content: e.content.clone(),
                    lfs: self.is_lfs_pointer(path),
                };
                (path.clone(), outcome)
            })
            .collect()
    }
}

/// Record-ready text of a path git listed (escaped when not UTF-8).
pub fn display_path(bytes: &[u8]) -> String {
    walk::display_name(bytes)
}

fn entry(
    path: &[u8],
    mode: Mode,
    content: Result<Digested, IncompleteReason>,
    oid: Option<String>,
) -> SideEntry {
    SideEntry {
        path: display_path(path),
        mode,
        content,
        oid,
        non_utf8: std::str::from_utf8(path).is_err(),
    }
}

/// `(path, mode, oid)` of one blob-backed entry.
type Item = (Vec<u8>, Mode, String);

type Contents = HashMap<String, Result<Digested, IncompleteReason>>;

/// Per object id: digest or incomplete reason, and which blobs are LFS pointers.
struct Blobs {
    contents: Contents,
    lfs: HashSet<String>,
}

/// A size check first (absent → `missing_object`, above 16 MiB → `too_large`), then the raw bytes
/// of the rest.
fn blob_contents(git: &Git, oids: impl IntoIterator<Item = String>) -> Result<Blobs, GitError> {
    let mut unique: Vec<String> = oids.into_iter().collect();
    unique.sort();
    unique.dedup();
    let sizes = git.object_sizes(&unique)?;
    let mut contents = Contents::new();
    let mut readable = Vec::new();
    for (oid, size) in unique.into_iter().zip(sizes) {
        match size {
            None => {
                contents.insert(oid, Err(IncompleteReason::MissingObject));
            }
            Some(size) if size > MAX_BLOB_BYTES => {
                contents.insert(oid, Err(IncompleteReason::TooLarge));
            }
            Some(_) => readable.push(oid),
        }
    }
    let read = git.read_objects(&readable, |bytes| {
        let digested = Digested {
            digest: file_digest(bytes),
            binary: bytes.iter().take(BINARY_SCAN_BYTES).any(|b| *b == 0),
        };
        (digested, walk::is_lfs_pointer(bytes))
    })?;
    let mut lfs = HashSet::new();
    for (oid, found) in readable.into_iter().zip(read) {
        let content = match found {
            Some((digested, pointer)) => {
                if pointer {
                    lfs.insert(oid.clone());
                }
                Ok(digested)
            }
            None => Err(IncompleteReason::MissingObject),
        };
        contents.insert(oid, content);
    }
    Ok(Blobs { contents, lfs })
}

/// Paths (record-ready text) with `linguist-generated` in the attributes `source` names.
fn generated_paths(
    git: &Git,
    source: AttrSource<'_>,
    paths: &[Vec<u8>],
) -> Result<HashSet<String>, GitError> {
    let flags = git.check_attr(source, paths, &["linguist-generated"])?;
    Ok(paths
        .iter()
        .zip(flags)
        .filter(|(_, set)| set[0])
        .map(|(path, _)| display_path(path))
        .collect())
}

/// Blob-backed entries `(path, mode, oid)` and the paths among them that hold an LFS pointer; a
/// gitlink needs no object and is `submodule`.
fn blob_entries(
    git: &Git,
    items: Vec<Item>,
    unmerged: &HashSet<Vec<u8>>,
) -> Result<(Vec<SideEntry>, Vec<String>), GitError> {
    let blobs = blob_contents(
        git,
        items
            .iter()
            .filter(|(path, mode, _)| *mode != Mode::Gitlink && !unmerged.contains(path))
            .map(|(_, _, oid)| oid.clone()),
    )?;
    let mut lfs = Vec::new();
    let entries = items
        .into_iter()
        .map(|(path, mode, oid)| {
            if unmerged.contains(&path) {
                return entry(&path, mode, Err(IncompleteReason::Unmerged), None);
            }
            let content = if mode == Mode::Gitlink {
                Err(IncompleteReason::Submodule)
            } else {
                blobs.contents[&oid].clone()
            };
            if mode != Mode::Gitlink && mode != Mode::Symlink && blobs.lfs.contains(&oid) {
                lfs.push(display_path(&path));
            }
            entry(&path, mode, content, Some(oid))
        })
        .collect();
    Ok((entries, lfs))
}

/// Paths that can carry attributes: everything but gitlinks.
fn attr_paths(items: &[Item]) -> Vec<Vec<u8>> {
    items
        .iter()
        .filter(|(_, mode, _)| *mode != Mode::Gitlink)
        .map(|(path, _, _)| path.clone())
        .collect()
}

/// Every file of the tree `tree_ish` names (a commit works too).
pub fn read_tree(git: &Git, tree_ish: &str) -> Result<Side, GitError> {
    let items: Vec<Item> = git
        .ls_tree(tree_ish)?
        .into_iter()
        .map(|e| (e.path, e.mode, e.oid))
        .collect();
    let generated = generated_paths(git, AttrSource::Tree(tree_ish), &attr_paths(&items))?;
    let (entries, lfs) = blob_entries(git, items, &HashSet::new())?;
    Ok(Side::from_entries(entries).with_marks(lfs, generated))
}

/// Index entries by path: the stage-0 entry, or for a conflicted path the first stage seen,
/// flagged unmerged.
fn index_items(stages: Vec<IndexEntry>) -> (Vec<Item>, HashSet<Vec<u8>>) {
    let mut by_path: BTreeMap<Vec<u8>, (Mode, String)> = BTreeMap::new();
    let mut unmerged = HashSet::new();
    for e in stages {
        if e.stage > 0 {
            unmerged.insert(e.path.clone());
            by_path.entry(e.path).or_insert((e.mode, e.oid));
        } else {
            by_path.insert(e.path, (e.mode, e.oid));
        }
    }
    let items = by_path
        .into_iter()
        .map(|(path, (mode, oid))| (path, mode, oid))
        .collect();
    (items, unmerged)
}

/// The index as it is; a conflicted path is `unmerged`.
pub fn read_index(git: &Git) -> Result<Side, GitError> {
    read_index_from(git, git.ls_files_stage()?)
}

/// `read_index` over an `ls-files -s` listing the caller already holds.
pub fn read_index_from(git: &Git, stages: Vec<IndexEntry>) -> Result<Side, GitError> {
    let (items, unmerged) = index_items(stages);
    let generated = generated_paths(git, AttrSource::Index, &attr_paths(&items))?;
    let (entries, lfs) = blob_entries(git, items, &unmerged)?;
    Ok(Side::from_entries(entries).with_marks(lfs, generated))
}

/// What reading `path` below the work tree yields (and whether it is an LFS pointer); `None` when
/// nothing is there.
fn read_disk(git: &Git, path: &[u8], fallback: Mode) -> Option<(SideEntry, bool)> {
    let Ok(rel) = std::str::from_utf8(path) else {
        let opaque = entry(path, fallback, Err(IncompleteReason::NonUtf8Path), None);
        return Some((opaque, false));
    };
    match walk::read_file(git.dir(), rel) {
        Ok(o) => Some((
            entry(path, o.mode.unwrap_or(fallback), o.content, None),
            o.lfs,
        )),
        Err(e)
            if matches!(e.kind(), io::ErrorKind::NotFound)
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            None
        }
        Err(_) => Some((
            entry(path, fallback, Err(IncompleteReason::Unreadable), None),
            false,
        )),
    }
}

/// Whether a parent of `path` is a symlink: then nothing is at `path` itself, yet the index entry
/// cannot stand for what a reader would reach through the link.
fn below_symlink(git: &Git, path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
        .any(|p| {
            git.dir()
                .join(p)
                .symlink_metadata()
                .is_ok_and(|m| m.is_symlink())
        })
}

/// The tracked files as they are on disk (a path that vanished is absent; an absent skip-worktree
/// path takes its index entry), plus untracked non-ignored files when `include_untracked`.
pub fn read_worktree(git: &Git, include_untracked: bool) -> Result<Side, GitError> {
    read_worktree_from(git, git.ls_files_stage()?, include_untracked)
}

/// `read_worktree` over an `ls-files -s` listing the caller already holds.
pub fn read_worktree_from(
    git: &Git,
    stages: Vec<IndexEntry>,
    include_untracked: bool,
) -> Result<Side, GitError> {
    let (items, _) = index_items(stages);
    let skip: HashSet<Vec<u8>> = git.ls_files_skip_worktree()?.into_iter().collect();
    let mut entries = Vec::new();
    let mut lfs = Vec::new();
    let mut from_index = Vec::new();
    let mut attrs = attr_paths(&items);
    for (path, mode, oid) in items {
        if mode == Mode::Gitlink {
            // The submodule's own HEAD or edits are not read, so no oid vouches for it: it is
            // always reported modified, never silently unchanged.
            entries.push(entry(&path, mode, Err(IncompleteReason::Submodule), None));
        } else {
            let skipped = skip.contains(&path);
            let name = Path::new(OsStr::from_bytes(&path));
            // A non-UTF-8 name is never opened, so `read_disk` cannot tell that it is absent.
            let unread = skipped
                && std::str::from_utf8(&path).is_err()
                && git.dir().join(name).symlink_metadata().is_err_and(|e| {
                    matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    )
                });
            match read_disk(git, &path, mode).filter(|_| !unread) {
                Some((e, pointer)) => {
                    if pointer {
                        lfs.push(e.path.clone());
                    }
                    entries.push(e);
                }
                None if skipped && !below_symlink(git, name) => from_index.push((path, mode, oid)),
                None => {}
            }
        }
    }
    let (indexed, indexed_lfs) = blob_entries(git, from_index, &HashSet::new())?;
    entries.extend(indexed);
    lfs.extend(indexed_lfs);
    if include_untracked {
        for path in git.ls_files_untracked()? {
            // A nested repository is listed as `dir/` and never descended.
            if let Some(dir) = path.strip_suffix(b"/") {
                let nested = Err(IncompleteReason::NestedRepository);
                entries.push(entry(dir, Mode::File, nested, None));
            } else if let Some((e, pointer)) = read_disk(git, &path, Mode::File) {
                if pointer {
                    lfs.push(e.path.clone());
                }
                entries.push(e);
                attrs.push(path);
            }
        }
    }
    let generated = generated_paths(git, AttrSource::Worktree, &attrs)?;
    Ok(Side::from_entries(entries).with_marks(lfs, generated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::plain_git;
    use std::fs;

    fn git(dir: &Path, args: &[&str]) {
        let out = plain_git(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn digest_of(side: &Side, path: &str) -> String {
        side.get(path).unwrap().content.clone().unwrap().digest
    }

    #[test]
    fn unmerged_and_skip_worktree_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q", "-b", "main"]);
        fs::write(dir.join("conflict.txt"), "base\n").unwrap();
        fs::write(dir.join("skipped.txt"), "indexed\n").unwrap();
        fs::write(dir.join("sparse.txt"), "sparse\n").unwrap();
        fs::write(dir.join("plain.txt"), "plain\n").unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "base"]);
        git(dir, &["checkout", "-q", "-b", "other"]);
        fs::write(dir.join("conflict.txt"), "theirs\n").unwrap();
        git(dir, &["commit", "-q", "-am", "theirs"]);
        git(dir, &["checkout", "-q", "main"]);
        fs::write(dir.join("conflict.txt"), "ours\n").unwrap();
        git(dir, &["commit", "-q", "-am", "ours"]);
        let merge = plain_git(dir).args(["merge", "other"]).output().unwrap();
        assert!(!merge.status.success(), "the merge must conflict");
        for path in ["skipped.txt", "sparse.txt"] {
            git(dir, &["update-index", "--skip-worktree", path]);
        }
        fs::write(dir.join("skipped.txt"), "edited but hidden\n").unwrap();
        fs::remove_file(dir.join("sparse.txt")).unwrap();
        fs::remove_file(dir.join("plain.txt")).unwrap();

        let git = Git::new(&dir.canonicalize().unwrap()).unwrap();
        let index = read_index(&git).unwrap();
        assert_eq!(
            index.get("conflict.txt").unwrap().content,
            Err(IncompleteReason::Unmerged)
        );
        assert_eq!(digest_of(&index, "skipped.txt"), file_digest(b"indexed\n"));
        let worktree = read_worktree(&git, false).unwrap();
        assert_eq!(
            digest_of(&worktree, "skipped.txt"),
            file_digest(b"edited but hidden\n"),
            "a skip-worktree file that is on disk is read from disk"
        );
        assert_eq!(
            digest_of(&worktree, "sparse.txt"),
            file_digest(b"sparse\n"),
            "an absent skip-worktree path takes the index entry"
        );
        assert!(
            worktree.get("plain.txt").is_none(),
            "a deleted file is absent"
        );
        assert_eq!(
            digest_of(&worktree, "conflict.txt"),
            file_digest(&fs::read(dir.join("conflict.txt")).unwrap()),
            "the worktree side reads the conflicted file from disk"
        );
        assert_eq!(worktree.len(), 3);
        assert_eq!(index.len(), 4);
    }

    #[test]
    fn from_entries_keeps_colliding_non_utf8_names() {
        let valid = entry(
            b"a\\xffb",
            Mode::File,
            Ok(Digested {
                digest: "0".repeat(64),
                binary: false,
            }),
            None,
        );
        let raw = entry(
            b"a\xffb",
            Mode::File,
            Ok(Digested {
                digest: "1".repeat(64),
                binary: false,
            }),
            None,
        );
        let side = Side::from_entries(vec![valid, raw]);
        assert_eq!(side.len(), 2);
        assert_eq!(
            side.get("a\\xffb")
                .unwrap()
                .content
                .as_ref()
                .unwrap()
                .digest,
            "0".repeat(64)
        );
        let moved = side.get("a\\xffb\\").unwrap();
        assert!(moved.non_utf8 && !side.get("a\\xffb").unwrap().non_utf8);
        assert_eq!(moved.content.as_ref().unwrap().digest, "1".repeat(64));
    }

    #[test]
    fn non_utf8_tree_names_keep_their_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q", "-b", "main"]);
        fs::write(dir.join(std::ffi::OsStr::from_bytes(b"b\xffd")), "bytes\n").unwrap();
        let sealed = dir.join("sealed");
        fs::create_dir(&sealed).unwrap();
        let absent = std::ffi::OsStr::from_bytes(b"a\xffbsent");
        let unsearchable = Path::new("sealed").join(std::ffi::OsStr::from_bytes(b"c\xffd"));
        fs::write(dir.join(absent), "sparse\n").unwrap();
        fs::write(dir.join(&unsearchable), "indexed\n").unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "x"]);
        for path in [absent, unsearchable.as_os_str()] {
            let status = plain_git(dir)
                .args(["update-index", "--skip-worktree"])
                .arg(path)
                .status()
                .unwrap();
            assert!(status.success());
        }
        fs::remove_file(dir.join(absent)).unwrap();
        let git = Git::new(&dir.canonicalize().unwrap()).unwrap();
        let tree = read_tree(&git, "HEAD").unwrap();
        let e = tree.get("b\\xffd").unwrap();
        assert!(e.non_utf8);
        assert_eq!(e.content.as_ref().unwrap().digest, file_digest(b"bytes\n"));
        let disk = read_worktree(&git, false).unwrap();
        assert_eq!(
            disk.get("b\\xffd").unwrap().content,
            Err(IncompleteReason::NonUtf8Path),
            "disk bytes of a non-UTF-8 path are not read"
        );
        assert_eq!(digest_of(&disk, "a\\xffbsent"), file_digest(b"sparse\n"));

        // Not being able to look is not absence: the index entry must not stand in.
        let mode = |bits| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&sealed, fs::Permissions::from_mode(bits)).unwrap();
        };
        mode(0o000);
        let root = fs::read_dir(&sealed).is_ok();
        let disk = read_worktree(&git, false);
        mode(0o755);
        if !root {
            assert_eq!(
                disk.unwrap().get("sealed/c\\xffd").unwrap().content,
                Err(IncompleteReason::NonUtf8Path)
            );
        } else {
            use std::io::Write as _;
            std::io::stderr()
                .write_all(b"SKIPPED: root searches a mode 000 directory\n")
                .unwrap();
        }
    }
}
