//! The host files that may hold blocks, each read once. A home file is read only through
//! `probe::read`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use blindhunk_core::doctor::{Item, Status};
use blindhunk_repo::walk;

use super::repo::{rerun, shown_path};
use super::{Ctx, Does, item, short};
use crate::setup::guard::parents;
use crate::setup::paths::RepoRoot;
use crate::setup::probe::{self, ProbeError};
use crate::setup::registry::{AdapterEntry, Format, Scope};

/// What says that nothing below the home was looked at.
pub(super) fn no_home(remedy: &str) -> Item {
    let why = "the host files of the user are below the home, which is unknown";
    Item {
        id: "/user-scope".to_owned(),
        ..item(Status::Missing, false, why, remedy.to_owned())
    }
}

/// The home that host files are read below, or the remedy while there is none.
pub(super) fn home(ctx: &Ctx) -> Result<PathBuf, &'static str> {
    match &ctx.home {
        None => Err("set HOME"),
        Some(home) if !home.is_absolute() => Err("set HOME to an absolute directory"),
        Some(home) if home.metadata().is_ok_and(|at| !at.is_dir()) => {
            Err("set HOME to a directory")
        }
        // As the journal names it: HOME may be reached through a link.
        Some(home) => Ok(home.canonicalize().unwrap_or_else(|_| home.clone())),
    }
}

/// The remedy for `at`, a shown path below HOME that doctor does not follow.
pub(super) fn look(at: &str) -> String {
    format!("look at {at} by hand; doctor follows no link below HOME")
}

/// Why a file that is there was not read, and what to do about it.
#[derive(Clone)]
pub(super) struct Unread {
    pub(super) why: String,
    pub(super) remedy: String,
    pub(super) does: Does,
}

fn too_large(path: &Path, limit: &str) -> Unread {
    let remedy = rerun(format!("make {} smaller than {limit}", shown_path(path)));
    Unread {
        why: format!("is larger than {limit}"),
        remedy,
        does: Does::Change,
    }
}

/// `path` below `base` could not be read: the link on the way is what to replace, when there is one.
/// Below the home a linked directory may be one that `install` accepts, and doctor follows none.
fn unreadable(base: &Path, path: &Path, why: String, regular: bool, home: bool) -> Unread {
    // The outermost of what stands where a directory should, or of the links.
    let way = path.ancestors().skip(1).take_while(|at| *at != base);
    let blocked = way
        .filter(|at| at.symlink_metadata().is_ok_and(|found| !found.is_dir()))
        .last();
    let at = shown_path(path);
    if home && blocked.is_some_and(Path::is_symlink) {
        return Unread {
            why: short(&why),
            remedy: look(&at),
            does: Does::Look,
        };
    }
    let what = match blocked {
        Some(link) if link.is_symlink() => {
            format!(
                "replace the link {} with what it leads to",
                shown_path(link)
            )
        }
        Some(file) => format!("move {} aside", shown_path(file)),
        None if regular => format!("make {at} readable"),
        _ => format!("replace {at} with a regular file, keeping what it holds"),
    };
    Unread {
        why: short(&why),
        remedy: rerun(what),
        does: Does::Change,
    }
}

/// A file that may hold blocks, read once.
pub(super) struct HostFile {
    pub(super) scope: Scope,
    /// Relative to the root of its scope.
    pub(super) rel: &'static str,
    pub(super) path: PathBuf,
    pub(super) format: Format,
    /// `Ok(None)` while there is no file.
    pub(super) read: Result<Option<Vec<u8>>, Unread>,
}

pub(super) fn project_file(root: &Path, rel: &str) -> Result<Option<Vec<u8>>, Unread> {
    // As `install` writes it: a linked directory that stays inside the root is followed.
    let real = parents(root, rel).ok().and_then(|(dirs, _, name)| {
        let real: PathBuf = dirs.into_iter().chain([name]).collect();
        real.into_os_string().into_string().ok()
    });
    read_file(root, real.as_deref().unwrap_or(rel), false)
}

/// The file `rel` below `root`, through no link.
fn read_file(root: &Path, rel: &str, home: bool) -> Result<Option<Vec<u8>>, Unread> {
    let path = root.join(rel);
    match walk::read_bytes(root, rel) {
        Ok((bytes, _)) => Ok(Some(bytes)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == ErrorKind::FileTooLarge => Err(too_large(&path, "16 MiB")),
        Err(e) => {
            let regular = e.kind() != ErrorKind::InvalidInput;
            Err(unreadable(root, &path, e.to_string(), regular, home))
        }
    }
}

fn home_file(home: &Path, rel: &str) -> Result<Option<Vec<u8>>, Unread> {
    let path = home.join(rel);
    match probe::read(home, rel) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(ProbeError::Missing) => Ok(None),
        Err(ProbeError::TooLarge) => Err(too_large(&path, "1 MiB")),
        Err(e) => {
            let regular = !matches!(e, ProbeError::Symlink | ProbeError::NotRegular);
            Err(unreadable(home, &path, e.to_string(), regular, true))
        }
    }
}

/// The project targets, and below `home` the user targets and every probe but the trust files.
pub(super) fn host_files(
    entries: &[AdapterEntry],
    root: &RepoRoot,
    home: Option<&Path>,
    at_home: bool,
) -> Vec<HostFile> {
    let targets = |scope| {
        entries
            .iter()
            .filter(move |entry| entry.scopes.contains(&scope))
            .flat_map(|entry| entry.targets)
    };
    let mut files: Vec<HostFile> = Vec::new();
    let mut add = |scope, base: &Path, rel: &'static str, format| {
        if files.iter().any(|f| f.scope == scope && f.rel == rel) {
            return;
        }
        let read = match scope {
            // A project that is the home: no link is followed, as below the home (DEC-054).
            Scope::Project if at_home => read_file(base, rel, true),
            Scope::Project => project_file(base, rel),
            Scope::User => home_file(base, rel),
        };
        files.push(HostFile {
            scope,
            rel,
            path: base.join(rel),
            format,
            read,
        });
    };
    for target in targets(Scope::Project) {
        add(Scope::Project, &root.path, target.path, target.format);
    }
    let Some(home) = home else { return files };
    for target in targets(Scope::User) {
        add(Scope::User, home, target.path, target.format);
    }
    let trust = |rel: &&str| {
        let mut all = entries.iter().flat_map(|entry| entry.targets);
        all.any(|target| target.trust_files.contains(rel))
    };
    let probes = entries.iter().flat_map(|entry| entry.probes);
    for rel in probes.copied().filter(|rel| !trust(rel)) {
        let format = match Path::new(rel).extension().and_then(|e| e.to_str()) {
            Some("toml") => Format::Toml,
            Some("md") => Format::Markdown,
            _ => Format::Json,
        };
        add(Scope::User, home, rel, format);
    }
    files
}
