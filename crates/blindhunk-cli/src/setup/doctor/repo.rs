//! The repository and machine domains: file names, a `PATH` lookup, the hardened git and the
//! read-only store. Nothing here opens a file of the repository or runs what it finds.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::ffi::{CString, OsStr, OsString};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use blindhunk_core::doctor::{Domain, DomainName, Item, Status};
use blindhunk_repo::git::{Git, GitError, NoCommit, holds_dot_git, lexical, untrusted_roots};
use blindhunk_repo::record::{Mode, RootKind};
use blindhunk_repo::store::migrate::{CACHE_MIGRATIONS, MIGRATIONS};
use blindhunk_repo::store::readonly::{DbState, ReadOnlyStore};
use blindhunk_repo::store::setup::SETUP_MIGRATIONS;
use blindhunk_repo::store::{Location, StoreError};
use blindhunk_repo::walk;
use blindhunk_runner::plan::RunnerMapping;

use super::Ctx;
use crate::cli::{CliError, ErrorCode};
use crate::render::cell;
use crate::setup::journal::repair_command;
use crate::setup::paths::{RepoRoot, RootUnsure};
use crate::setup::registry::Scope;
use crate::setup::runners;

/// The most packages or manifests that one domain lists.
const MAX_ITEMS: usize = 200;
/// The longest wait for the names of a directory that is no git work tree.
const LIST_LIMIT: Duration = Duration::from_secs(20);
/// The most characters of a message of git, of the store or of a user's file.
const MAX_TEXT: usize = 512;
/// `PATH_MAX`: a remedy keeps the whole of any path that can be opened.
const MAX_PATH: usize = 4096;

const INSTALL_GIT: &str = "install git 2.44 or newer";
const INSTALL_DOCKER: &str = "install Docker 29 or newer so that `docker version` succeeds";
const FIX_GIT: &str = "fix the git problem named in the detail, then rerun blindhunk doctor";
const FIX_STORE: &str = "blindhunk doctor --fix --yes";
const SET_HOME: &str = "set BLINDHUNK_HOME to an absolute directory, then rerun blindhunk doctor";
const WORK_TREE: &str = "run blindhunk doctor in a work tree of this repository";
/// What `ReadOnlyStore` says of a directory or marker that could not be examined.
const UNREAD: &str = "cannot be read";
/// What it says of one that has no marker.
const UNMARKED: &str = "has no .blindhunk-store marker";
const NO_BASE: &str = "git fetch origin, or without that remote create main";
/// Each runner looked up on `PATH`, with what installs it.
const TOOLS: [(&str, &str); 3] = [
    (
        "python3",
        "install Python 3 so that `python3 --version` succeeds",
    ),
    ("node", "install Node.js so that `node --version` succeeds"),
    ("docker", INSTALL_DOCKER),
];
/// The files that make their directory a package, with their language.
const MANIFESTS: [(&str, &str); 4] = [
    ("Cargo.toml", "rust"),
    ("package.json", "javascript"),
    ("pyproject.toml", "python"),
    ("go.mod", "go"),
];
const EXTENSIONS: [(&str, &str); 25] = [
    ("c", "c"),
    ("h", "c"),
    ("cc", "cpp"),
    ("cpp", "cpp"),
    ("hpp", "cpp"),
    ("cs", "csharp"),
    ("go", "go"),
    ("java", "java"),
    ("js", "javascript"),
    ("jsx", "javascript"),
    ("mjs", "javascript"),
    ("cjs", "javascript"),
    ("kt", "kotlin"),
    ("php", "php"),
    ("py", "python"),
    ("pyi", "python"),
    ("rb", "ruby"),
    ("rs", "rust"),
    ("sh", "shell"),
    ("swift", "swift"),
    ("ts", "typescript"),
    ("tsx", "typescript"),
    ("mts", "typescript"),
    ("cts", "typescript"),
    ("svelte", "svelte"),
];
/// The base refs that are asked for: the ID of the item, and the full name, so that a tag of the
/// same name decides nothing.
const BASES: [(&str, &str); 5] = [
    ("origin/HEAD", "refs/remotes/origin/HEAD"),
    ("origin/main", "refs/remotes/origin/main"),
    ("origin/master", "refs/remotes/origin/master"),
    ("main", "refs/heads/main"),
    ("master", "refs/heads/master"),
];

/// `text` cut to `max` characters and escaped to one line.
pub(super) fn bounded(text: &str, max: usize) -> String {
    let mut out = cell(&text.chars().take(max).collect::<String>());
    if text.chars().nth(max).is_some() {
        out.push_str("...");
    }
    out
}

pub(super) fn shown_path(path: &Path) -> String {
    bounded(&path.to_string_lossy(), MAX_PATH)
}

pub(super) fn git_failed(e: GitError) -> CliError {
    CliError::new(ErrorCode::GitFailed, bounded(&e.to_string(), MAX_TEXT))
}

