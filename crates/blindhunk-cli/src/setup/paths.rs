//! Where the user configuration and the two install scopes are.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use blindhunk_repo::git::{Git, GitError, holds_dot_git};
use blindhunk_repo::identity;
use blindhunk_repo::record::RootKind;
use blindhunk_repo::store::StoreError;

use super::registry::Scope;
use crate::cli::{CliError, ErrorCode};
use crate::render::cell;
use crate::snapshot_cmd::DUBIOUS_OWNERSHIP_REMEDY;

/// Why a directory root may be the wrong root; commands that write refuse it (DEC-033).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootUnsure {
    /// No usable git, and `dot_git` is at or above the directory.
    GitUnavailable { dot_git: PathBuf },
    /// Git finds no work tree although `dot_git` is there. `why` is text of git, which may quote
    /// the repository: whoever prints it bounds and escapes it.
    NotAWorkTree { dot_git: PathBuf, why: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoRoot {
    /// Canonical.
    pub path: PathBuf,
    pub kind: RootKind,
    pub root_unsure: Option<RootUnsure>,
}

/// Text of git may quote the repository: bounded and escaped for a message.
fn bounded(text: &str) -> String {
    const MAX: usize = 500;
    let mut out = cell(&text.chars().take(MAX).collect::<String>());
    if text.chars().nth(MAX).is_some() {
        out.push_str("...");
    }
    out
}

/// The error of a Git failure in a setup command.
pub(super) fn git_failed(e: &GitError) -> CliError {
    let mut error = CliError::new(ErrorCode::GitFailed, bounded(&e.to_string()));
    if let GitError::Failed { stderr, .. } = e
        && stderr.contains("detected dubious ownership")
    {
        error.remedy = Some(DUBIOUS_OWNERSHIP_REMEDY);
    }
    error
}

/// Refuses a root that is only a guess (DEC-033), as `git_failed`.
pub(super) fn refuse_unsure_root(root: &RepoRoot) -> Result<(), CliError> {
    let shown = |path: &Path| cell(&path.display().to_string());
    let message = match &root.root_unsure {
        None => return Ok(()),
        Some(RootUnsure::GitUnavailable { dot_git }) => format!(
            "`{}` is there but PATH has no usable git (2.44 or newer), so the repository root is unknown",
            shown(dot_git)
        ),
        Some(RootUnsure::NotAWorkTree { dot_git, why }) => format!(
            "git finds no work tree at `{}`: {}",
            shown(dot_git),
            bounded(why)
        ),
    };
    Err(CliError::new(ErrorCode::GitFailed, message))
}

/// The directory of `config.toml` and `runners.toml`, found as the store finds its own.
pub fn config_dir_from(get: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, StoreError> {
    if let Some(home) = get("BLINDHUNK_HOME") {
        let home = PathBuf::from(home);
        if !home.is_absolute() {
            return Err(StoreError::Store(format!(
                "BLINDHUNK_HOME must be an absolute path, got {home:?}; set it to an absolute directory or unset it"
            )));
        }
        return Ok(home.join("config"));
    }
    let absolute = |name: &str| get(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let macos = cfg!(target_os = "macos");
    if !macos && let Some(xdg) = absolute("XDG_CONFIG_HOME") {
        return Ok(xdg.join("blindhunk"));
    }
    let under_home = if macos {
        "Library/Application Support/blindhunk/config"
    } else {
        ".config/blindhunk"
    };
    absolute("HOME")
        .map(|home| home.join(under_home))
        .ok_or_else(|| {
            StoreError::Store(
                "cannot locate the configuration: set BLINDHUNK_HOME to an absolute directory"
                    .into(),
            )
        })
}

pub fn config_dir() -> Result<PathBuf, StoreError> {
    config_dir_from(|name| std::env::var_os(name))
}

/// The work tree that holds `cwd`, else `cwd` itself. A Git error that does not mean "no work
/// tree" is returned: it never becomes a certain root.
pub fn repo_root(cwd: &Path) -> Result<RepoRoot, GitError> {
    let path = cwd.canonicalize().map_err(GitError::Io)?;
    let given = std::path::absolute(cwd).map_err(GitError::Io)?;
    let top = Git::new(&path).and_then(|git| git.asked_as(cwd).toplevel());
    root_of(path, &given, top)
}

fn root_of(
    path: PathBuf,
    given: &Path,
    top: Result<Option<PathBuf>, GitError>,
) -> Result<RepoRoot, GitError> {
    let root_unsure = match top {
        Ok(Some(top)) => {
            return Ok(RepoRoot {
                path: top,
                kind: RootKind::Git,
                root_unsure: None,
            });
        }
        // A `.git` can still be above: Git stops at a file system boundary.
        Ok(None) => dot_git_of(&path, given).map(|dot_git| RootUnsure::NotAWorkTree {
            dot_git,
            why: "git stops at a file system boundary below it".into(),
        }),
        Err(GitError::Unavailable) => {
            dot_git_of(&path, given).map(|dot_git| RootUnsure::GitUnavailable { dot_git })
        }
        Err(GitError::UnusableDotGit {
            path: dot_git, why, ..
        }) => Some(RootUnsure::NotAWorkTree { dot_git, why }),
        Err(e) => return Err(e),
    };
    Ok(RepoRoot {
        path,
        kind: RootKind::Directory,
        root_unsure,
    })
}

/// The `.git` entry that leaves the root of the canonical `path` open, found as `Git::toplevel`
/// does: one that `path` lies in, also when only `given` shows the link into it, else the first
/// one at or above.
fn dot_git_of(path: &Path, given: &Path) -> Option<PathBuf> {
    let is_dot_git = |at: &Path| at.file_name() == Some(OsStr::new(".git"));
    path.ancestors().find_map(|dir| {
        if holds_dot_git(dir) {
            return Some(dir.join(".git"));
        }
        let named = given
            .ancestors()
            .find(|at| is_dot_git(at) && at.canonicalize().is_ok_and(|real| real == dir));
        named
            .or_else(|| is_dot_git(dir).then_some(dir))
            .map(Path::to_owned)
    })
}

/// The root ID as `snapshot` computes it: of the common Git directory, else of the directory.
/// A `root` that Git no longer names as its work tree is an error, never the ID of another one.
pub fn root_id(root: &RepoRoot) -> Result<String, GitError> {
    if root.kind == RootKind::Directory {
        return Ok(identity::root_id(&root.path));
    }
    let git = Git::new(&root.path)?;
    if git.toplevel()?.as_ref() != Some(&root.path) {
        return Err(GitError::Repository(format!(
            "git's work tree is no longer `{}`",
            root.path.display()
        )));
    }
    let common = git.common_dir()?.canonicalize().map_err(GitError::Io)?;
    Ok(identity::root_id(&common))
}

/// Where an install of `scope` may write; `None` for the user scope without an absolute `home`.
pub fn scope_root(scope: Scope, root: &RepoRoot, home: Option<&Path>) -> Option<PathBuf> {
    match scope {
        Scope::Project => Some(root.path.clone()),
        Scope::User => home.filter(|h| h.is_absolute()).map(Path::to_owned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn unsure(dir: &Path, top: Result<Option<PathBuf>, GitError>) -> Option<RootUnsure> {
        root_of(dir.to_owned(), dir, top).unwrap().root_unsure
    }

    /// What no usable git leaves open below a `.git` at `dot_git`.
    fn unavailable(dot_git: PathBuf) -> Option<RootUnsure> {
        Some(RootUnsure::GitUnavailable { dot_git })
    }

    /// The answers of Git that a test cannot provoke without changing the process `PATH` or
    /// mounting a file system.
    #[test]
    fn a_git_answer_never_turns_into_a_certain_root_by_guess() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().canonicalize().unwrap();
        let (held, dot_git) = (plain.join("repo/sub"), plain.join("repo/.git"));
        fs::create_dir_all(&held).unwrap();
        fs::create_dir(&dot_git).unwrap();
        // An empty `.git` is none at all.
        assert_eq!(unsure(&held, Err(GitError::Unavailable)), None);
        fs::write(dot_git.join("HEAD"), "x").unwrap();
        assert_eq!(
            unsure(&held, Err(GitError::Unavailable)),
            unavailable(dot_git.clone())
        );
        let boundary = unsure(&held, Ok(None));
        assert!(
            matches!(&boundary, Some(RootUnsure::NotAWorkTree { dot_git: at, why })
                if *at == dot_git && why.contains("boundary")),
            "{boundary:?}"
        );
        assert_eq!(unsure(&plain, Err(GitError::Unavailable)), None);
        assert_eq!(unsure(&plain, Ok(None)), None);
        for error in [
            GitError::TimedOut("rev-parse".into()),
            GitError::Repository("x".into()),
            GitError::ForeignWorkTree(plain.clone()),
            GitError::Failed {
                args: "rev-parse".into(),
                code: Some(128),
                stderr: "detected dubious ownership".into(),
            },
        ] {
            root_of(held.clone(), &held, Err(error)).unwrap_err();
        }
    }

    #[test]
    fn every_form_of_dot_git_leaves_the_root_open_without_git() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().canonicalize().unwrap();
        for (name, make) in [
            ("file", (|p| fs::write(p, "gitdir: x")) as fn(&Path) -> _),
            ("dangling", |p| symlink("nowhere", p)),
            ("loop", |p| symlink(".git", p)),
            ("locked", |p| {
                fs::create_dir(p)?;
                fs::set_permissions(p, fs::Permissions::from_mode(0o000))
            }),
        ] {
            let sub = at.join(name).join("a/b");
            fs::create_dir_all(&sub).unwrap();
            let dot_git = at.join(name).join(".git");
            make(&dot_git).unwrap();
            let readable = name == "locked" && fs::read_dir(&dot_git).is_ok();
            let answer = unsure(&sub, Err(GitError::Unavailable));
            // Before any assert, so that the temporary directory can always be removed.
            if name == "locked" {
                fs::set_permissions(&dot_git, fs::Permissions::from_mode(0o700)).unwrap();
            }
            if readable {
                let _ = writeln!(std::io::stderr(), "NOT-RUN: a 0000 directory is readable");
                continue;
            }
            assert_eq!(answer, unavailable(dot_git), "{name}");
        }
        // A parent that cannot be searched: whether it holds a `.git` is unknown.
        let parent = at.join("parent");
        fs::create_dir_all(parent.join("sub")).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o600)).unwrap();
        let searchable = parent.join("sub").symlink_metadata().is_ok();
        let answer = unsure(&parent.join("sub"), Err(GitError::Unavailable));
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        if searchable {
            let _ = writeln!(std::io::stderr(), "NOT-RUN: a 0600 directory is searchable");
        } else {
            assert_eq!(answer, unavailable(parent.join("sub/.git")));
        }
    }

    #[test]
    fn a_linked_git_entry_is_never_a_certain_root() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(at.join("slgit/refs")).unwrap();
        fs::create_dir(at.join("sl")).unwrap();
        symlink("../slgit", at.join("sl/.git")).unwrap();
        let given = at.join("sl/.git/refs");
        let cwd = given.canonicalize().unwrap();
        let dot_git = at.join("sl/.git");
        let root = root_of(cwd.clone(), &given, Err(GitError::Unavailable)).unwrap();
        assert_eq!(root.root_unsure, unavailable(dot_git.clone()));
        let root = root_of(cwd.clone(), &given, Ok(None)).unwrap();
        assert!(
            matches!(&root.root_unsure, Some(RootUnsure::NotAWorkTree { dot_git: at, .. })
                if *at == dot_git),
            "{root:?}"
        );
        // By its real name the directory is in no `.git`.
        assert_eq!(unsure(&cwd, Err(GitError::Unavailable)), None);
    }
}