fn gone(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Whether `file`, which `at` describes, is one this user may execute.
fn runnable(file: &Path, at: &std::fs::Metadata) -> bool {
    let Ok(name) = CString::new(file.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `name` is NUL-terminated and alive; `access` only reads it.
    at.is_file() && unsafe { libc::access(name.as_ptr(), libc::X_OK) } == 0
}

pub(super) fn rerun(what: String) -> String {
    format!("{what}, then rerun blindhunk doctor")
}

fn readable(path: &Path) -> String {
    rerun(access(path))
}

/// What the user is to make of `path`, which cannot be read: a directory that has `r` and lacks
/// only `x` is not helped by `chmod u+r`.
fn access(path: &Path) -> String {
    let at = path.metadata();
    let unsearchable = at.is_ok_and(|at| at.is_dir() && at.permissions().mode() & 0o500 == 0o400);
    let shown = shown_path(path);
    if unsearchable {
        format!("make {shown} searchable (`chmod u+x`)")
    } else {
        format!("make {shown} readable")
    }
}

/// git, which is asked nothing more once a run has hit its time limit.
struct Asked {
    git: Git,
    late: Cell<bool>,
}

impl Asked {
    fn new(git: Git) -> Self {
        let late = Cell::new(false);
        Self { git, late }
    }

    /// What `run` gives, or why there is no answer.
    fn ask<T>(&self, run: impl FnOnce(&Git) -> Result<T, GitError>) -> Result<T, String> {
        if self.late.get() {
            return Err("git is not asked again after a run hit its time limit".to_owned());
        }
        run(&self.git).map_err(|e| {
            self.late.set(matches!(e, GitError::TimedOut(_)));
            bounded(&e.to_string(), MAX_TEXT)
        })
    }
}

/// An item that doctor could not decide.
fn unknown(id: &str, detail: String, remedy: impl Into<String>) -> Item {
    Item {
        determined: false,
        detail: Some(detail),
        remedy: Some(remedy.into()),
        ..Item::new(id, Status::Unverified)
    }
}

/// The seven domains, in the order of the report.
pub(super) fn domains(ctx: &Ctx, root: &RepoRoot) -> Result<Vec<Domain>, CliError> {
    let git = match root.kind {
        RootKind::Git => {
            let git = Git::new(&root.path).map_err(git_failed)?;
            // Every later command reads what this one checked.
            git.toplevel().map_err(git_failed)?;
            Some(Asked::new(git))
        }
        RootKind::Directory => None,
    };
    // Of an unsure root, the directory that holds the `.git` is the repository.
    let top = match &root.root_unsure {
        Some(RootUnsure::GitUnavailable { dot_git } | RootUnsure::NotAWorkTree { dot_git, .. }) => {
            dot_git.parent().unwrap_or(&root.path)
        }
        None => &root.path,
    };
    let listing = match &git {
        Some(git) => Listing::of_git(&root.path, git, LIST_LIMIT),
        None => Listing::of_directory(&root.path, LIST_LIMIT),
    };
    let domain = Domain::new;
    Ok(vec![
        domain(DomainName::Vcs, vec![vcs(root)]),
        domain(DomainName::Packages, listing.packages(&root.path)),
        domain(DomainName::Languages, listing.languages()),
        domain(DomainName::Manifests, listing.manifests(&root.path)),
        domain(DomainName::Runners, runners(ctx, &root.path, top)),
        domain(DomainName::Baselines, baselines(root, git.as_ref())),
        domain(DomainName::Permissions, vec![permissions(&ctx.data)]),
    ])
}

/// Whether `dir` looks like a bare repository, by `lstat` alone.
fn bare(dir: &Path) -> bool {
    let is_dir = |name| dir.join(name).symlink_metadata().map(|at| at.is_dir());
    matches!(is_dir("HEAD"), Ok(false))
        && matches!(is_dir("objects"), Ok(true))
        && matches!(is_dir("refs"), Ok(true))
}

fn unsure_remedy(unsure: &RootUnsure) -> String {
    match unsure {
        RootUnsure::GitUnavailable { .. } => INSTALL_GIT.to_owned(),
        RootUnsure::NotAWorkTree { dot_git, .. } => format!(
            "make git find the work tree of {} (core.bare, a damaged .git) or leave .git/, then rerun blindhunk doctor",
            shown_path(dot_git.parent().unwrap_or(dot_git))
        ),
    }
}

fn vcs(root: &RepoRoot) -> Item {
    let item = |status| Item {
        path: Some(shown_path(&root.path)),
        ..Item::new("git", status)
    };
    let Some(unsure) = &root.root_unsure else {
        return match root.kind {
            RootKind::Git => item(Status::Available),
            RootKind::Directory if root.path.ancestors().any(bare) => Item {
                determined: false,
                remedy: Some(WORK_TREE.to_owned()),
                ..item(Status::Unverified)
            },
            RootKind::Directory => {
                let remedy = match Git::new(&root.path) {
                    Err(GitError::Unavailable) => INSTALL_GIT.to_owned(),
                    _ => format!("run git init in {}", shown_path(&root.path)),
                };
                Item {
                    remedy: Some(remedy),
                    ..item(Status::Missing)
                }
            }
        };
    };
    let remedy = Some(unsure_remedy(unsure));
    match unsure {
        RootUnsure::GitUnavailable { .. } => Item {
            remedy,
            ..item(Status::Missing)
        },
        RootUnsure::NotAWorkTree { why, .. } => Item {
            determined: false,
            detail: Some(bounded(why, MAX_TEXT)),
            remedy,
            ..item(Status::Unverified)
        },
    }
}

/// What `work` gives, or `None` when it takes longer than `limit`; no time at all gives up at once.
fn limited<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    if limit.is_zero() {
        return None;
    }
    let (send, receive) = mpsc::channel();
    // shortcut: a walk past the limit is left running, not stopped; it ends with the process. A
    // walk that can be cancelled is needed once something long-lived calls this.
    std::thread::spawn(move || drop(send.send(work())));
    receive.recv_timeout(limit).ok()
}

/// What is missing when a walk was given up.
fn late(limit: Duration, remedy: String) -> Item {
    let why = format!(
        "the walk of the directories did not finish within {} s: files may be missing",
        limit.as_secs()
    );
    incomplete(why, remedy)
}

/// What is missing when the paths `unseen` were not looked into.
fn unseen_gap(unseen: &BTreeSet<PathBuf>) -> Option<Item> {
    let first = shown_path(unseen.first()?);
    let why = format!(
        "paths not looked into: {}, the first is {first}",
        unseen.len()
    );
    let remedy = rerun(format!("make {first} a readable path with a UTF-8 name"));
    Some(incomplete(why, remedy))
}

/// Whether what `at` describes at `path` is a regular file, or a link whose target is one.
fn file_at(path: &Path, at: &std::fs::Metadata) -> io::Result<bool> {
    if !at.is_symlink() {
        return Ok(at.is_file());
    }
    match path.metadata() {
        Ok(target) => Ok(target.is_file()),
        Err(e) if gone(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The directories among `entries`, and whether every entry was read.
fn directories(
    entries: impl Iterator<Item = io::Result<(OsString, bool)>>,
) -> (Vec<OsString>, bool) {
    let mut complete = true;
    let found = entries
        .filter_map(|entry| match entry {
            Ok((name, dir)) => dir.then_some(name),
            Err(_) => {
                complete = false;
                None
            }
        })
        .collect();
    (found, complete)
}

/// The directories of a work tree that cannot be listed, those in `skip` apart. Git leaves out
/// what is untracked in them and says so only on stderr.
fn closed(root: &Path, skip: &BTreeSet<Vec<u8>>) -> Vec<PathBuf> {
    let mut unseen = Vec::new();
    let mut open = vec![PathBuf::new()];
    while let Some(dir) = open.pop() {
        let at = root.join(&dir);
        let Ok(entries) = std::fs::read_dir(&at) else {
            unseen.push(at);
            continue;
        };
        let entries =
            entries.map(|entry| entry.and_then(|e| Ok((e.file_name(), e.file_type()?.is_dir()))));
        let (found, complete) = directories(entries);
        if !complete {
            unseen.push(at);
        }
        for name in found {
            if name == ".git" || installed(&name.to_string_lossy()) {
                continue;
            }
            let below = dir.join(name);
            let mut key = below.as_os_str().as_bytes().to_vec();
            key.push(b'/');
            if !skip.contains(&key) {
                open.push(below);
            }
        }
    }
    unseen
}

/// Whether a directory above `path` is a link. `seen` keeps the answer for each directory, so
/// that `is_link` is asked about it once.
fn below_link(
    path: &Path,
    seen: &mut HashMap<PathBuf, bool>,
    is_link: impl Fn(&Path) -> bool,
) -> bool {
    let above = path.ancestors().skip(1);
    let dirs = above.take_while(|dir| !dir.as_os_str().is_empty());
    let new: Vec<&Path> = dirs
        .clone()
        .take_while(|dir| !seen.contains_key(*dir))
        .collect();
    let known = dirs.clone().nth(new.len());
    let mut below = known.is_some_and(|dir| seen.get(dir) == Some(&true));
    for dir in new.into_iter().rev() {
        below = below || is_link(dir);
        seen.insert(dir.to_owned(), below);
    }
    below
}

/// Of the `paths` of git below `root`: the files that are there, and what cannot be told.
fn present(root: &Path, paths: Vec<Vec<u8>>) -> (BTreeSet<String>, BTreeSet<PathBuf>) {
    let (mut names, mut unseen) = (BTreeSet::new(), BTreeSet::new());
    let mut seen = HashMap::new();
    let is_link = |dir: &Path| {
        root.join(dir)
            .symlink_metadata()
            .is_ok_and(|m| m.is_symlink())
    };
    for path in paths {
        if installed(&String::from_utf8_lossy(&path)) {
            continue;
        }
        let full = root.join(OsStr::from_bytes(&path));
        // Below a link, what is there is not the tracked file.
        if below_link(Path::new(OsStr::from_bytes(&path)), &mut seen, is_link) {
            continue;
        }
        match full.symlink_metadata().and_then(|at| file_at(&full, &at)) {
            Ok(true) => match String::from_utf8(path) {
                Ok(name) => {
                    names.insert(name);
                }
                Err(_) => {
                    unseen.insert(full);
                }
            },
            Ok(false) => {}
            Err(e) if gone(&e) => {}
            Err(_) => {
                unseen.insert(full);
            }
        }
    }
    (names, unseen)
}

/// The file names below the root, `/`-separated and relative, and what is missing from them.
#[derive(Default)]
struct Listing {
    names: BTreeSet<String>,
    gap: Option<Item>,
}

/// Installed dependencies are no part of the repository.
fn installed(name: &str) -> bool {
    name.split('/')
        .any(|part| part == "node_modules" || part == ".venv")
}

fn incomplete(detail: String, remedy: impl Into<String>) -> Item {
    // No relative path starts with a `/`, so no member has this ID.
    unknown("/incomplete", detail, remedy)
}

impl Listing {
    fn of_git(root: &Path, git: &Asked, limit: Duration) -> Self {
        let failed = |why: String| incomplete(format!("git cannot list the files: {why}"), FIX_GIT);
        let (mut paths, mut gap) = (Vec::new(), None);
        // Git names an ignored directory and a nested repository with a trailing `/`.
        let mut skip = BTreeSet::new();
        match git.ask(Git::ls_files_stage) {
            Ok(all) => {
                for mut entry in all {
                    if entry.mode == Mode::Gitlink {
                        entry.path.push(b'/');
                        skip.insert(entry.path);
                    } else {
                        paths.push(entry.path);
                    }
                }
            }
            Err(why) => gap = Some(failed(why)),
        }
        match git.ask(Git::ls_files_untracked) {
            Ok(all) => {
                let (nested, files): (Vec<_>, Vec<_>) =
                    all.into_iter().partition(|path| path.ends_with(b"/"));
                skip.extend(nested);
                paths.extend(files);
            }
            Err(why) => gap = Some(failed(why)),
        }
        let mut walk_too = false;
        if gap.is_none() {
            match git.ask(Git::ls_files_ignored) {
                Ok(ignored) => {
                    skip.extend(ignored);
                    walk_too = true;
                }
                Err(why) => gap = Some(failed(why)),
            }
        }
        let at = root.to_owned();
        let seen = limited(limit, move || {
            let (names, mut unseen) = present(&at, paths);
            if walk_too {
                unseen.extend(closed(&at, &skip));
            }
            (names, unseen)
        });
        match seen {
            Some((names, unseen)) => Self {
                names,
                gap: gap.or_else(|| unseen_gap(&unseen)),
            },
            None => {
                let remedy = rerun(format!(
                    "add the large untracked directories below {} to .gitignore or remove them",
                    shown_path(root)
                ));
                Self {
                    gap: Some(late(limit, remedy)),
                    ..Self::default()
                }
            }
        }
    }

    fn of_directory(root: &Path, limit: Duration) -> Self {
        let at = root.to_owned();
        limited(limit, move || Self::walked(&at)).unwrap_or_else(|| {
            let remedy = format!(
                "run blindhunk doctor in a directory with fewer files than {}",
                shown_path(root)
            );
            Self {
                gap: Some(late(limit, remedy)),
                ..Self::default()
            }
        })
    }

    fn walked(root: &Path) -> Self {
        let mut listing = Self::default();
        let mut unseen = BTreeSet::new();
        let mut open = vec![String::new()];
        while let Some(prefix) = open.pop() {
            let all = match walk::list_names(&root.join(&prefix)) {
                Ok(all) => all,
                Err(e) if prefix.is_empty() => {
                    let why = format!("cannot be listed: {}", bounded(&e.to_string(), MAX_TEXT));
                    listing.gap = Some(incomplete(why, readable(root)));
                    return listing;
                }
                Err(_) => {
                    unseen.insert(root.join(&prefix));
                    continue;
                }
            };
            for name in all {
                let name = format!("{prefix}{name}");
                if installed(&name) {
                    continue;
                }
                let path = root.join(&name);
                let seen = path.symlink_metadata().and_then(|at| {
                    if !at.is_dir() {
                        return Ok(file_at(&path, &at)?.then_some(false));
                    }
                    // Without a `.git` that can be seen, the directory could not be listed.
                    path.join(".git").symlink_metadata()?;
                    // A nested repository is one of its own. `list_names` stops at an empty
                    // `.git` too, which makes none.
                    Ok((!holds_dot_git(&path)).then_some(true))
                });
                match seen {
                    Ok(Some(true)) => open.push(format!("{name}/")),
                    Ok(Some(false)) => {
                        listing.names.insert(name);
                    }
                    Ok(None) => {}
                    // Also a name that is not UTF-8: nothing is at what it reads as.
                    Err(_) => {
                        unseen.insert(path);
                    }
                }
            }
        }
        listing.gap = unseen_gap(&unseen);
        listing
    }

    /// The directories below the root that hold a manifest.
    fn packages(&self, root: &Path) -> Vec<Item> {
        let found = self.names.iter().filter_map(|name| {
            let (dir, file) = name.rsplit_once('/')?;
            MANIFESTS.iter().any(|(m, _)| *m == file).then_some(dir)
        });
        self.paths(root, found.collect())
    }

    fn manifests(&self, root: &Path) -> Vec<Item> {
        let found = self.names.iter().map(String::as_str).filter(|name| {
            let file = name.rsplit('/').next().unwrap_or(name);
            MANIFESTS.iter().any(|(m, _)| *m == file)
        });
        self.paths(root, found.collect())
    }

    fn languages(&self) -> Vec<Item> {
        let found: BTreeSet<&str> = self
            .names
            .iter()
            .filter_map(|name| {
                let file = name.rsplit('/').next().unwrap_or(name);
                let extension = file.rsplit_once('.').map(|(_, extension)| extension);
                let by_manifest = MANIFESTS.iter().find(|(m, _)| *m == file);
                by_manifest
                    .or_else(|| EXTENSIONS.iter().find(|(x, _)| Some(*x) == extension))
                    .map(|(_, language)| *language)
            })
            .collect();
        let items = found
            .into_iter()
            .map(|language| Item::new(language, Status::Available));
        items.chain(self.gap.clone()).collect()
    }

    /// The first [`MAX_ITEMS`] of `found`, then what was left out.
    fn paths(&self, root: &Path, found: BTreeSet<&str>) -> Vec<Item> {
        let left = found.len().saturating_sub(MAX_ITEMS);
        let mut items: Vec<Item> = found
            .into_iter()
            .take(MAX_ITEMS)
            .map(|path| {
                let path = bounded(path, MAX_PATH);
                Item {
                    path: Some(path.clone()),
                    ..Item::new(path, Status::Available)
                }
            })
            .collect();
        if left > 0 {
            let why = format!("{left} more are not listed: the report holds {MAX_ITEMS}");
            let remedy = format!("list the files below {} to see the rest", shown_path(root));
            items.push(unknown("/truncated", why, remedy));
        }
        items.extend(self.gap.clone());
        items
    }
}

/// What a `PATH` lookup found.
enum Lookup {
    At(PathBuf),
    /// Not found, and this entry could not be examined.
    Unexamined(PathBuf),
    /// Not found; `skipped` when something was not looked at because a repository holds it.
    Absent {
        skipped: bool,
    },
}

/// `program` in the absolute entries of `path`, never one that `inside` claims, by the entry as
/// written or resolved, or by where the file leads. Only `stat`: nothing is run.
fn lookup(path: &OsStr, program: &str, inside: impl Fn(&Path) -> bool) -> Lookup {
    let (mut unexamined, mut skipped) = (None, false);
    for entry in std::env::split_paths(path).filter(|entry| entry.is_absolute()) {
        if inside(&lexical(&entry)) {
            skipped = true;
            continue;
        }
        let seen = entry.canonicalize().and_then(|dir| {
            if inside(&dir) {
                return Ok((None, true));
            }
            let file = dir.join(program);
            if !runnable(&file, &file.metadata()?) {
                return Ok((None, false));
            }
            let distrusted = inside(&file.canonicalize()?);
            Ok(((!distrusted).then_some(file), distrusted))
        });
        match seen {
            Ok((Some(file), _)) => return Lookup::At(file),
            Ok((None, distrusted)) => skipped |= distrusted,
            Err(e) if gone(&e) => {}
            Err(_) => unexamined = unexamined.or(Some(entry)),
        }
    }
    unexamined.map_or(Lookup::Absent { skipped }, Lookup::Unexamined)
}

fn tool(program: &str, install: &str, found: Lookup) -> Item {
    let item = |status| Item {
        version: Some("unknown".to_owned()),
        ..Item::new(program, status)
    };
    let remedy = Some(install.to_owned());
    match found {
        // Its presence says nothing about the daemon, which is not asked.
        Lookup::At(file) if program == "docker" => Item {
            determined: false,
            detail: Some("the daemon is not asked".to_owned()),
            path: Some(shown_path(&file)),
            remedy,
            ..item(Status::Unverified)
        },
        Lookup::At(file) => Item {
            path: Some(shown_path(&file)),
            ..item(Status::Available)
        },
        Lookup::Unexamined(entry) => Item {
            determined: false,
            detail: Some(format!(
                "the PATH entry {} cannot be examined",
                shown_path(&entry)
            )),
            remedy,
            ..item(Status::Unverified)
        },
        Lookup::Absent { skipped } => Item {
            detail: skipped.then(|| "a PATH entry inside a repository was skipped".to_owned()),
            remedy,
            ..item(Status::Missing)
        },
    }
}

/// A user mapping: by its program file, unless the program is a path in an image.
fn mapping(mapping: &RunnerMapping) -> Item {
    let item = |status| Item {
        path: Some(bounded(&mapping.program, MAX_PATH)),
        version: Some("unknown".to_owned()),
        ..Item::new(format!("mapping:{}", mapping.id), status)
    };
    let remedy = Some(bounded(&mapping.remedy, MAX_TEXT));
    let undecided = |detail| Item {
        determined: false,
        detail: Some(detail),
        remedy: remedy.clone(),
        ..item(Status::Unverified)
    };
    if mapping.image.is_some() {
        return undecided("the program is in the image, which is not looked at".to_owned());
    }
    match std::fs::metadata(&mapping.program) {
        Ok(at) if runnable(Path::new(&mapping.program), &at) => item(Status::Available),
        Ok(_) => Item {
            detail: Some("is not an executable file".to_owned()),
            remedy,
            ..item(Status::Missing)
        },
        Err(e) if gone(&e) => Item {
            remedy,
            ..item(Status::Missing)
        },
        Err(e) => undecided(bounded(&e.to_string(), MAX_TEXT)),
    }
}

/// The mappings of the user's `runners.toml`, or why it gives none.
fn mappings(config_dir: &Path) -> Vec<Item> {
    let failed = match runners::load(config_dir) {
        Ok(all) => return all.iter().map(mapping).collect(),
        Err(failed) => failed,
    };
    let file = shown_path(&config_dir.join("runners.toml"));
    let remedy = match &failed.key {
        Some(key) => format!("fix {key} in {file}"),
        None => format!("fix {file}"),
    };
    // A file that could not be read may be a good one.
    let determined = failed.code != ErrorCode::IoError;
    let status = if determined {
        Status::Incompatible
    } else {
        Status::Unverified
    };
    vec![Item {
        determined,
        detail: Some(bounded(&failed.message, MAX_PATH)),
        path: Some(file),
        remedy: Some(remedy),
        ..Item::new("user-runners.toml", status)
    }]
}

/// The `runners.toml` files of the repository at `top`. They are never opened.
fn planted(top: &Path, config_dir: Option<&Path>) -> impl Iterator<Item = Item> {
    let remedy = match config_dir {
        Some(dir) => format!("move it to {}", shown_path(&dir.join("runners.toml"))),
        None => "set BLINDHUNK_HOME to an absolute directory, then move it to config/runners.toml below it"
            .to_owned(),
    };
    // Run in the configuration directory, the user's own file is found here too.
    let own = config_dir.map(|dir| {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
        dir.join("runners.toml")
    });
    ["runners.toml", ".blindhunk/runners.toml"]
        .into_iter()
        .filter_map(move |name| {
            if own == Some(top.join(name)) {
                return None;
            }
            let seen = match top.join(name).symlink_metadata() {
                Err(e) if gone(&e) => return None,
                seen => seen.is_ok(),
            };
            let status = if seen {
                Status::Untrusted
            } else {
                Status::Unverified
            };
            Some(Item {
                determined: seen,
                detail: Some("a repository never sets runners; it is not read".to_owned()),
                path: Some(shown_path(&top.join(name))),
                remedy: Some(remedy.clone()),
                ..Item::new(name, status)
            })
        })
}

/// Each tool, by a `PATH` lookup that takes nothing from the repository or from what `git.rs`
/// distrusts.
fn tools(ctx: &Ctx, root: &Path, top: &Path) -> Vec<Item> {
    let distrusted = untrusted_roots(root).and_then(|mut all| {
        all.extend(untrusted_roots(&ctx.cwd)?);
        Ok(all)
    });
    let each = TOOLS.iter();
    match distrusted {
        Ok(all) => {
            let inside = |path: &Path| {
                path.starts_with(root)
                    || path.starts_with(top)
                    || all.iter().any(|held| path.starts_with(held))
            };
            each.map(|(program, install)| {
                tool(program, install, lookup(&ctx.path, program, inside))
            })
            .collect()
        }
        Err(e) => {
            let why = bounded(&e.to_string(), MAX_TEXT);
            each.map(|(program, _)| Item {
                version: Some("unknown".to_owned()),
                ..unknown(program, why.clone(), FIX_GIT)
            })
            .collect()
        }
    }
}

fn runners(ctx: &Ctx, root: &Path, top: &Path) -> Vec<Item> {
    let mut items = tools(ctx, root, top);
    let config_dir = match &ctx.config_dir {
        Ok(dir) => {
            items.extend(mappings(dir));
            Some(dir.as_path())
        }
        Err(e) => {
            let why = bounded(&e.to_string(), MAX_TEXT);
            items.push(unknown("user-runners.toml", why, SET_HOME));
            None
        }
    };
    items.extend(planted(top, config_dir));
    items
}

/// Whether the history is whole, and which base refs resolve.
fn baselines(root: &RepoRoot, git: Option<&Asked>) -> Vec<Item> {
    let Some(git) = git else {
        // Without a `.git` there is nothing to compare with.
        let unsure = root.root_unsure.iter();
        return unsure
            .map(|unsure| Item {
                determined: false,
                remedy: Some(unsure_remedy(unsure)),
                ..Item::new("history", Status::Unverified)
            })
            .collect();
    };
    let failed = |id, why| unknown(id, why, FIX_GIT);
    let missing = |id, remedy: &str| Item {
        remedy: Some(remedy.to_owned()),
        ..Item::new(id, Status::Missing)
    };
    // A file that is there and that git passes over may be one it cannot read. Nothing is opened.
    let there = |file: &Path| match file.symlink_metadata() {
        Ok(at) => !at.is_dir(),
        Err(e) => !gone(&e),
    };
    let unread = |id, file: &Path| {
        let file_shown = shown_path(file);
        let why = format!("{file_shown} is there and git does not read it");
        unknown(id, why, rerun(format!("make git read {file_shown}")))
    };
    let shallow = git.ask(Git::is_shallow);
    let common = git.ask(Git::common_dir);
    let history = match shallow {
        Ok(false) => match &common {
            Ok(common) if there(&common.join("shallow")) => {
                unread("history", &common.join("shallow"))
            }
            Ok(_) => Item::new("history", Status::Available),
            Err(why) => failed("history", why.clone()),
        },
        Ok(true) => missing("history", "git fetch --unshallow"),
        Err(why) => failed("history", why),
    };
    let mut items = vec![history];
    let mut unread_table = None;
    for (base, name) in BASES {
        // Only a ref of exactly this name counts, whatever else `rev-parse` would take for it.
        let exact = git.ask(|git| git.has_exact_ref(name));
        let found = match &exact {
            Ok(true) => git.ask(|git| git.rev_parse_commit(name)),
            Ok(false) => Ok(None),
            Err(why) => Err(why.clone()),
        };
        match found {
            Ok(Some(_)) => {
                items.push(Item::new(base, Status::Available));
                continue;
            }
            Ok(None) => {}
            Err(why) => {
                items.push(failed(base, why));
                continue;
            }
        }
        let common = match &common {
            Ok(common) => common,
            Err(why) => {
                items.push(failed(base, why.clone()));
                continue;
            }
        };
        let why = match exact {
            Ok(true) => git.ask(|git| git.why_no_commit(name)),
            _ => git.ask(|git| git.why_unresolved(name)),
        };
        match why {
            Ok(NoCommit::NoObject) => items.push(no_object(base, name, common)),
            Ok(why) => {
                // A reftable that cannot be read is silent but for HEAD.
                let table = common.join("reftable");
                if why == NoCommit::NoHead && table.symlink_metadata().is_ok() {
                    unread_table = Some(table);
                }
                let file = common.join(name);
                // A reftable holds a symbolic ref whose target is gone without a file of it.
                if why != NoCommit::Dangling && !there(&file) {
                    continue;
                }
                let mut item = unread(base, &file);
                // The symref outlives its target when the remote renames its default.
                if base == "origin/HEAD" {
                    item.remedy = Some(rerun(format!(
                        "run `git fetch origin`, then `git remote set-head origin --auto`; if git cannot lock the ref, delete {} first",
                        shown_path(&file)
                    )));
                } else if why == NoCommit::Dangling && !there(&file) {
                    // A reftable has no file to make readable.
                    item.remedy = Some(rerun(format!("run `git symbolic-ref -d {name}`")));
                }
                items.push(item);
            }
            Err(why) => items.push(failed(base, why)),
        }
    }
    if items.len() == 1 {
        items.push(match unread_table {
            Some(table) => {
                let why = "git cannot read the refs".to_owned();
                unknown("base", why, readable(&table))
            }
            None => missing("base", NO_BASE),
        });
    }
    items
}

/// git names an ID for `base` and cannot give its commit: the ref is there.
fn no_object(base: &str, name: &str, common: &Path) -> Item {
    let repair = if base.starts_with("origin/") {
        // git fetches nothing while a local branch lacks its commit.
        format!(
            "run `git update-ref -d {name}` and, once every local branch has its commit, `git fetch origin`"
        )
    } else {
        format!("run `git update-ref {name} <commit>`")
    };
    let objects = shown_path(&common.join("objects"));
    let remedy = format!("make {objects} readable; if the object is missing, {repair}");
    let why = format!("git cannot give the commit that {base} names");
    unknown(base, why, rerun(remedy))
}

/// The newest schema of the database named `path`, when it is one.
fn latest(path: &Path) -> Option<u32> {
    let migrations = match path.file_name()?.to_str()? {
        "history.sqlite" => &MIGRATIONS,
        "cache.sqlite" => &CACHE_MIGRATIONS,
        "setup.sqlite" => &SETUP_MIGRATIONS,
        _ => return None,
    };
    migrations.last().map(|migration| migration.version)
}

/// What brings back a database that does not read, before anything of it is given up.
fn recovery(db: &Path) -> String {
    let dir = db.parent().unwrap_or(db);
    let (step, lost) = match db.file_name().and_then(OsStr::to_str) {
        Some("history.sqlite") => {
            let id = dir.file_name().unwrap_or_default().to_string_lossy();
            let step = format!(
                "in the directory of {}, run `blindhunk snapshot --capture-task-start` if it is a git work tree, else the command that was interrupted there; only if that fails, ",
                bounded(&id, MAX_TEXT)
            );
            (step, "its run history and task starts")
        }
        // A capture never opens a cache; this command repairs every one.
        Some("cache.sqlite") => {
            let step = "run `blindhunk cache repair`; only if that fails, ".to_owned();
            (step, "cached results")
        }
        // `install repair` opens the journal of its scope for writing, pending install or not.
        _ => {
            let id = dir.file_name().unwrap_or_default().to_string_lossy();
            let step = if id == "user" {
                "run `blindhunk install repair --scope user --yes`, which also ends an unfinished install and creates deleted blocks again; only if that fails, ".to_owned()
            } else {
                let id = bounded(&id, MAX_TEXT);
                format!(
                    "in the directory of {id}, run `blindhunk install repair --yes`, which also ends an unfinished install and creates deleted blocks again; only if that fails, "
                )
            };
            (step, "its approvals and the record of what is installed")
        }
    };
    format!(
        "close other blindhunk processes and copy {} elsewhere, then {step}move {} with its -wal and -shm aside, which loses {lost}",
        shown_path(dir),
        shown_path(db)
    )
}

/// What to do about `path` of the store, a database or what stands where one or a sidecar belongs,
/// that could not be judged for `reason`.
fn database_remedy(reason: &str, path: &Path) -> String {
    match reason {
        "symlink" => rerun(link_remedy(path)),
        "wrong_type" => rerun(format!("move {} aside", shown_path(path))),
        "newer_schema" => "upgrade blindhunk".to_owned(),
        // Nothing is wrong with the file.
        "store_changed" | "busy" => rerun("close other blindhunk processes".to_owned()),
        "unreadable" if refused(path) => readable(shut(path)),
        _ => recovery(path),
    }
}

/// Whether the user is refused the read of `path`.
fn refused(path: &Path) -> bool {
    let open = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    open.is_err_and(|e| e.kind() == ErrorKind::PermissionDenied)
}

/// The closed directory that keeps `path` from being examined, else `path` itself.
fn shut(path: &Path) -> &Path {
    let hidden = |p: &Path| matches!(p.symlink_metadata(), Err(e) if e.kind() == ErrorKind::PermissionDenied);
    path.ancestors().find(|p| !hidden(p)).unwrap_or(path)
}

/// What of the store directory `dir` cannot be read: its marker when that is there.
pub(in crate::setup) fn unread_named(dir: &Path) -> PathBuf {
    let marker = dir.join(".blindhunk-store");
    match marker.symlink_metadata() {
        Ok(_) => marker,
        Err(_) => dir.to_owned(),
    }
}

/// The directory of a store that cannot be opened, and what to do about it.
pub(in crate::setup) fn unopened(location: &Location) -> (&Path, String) {
    let failed = |dir: &&PathBuf| matches!(dir.symlink_metadata(), Err(e) if e.kind() != ErrorKind::NotFound);
    let dir = [&location.data, &location.cache].into_iter().find(failed);
    let dir = dir.unwrap_or(&location.data);
    // Not only a closed directory: a parent may be a file, or the variable may be wrong.
    let remedy = format!(
        "set BLINDHUNK_HOME to an absolute directory, or {}",
        access(shut(dir))
    );
    (dir, rerun(remedy))
}

/// What the `store` item says of the journal at `db`, for a fix whose query of it ended in
/// `failed`. `again` asks that query once more: an open reads neither the table nor its rows.
pub(in crate::setup) fn journal_remedy(
    location: &Location,
    db: &Path,
    failed: ErrorCode,
    again: impl FnOnce() -> Option<CliError>,
) -> String {
    let Ok(store) = ReadOnlyStore::open(location) else {
        return unopened(location).1;
    };
    let files = ["", "-wal", "-shm"].map(|end| db.with_file_name(format!("setup.sqlite{end}")));
    let found = files.iter();
    let found: Vec<_> = found
        .filter_map(|f| Some((f, f.symlink_metadata().ok()?)))
        .collect();
    // As `permissions`: modes come first, then types, then what a read gives.
    let loose = |at: &std::fs::Metadata| at.permissions().mode() & 0o7777 != 0o600;
    if found.iter().any(|(_, at)| at.is_file() && loose(at)) {
        return FIX_STORE.to_owned();
    }
    if let Some((file, at)) = found.iter().find(|(_, at)| !at.is_file()) {
        let reason = if at.is_symlink() {
            "symlink"
        } else {
            "wrong_type"
        };
        return database_remedy(reason, file);
    }
    // The cause is known, and another look would wait for the lock once more.
    if failed == ErrorCode::StoreBusy {
        return database_remedy("busy", db);
    }
    match store.db(db, latest(db).unwrap_or_default(), |_| Ok(())) {
        DbState::Newer { .. } => database_remedy("newer_schema", db),
        DbState::Unverified { reason } => database_remedy(reason, db),
        DbState::Absent | DbState::Open(()) => match again() {
            // It fails again, and not for another process: the file is at fault.
            Some(e)
                if e.code != ErrorCode::StoreBusy && !e.message.contains("without changing it") =>
            {
                database_remedy("unreadable", db)
            }
            // What failed has passed: nothing is wrong with the file.
            _ => database_remedy("busy", db),
        },
    }
}

/// What to do about the link at `path`, which is where a store file or directory belongs.
fn link_remedy(path: &Path) -> String {
    let shown = shown_path(path);
    let there = |db: &Path, suffix: &str| {
        let mut name = db.as_os_str().to_owned();
        name.push(suffix);
        !matches!(Path::new(&name).symlink_metadata(), Err(e) if gone(&e))
    };
    // What lies beside a database link would be replayed or rolled back into, or deleted with,
    // whatever takes the database's name.
    let ends = ["-wal", "-shm", "-journal"];
    let taken = latest(path).is_some() && ends.iter().any(|end| there(path, end));
    let beside = if there(path, "-journal") {
        format!("{shown}-wal, {shown}-shm and {shown}-journal")
    } else {
        format!("{shown}-wal and {shown}-shm")
    };
    // A journal is never written through a link, so a `-wal` beside it is the moved database's
    // own when the target has none. A history and a cache are written through theirs: stale.
    let journal = path.ends_with("setup.sqlite") && there(path, "-wal");
    // An empty regular `-wal` holds nothing, as for `approval::leftover`.
    let holds_log = |db: &Path| {
        let mut name = db.as_os_str().to_owned();
        name.push("-wal");
        match Path::new(&name).symlink_metadata() {
            Ok(log) => !log.is_file() || log.len() > 0,
            Err(e) => !gone(&e),
        }
    };
    match path.metadata() {
        Ok(at) => match path.canonicalize() {
            // SQLite keeps the `-wal` and `-shm` of a linked database beside its target.
            Ok(target) if at.is_file() && latest(path).is_some() => {
                let dir = shown_path(target.parent().unwrap_or(&target));
                let from = shown_path(&target);
                let moves = format!(
                    "then move {from} in place of the link {shown}, and {from}-wal and {from}-shm, where they are, to {shown}-wal and {shown}-shm"
                );
                let held = shown_path(path.parent().unwrap_or(path));
                if journal && !holds_log(&target) {
                    let in_user = path.parent().is_some_and(|dir| dir.ends_with("user"));
                    let scope = if in_user { Scope::User } else { Scope::Project };
                    let repair = repair_command(scope);
                    let first = if there(path, "-journal") {
                        format!("move {shown}-journal aside, then ")
                    } else {
                        String::new()
                    };
                    format!(
                        "close other blindhunk processes and copy {dir} and {held} elsewhere, then {first}move {from} in place of the link {shown} and leave {shown}-wal and {shown}-shm where they are; only if the database cannot be read with them, run `{repair} --yes`, and only if that fails too, go back to the copies and move those two aside first"
                    )
                } else if taken {
                    format!(
                        "close other blindhunk processes and copy {dir} and {held} elsewhere, then move {beside}, where they are, aside, {moves}"
                    )
                } else {
                    format!("close other blindhunk processes and copy {dir} elsewhere, {moves}")
                }
            }
            _ => format!("replace the link {shown} with what it leads to"),
        },
        Err(e) if gone(&e) || e.raw_os_error() == Some(libc::ELOOP) => {
            if taken {
                format!(
                    "close other blindhunk processes, then move {beside}, where they are, and the link {shown} aside"
                )
            } else {
                format!("move {shown} aside")
            }
        }
        Err(_) => format!("make what the link {shown} leads to readable"),
    }
}

fn store_item(status: Status) -> Item {
    Item::new("store", status)
}

/// The store cannot be judged while `path` cannot be examined.
fn unexaminable(path: &Path, detail: Option<String>) -> Item {
    Item {
        determined: false,
        detail,
        path: Some(shown_path(path)),
        remedy: Some(readable(shut(path))),
        ..store_item(Status::Unverified)
    }
}

/// The one item of the store: the gravest of what is wrong with it. No database is opened while a
/// mode or the type of an entry is wrong.
fn permissions(location: &Result<Location, StoreError>) -> Item {
    let location = match location {
        Ok(location) => location,
        Err(e) => return unknown("store", bounded(&e.to_string(), MAX_PATH), SET_HOME),
    };
    let store = match ReadOnlyStore::open(location) {
        Ok(store) => store,
        Err(e) => {
            let (dir, remedy) = unopened(location);
            return Item {
                remedy: Some(remedy),
                ..unexaminable(dir, Some(bounded(&e.to_string(), MAX_PATH)))
            };
        }
    };
    let unmarked = store.unmarked();
    // What was seen to be wrong comes before what could not be seen.
    let seen = unmarked.iter().find(|u| u.reason != UNREAD);
    if let Some(unmarked) = seen.or(unmarked.first()) {
        let reason = Some(unmarked.reason.to_owned());
        if unmarked.reason == UNREAD {
            let named = unread_named(Path::new(&unmarked.path));
            return Item {
                reason,
                ..unexaminable(&named, None)
            };
        }
        let path = bounded(&unmarked.path, MAX_PATH);
        // The directory may hold databases.
        let mut what = format!(
            "close other blindhunk processes, then fix BLINDHUNK_HOME or move {path} aside"
        );
        // A key and `roots` make it a store; a capture writes the marker again.
        let held = |name| location.data.join(name).symlink_metadata();
        if unmarked.reason == UNMARKED
            && Path::new(&unmarked.path) == location.data
            && held("key").is_ok_and(|at| at.is_file() && at.len() == 32)
            && held("roots").is_ok_and(|at| at.is_dir())
        {
            // A capture marks this directory before it looks at the other: its failure
            // alone does not say that this one is still wrong.
            what = format!(
                "close other blindhunk processes and run `blindhunk snapshot --capture-task-start` in a git work tree, which marks the store again; only if blindhunk doctor still names {path} after it, fix BLINDHUNK_HOME or move it aside"
            );
        }
        return Item {
            reason,
            remedy: Some(rerun(what)),
            path: Some(path),
            ..store_item(Status::Untrusted)
        };
    }
    let entries = store.entries();
    if let Some((path, e)) = entries.unread.first() {
        return unexaminable(path, Some(bounded(&e.to_string(), MAX_PATH)));
    }
    let loose = entries.files.iter().find_map(|file| {
        let private = if file.dir { 0o700 } else { 0o600 };
        (file.mode != private).then_some((file, private))
    });
    if let Some((file, private)) = loose {
        return Item {
            detail: Some(format!("has mode {:04o}, not {private:04o}", file.mode)),
            path: Some(shown_path(&file.path)),
            reason: Some("mode".to_owned()),
            remedy: Some(FIX_STORE.to_owned()),
            ..store_item(Status::Untrusted)
        };
    }
    if let Some(path) = entries.wrong.first() {
        let shown = shown_path(path);
        let reason = if path.is_symlink() {
            "symlink"
        } else {
            "wrong_type"
        };
        let all: Vec<String> = entries.wrong.iter().map(|path| shown_path(path)).collect();
        let why = format!("a link or of another type: {}", all.join(", "));
        return Item {
            detail: Some(why),
            path: Some(shown),
            reason: Some(reason.to_owned()),
            remedy: Some(database_remedy(reason, path)),
            ..store_item(Status::Untrusted)
        };
    }
    let key = location.data.join("key");
    let keyed = entries.files.iter().any(|file| file.path == key);
    if keyed && key.symlink_metadata().is_ok_and(|at| at.len() != 32) {
        let shown = shown_path(&key);
        return Item {
            detail: Some("is not a 32-byte key".to_owned()),
            remedy: Some(format!(
                "restore the 32-byte key at {shown} from a copy, or move it aside and run `blindhunk snapshot --capture-task-start`; cached results made with the old key are then not reused"
            )),
            path: Some(shown),
            reason: Some("key".to_owned()),
            ..store_item(Status::Untrusted)
        };
    }
    let mut unverified = None;
    for file in entries.files.iter().filter(|file| !file.dir) {
        let Some(latest) = latest(&file.path) else {
            continue;
        };
        match store.db(&file.path, latest, |_| Ok(())) {
            DbState::Newer { found, latest } => {
                return Item {
                    detail: Some(format!("has schema v{found}, this build knows v{latest}")),
                    path: Some(shown_path(&file.path)),
                    reason: Some("newer_schema".to_owned()),
                    remedy: Some(database_remedy("newer_schema", &file.path)),
                    ..store_item(Status::Incompatible)
                };
            }
            DbState::Unverified { reason } => {
                unverified.get_or_insert((&file.path, reason));
            }
            DbState::Absent | DbState::Open(()) => {}
        }
    }
    if let Some((path, reason)) = unverified {
        let remedy = database_remedy(reason, path);
        return Item {
            determined: false,
            path: Some(shown_path(path)),
            reason: Some(reason.to_owned()),
            remedy: Some(remedy),
            ..store_item(Status::Unverified)
        };
    }
    if keyed && store.complete() {
        store_item(Status::Available)
    } else {
        Item {
            remedy: Some(FIX_STORE.to_owned()),
            ..store_item(Status::Missing)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_walk_past_its_limit_is_given_up() {
        // The work cannot end while `release` lives, so no timing decides this. It runs on a
        // thread of its own: a wait without a limit fails here instead of hanging.
        let (release, held) = mpsc::channel::<()>();
        let (send, done) = mpsc::channel();
        std::thread::spawn(move || {
            let given = limited(Duration::from_millis(10), move || held.recv().is_ok());
            let _ = send.send(given);
        });
        assert_eq!(done.recv_timeout(Duration::from_secs(10)), Ok(None));
        drop(release);
    }

    #[test]
    fn a_listing_past_its_limit_says_what_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // A repository made by hand: only git.rs starts a program here.
        for name in [".git/objects", ".git/refs"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let git = Git::new(&root).unwrap();
        git.toplevel().unwrap();
        let shown = root.display();
        for (listing, remedy) in [
            (
                Listing::of_directory(&root, Duration::ZERO),
                format!("run blindhunk doctor in a directory with fewer files than {shown}"),
            ),
            (
                Listing::of_git(&root, &Asked::new(git), Duration::ZERO),
                format!(
                    "add the large untracked directories below {shown} to .gitignore or remove them, then rerun blindhunk doctor"
                ),
            ),
        ] {
            let items = listing.manifests(&root);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].id, "/incomplete");
            assert!(!items[0].determined);
            let detail = items[0].detail.as_deref().unwrap_or_default();
            assert!(detail.contains("did not finish within 0 s"), "{detail}");
            assert_eq!(items[0].remedy.as_deref(), Some(remedy.as_str()));
        }
    }

    #[test]
    fn an_entry_that_is_not_read_leaves_the_directory_incomplete() {
        let entry = |name: &str, dir| Ok((OsString::from(name), dir));
        let broken = Err(io::Error::from(ErrorKind::Other));
        let entries = [
            entry("a", true),
            broken,
            entry("b", false),
            entry("c", true),
        ];
        let (found, complete) = directories(entries.into_iter());
        assert_eq!(found, ["a", "c"]);
        assert!(!complete);
    }

    #[test]
    fn each_parent_directory_is_examined_once() {
        let asked = std::cell::RefCell::new(Vec::new());
        let is_link = |dir: &Path| {
            asked.borrow_mut().push(dir.to_owned());
            dir == Path::new("l")
        };
        let mut seen = HashMap::new();
        let paths = ["a/b/x", "a/b/y", "a/c/z", "top", "l/m/x", "l/m/y", "l/n/z"];
        let below = paths.map(|path| below_link(Path::new(path), &mut seen, is_link));
        assert_eq!(below, [false, false, false, false, true, true, true]);
        assert_eq!(*asked.borrow(), ["a", "a/b", "a/c", "l"].map(PathBuf::from));
    }

    #[test]
    fn a_database_that_is_only_in_use_is_never_asked_to_move() {
        let db = Path::new("/s/roots/BH-ROOT-0/history.sqlite");
        for reason in ["store_changed", "busy"] {
            assert_eq!(
                database_remedy(reason, db),
                "close other blindhunk processes, then rerun blindhunk doctor"
            );
        }
        for reason in ["unreadable", "wal_without_shm", "unfinished_write"] {
            assert_eq!(database_remedy(reason, db), recovery(db), "{reason}");
        }
    }
}
