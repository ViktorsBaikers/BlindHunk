//! Approval of the repository configuration by its digest.
//!
//! The store holds, per root ID, the BLAKE3 of the approved `.blindhunk.toml`. The file is read
//! once per command: the digest that is compared or recorded describes the bytes that are parsed.

use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use blindhunk_repo::store::readonly::ReadOnlyStore;
use blindhunk_repo::store::setup::{SetupScope, SetupView};
use blindhunk_repo::store::{Location, Store, StoreError};

use super::config::{self, ConfigError, Effective, Layer, LayerSource, LayerValues};
use super::paths::{self, RepoRoot, git_failed, refuse_unsure_root};
use crate::cli::{CliError, ErrorCode};
use crate::render::cell;

/// The repository configuration, at the root; also the key of its approval in the root's store.
pub const FILE: &str = ".blindhunk.toml";

/// What the repository's configuration file counts for. Only `Applied` adds the repo layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoState {
    Absent,
    /// No approval of the root names these bytes; `why` says why the approvals cannot be read.
    Untrusted {
        digest: String,
        why: Option<String>,
    },
    Applied {
        digest: String,
    },
    /// The file cannot be read or does not load, approved or not.
    Invalid(ConfigError),
}

/// The error of a file that does not load. Without a key to name, `fix_file` is the remedy of an
/// invalid one.
pub(super) fn config_failed(e: ConfigError, fix_file: &'static str) -> CliError {
    let mut error = CliError::new(e.code, e.message);
    if e.code == ErrorCode::ConfigInvalid && e.key.is_none() {
        error.remedy = Some(fix_file);
    }
    error
}

/// Why nothing may open the database at `db` for writing.
enum Leftover {
    /// A write-ahead log with content is beside no database, which opening the database would
    /// drop with the approvals and transactions in it.
    Lost(String),
    /// A path cannot be examined.
    Shut(String),
    /// The database is a link that cannot be followed.
    Link(String),
}

/// Why nothing may open the database at `db` for writing, and whether that is because a path
/// cannot be examined.
pub(super) fn leftover(db: &Path) -> Option<(bool, String)> {
    Some(match examine(db)? {
        Leftover::Lost(why) => (false, why),
        Leftover::Shut(why) | Leftover::Link(why) => (true, why),
    })
}

fn examine(db: &Path) -> Option<Leftover> {
    let mut log = db.as_os_str().to_owned();
    log.push("-wal");
    let log = Path::new(&log);
    let absent = |e: &io::Error| matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory);
    let shut = |path: &Path, e: io::Error| {
        let path = path.display();
        let why = format!("{path} cannot be examined: {e}; make its directory accessible");
        Some(Leftover::Shut(why))
    };
    // The log first: SQLite makes it only after the first page of the database, so a database
    // that is just being created is never taken for lost.
    // Only an empty file holds nothing: a link may lead to anything.
    let holds = match log.symlink_metadata() {
        Ok(m) => !m.is_file() || m.len() > 0,
        Err(e) if absent(&e) => false,
        Err(e) => return shut(log, e),
    };
    let link = db.symlink_metadata().is_ok_and(|m| m.is_symlink());
    match db.metadata() {
        Ok(m) if m.len() > 0 => None,
        // Its directory is not what stands in the way: the link leads in a circle or nowhere.
        Err(e) if link => {
            let path = db.display();
            let why = format!("{path} is a link that cannot be followed: {e}; move the link aside");
            Some(Leftover::Link(why))
        }
        Err(e) if !absent(&e) => shut(db, e),
        _ => holds.then(|| {
            let log = log.display();
            let why = format!(
                "{log} is left beside a missing or empty database; move it aside and keep it"
            );
            Leftover::Lost(why)
        }),
    }
}

/// Refuses, before anything opens the database at `db` for writing, while it is lost (the remedy
/// is `lost`), cannot be examined (`shut`) or is a link that cannot be followed (`link`).
pub(super) fn refuse_leftover(
    db: &Path,
    lost: &'static str,
    shut: &'static str,
    link: &'static str,
) -> Result<(), CliError> {
    let (why, remedy) = match examine(db) {
        None => return Ok(()),
        Some(Leftover::Lost(why)) => (why, lost),
        Some(Leftover::Shut(why)) => (why, shut),
        Some(Leftover::Link(why)) => (why, link),
    };
    let mut error = store_error(StoreError::Store(why));
    error.remedy = Some(remedy);
    Err(error)
}

/// Why the approvals of the root `id` would not be read, or would be lost: each store directory
/// that is never read, a log beside no database, and what of the two cannot be examined.
pub(super) fn store_fault(data: &Location, id: &str) -> Result<Option<String>, CliError> {
    let unmarked = ReadOnlyStore::open(data).map_err(store_error)?.unmarked();
    let mut named: Vec<String> = unmarked
        .iter()
        .map(|u| format!("{} {}", u.path, u.reason))
        .collect();
    // `roots` and the root's own directory in it must be real ones, too.
    let roots = data.data.join("roots");
    named.extend([&roots, &roots.join(id)].into_iter().find_map(|dir| {
        let why = match dir.symlink_metadata() {
            Ok(m) if m.is_dir() => return None,
            Ok(m) if m.is_symlink() => "is a symlink".to_owned(),
            Ok(_) => "is not a directory".to_owned(),
            // Nothing is there; a `data` that is no directory is named above.
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return None;
            }
            Err(e) => format!("cannot be examined: {e}"),
        };
        Some(format!("{} {why}", dir.display()))
    }));
    named.extend(leftover(&roots.join(id).join("setup.sqlite")).map(|(_, why)| why));
    Ok((!named.is_empty()).then(|| cell(&named.join("; "))))
}

/// Why the approvals of the root `id` cannot be read; a state says it for a file that is there.
pub(super) fn unread(data: &Location, id: &str) -> Result<Option<String>, CliError> {
    let store = ReadOnlyStore::open(data).map_err(store_error)?;
    let view = store.setup(SetupScope::Project(id));
    Ok(view
        .and_then(|view| view.approval(FILE).err())
        .map(|e| cell(&e.to_string())))
}

/// Refuses a data directory whose approvals no read would see: a link, or one whose marker is
/// not ours or cannot be examined. A missing marker is what `Store::open` writes itself.
pub(super) fn refuse_foreign_data(data: &Location) -> Result<(), CliError> {
    let dir = &data.data;
    let marker = dir.join(".blindhunk-store");
    let unmarked = ReadOnlyStore::open(data).map_err(store_error)?.unmarked();
    let found = unmarked
        .iter()
        .find(|u| u.path == dir.to_string_lossy())
        .filter(|_| {
            let absent =
                matches!(marker.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound);
            dir.is_symlink() || !absent
        });
    match found {
        None => Ok(()),
        Some(u) => Err(store_error(StoreError::Store(format!(
            "{} {}, so no approval in it would be read",
            u.path, u.reason
        )))),
    }
}

/// Writes to standard output, `out`, what must have been taken in full before a command changes
/// anything.
pub(super) fn show(out: &mut dyn Write, text: &str) -> io::Result<()> {
    show_on(out, libc::STDOUT_FILENO, "output", text)
}

/// The same on standard error, `err`, where a `--json` command puts its plan.
pub(super) fn show_aside(err: &mut dyn Write, text: &str) -> io::Result<()> {
    show_on(err, libc::STDERR_FILENO, "error", text)
}

fn show_on(to: &mut dyn Write, fd: libc::c_int, name: &str, text: &str) -> io::Result<()> {
    // SAFETY: `F_GETFL` takes no pointer.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // Rust's standard streams report a write to a descriptor that is not open for writing as done.
    if !matches!(flags & libc::O_ACCMODE, libc::O_WRONLY | libc::O_RDWR) {
        let why = format!("standard {name} is not open for writing");
        return Err(io::Error::other(why));
    }
    to.write_all(text.as_bytes()).and_then(|()| to.flush())
}

/// A failure that no layer of the configuration is at fault for.
fn failed(code: ErrorCode, message: String) -> ConfigError {
    ConfigError {
        code,
        key: None,
        message,
        layer: None,
    }
}

/// A store error with its paths escaped, also for JSON.
fn store_error(e: StoreError) -> CliError {
    let mut error = CliError::from(e);
    error.message = cell(&error.message);
    error
}

fn store_failed(e: StoreError) -> ConfigError {
    let e = store_error(e);
    failed(e.code, e.message)
}

fn load(path: &Path, bytes: &[u8], digest: &str) -> Result<LayerValues, ConfigError> {
    let source = LayerSource {
        layer: Layer::Repo,
        path: Some(path.to_owned()),
        digest: Some(digest.to_owned()),
    };
    config::load_bytes(source, bytes)
}

/// The state of the repository file and, when it is applied, its layer. `read_done` runs after
/// the one read of the file, for the test of a file swapped there.
pub(super) fn repo_layer(
    root: &RepoRoot,
    view: Option<&SetupView>,
    read_done: impl FnOnce(),
) -> (RepoState, Option<LayerValues>) {
    let path = root.path.join(FILE);
    let read = config::read(&path);
    read_done();
    let loaded = read.and_then(|found| {
        found
            .map(|(bytes, digest)| Ok((load(&path, &bytes, &digest)?, digest)))
            .transpose()
    });
    let (layer, digest) = match loaded {
        Ok(Some(loaded)) => loaded,
        Ok(None) => return (RepoState::Absent, None),
        Err(mut e) => {
            e.layer = Some(Layer::Repo);
            return (RepoState::Invalid(e), None);
        }
    };
    // A database that is busy or cannot be read leaves the file unapproved, with the cause.
    let why = match view.map(|view| view.approval(FILE)).transpose() {
        Ok(approval) => {
            if approval.flatten().is_some_and(|a| a.digest == digest) {
                return (RepoState::Applied { digest }, Some(layer));
            }
            None
        }
        Err(e) => Some(cell(&e.to_string())),
    };
    (RepoState::Untrusted { digest, why }, None)
}

/// The state of the repository file of `root` against `view`, the root's setup database.
pub fn state(root: &RepoRoot, view: Option<&SetupView>) -> RepoState {
    repo_layer(root, view, || ()).0
}

/// The effective configuration of `root` under the trusted `policy`, and what its repository
/// file counts for; the process environment says where the store and the user's file are.
/// `Untrusted` with a `why` means "cannot tell", not "not approved".
pub fn effective_for(
    root: &RepoRoot,
    policy: Option<&Path>,
) -> Result<(Effective, RepoState), ConfigError> {
    let data = Location::from_env().map_err(store_failed)?;
    let config_dir = paths::config_dir().map_err(store_failed)?;
    effective_in(root, policy, &config_dir, &data, || ())
}

fn effective_in(
    root: &RepoRoot,
    policy: Option<&Path>,
    config_dir: &Path,
    data: &Location,
    read_done: impl FnOnce(),
) -> Result<(Effective, RepoState), ConfigError> {
    let id = paths::root_id(root).map_err(|e| {
        let e = git_failed(&e);
        failed(e.code, e.message)
    })?;
    let view = ReadOnlyStore::open(data)
        .map_err(store_failed)?
        .setup(SetupScope::Project(&id));
    let (state, repo) = repo_layer(root, view.as_ref(), read_done);
    let policy = match policy {
        Some(path) => config::load_file(Layer::Policy, path)?,
        None => None,
    };
    let user = config::load_file(Layer::User, &config_dir.join("config.toml"))?;
    let layers: Vec<LayerValues> = [policy, repo, user].into_iter().flatten().collect();
    Ok((config::resolve(&layers)?, state))
}

fn record(id: &str, digest: &str, data: &Location) -> Result<(), CliError> {
    let db = data.data.join("roots").join(id).join("setup.sqlite");
    refuse_leftover(
        &db,
        "move the log named in the message aside and keep it, then rerun `blindhunk config approve`",
        "make the store directory that holds the path named in the message accessible, then rerun `blindhunk config approve`",
        "move the link named in the message aside, then rerun `blindhunk config approve`",
    )?;
    Store::open(data)
        .and_then(|store| store.setup(SetupScope::Project(id)))
        .and_then(|db| db.approve(FILE, digest))
        .map_err(store_error)
}

/// Records `digest` as the approved one of the repository file of `root`: the digest of bytes
/// the caller has loaded or written itself.
pub fn approve(root: &RepoRoot, digest: &str, data: &Location) -> Result<(), CliError> {
    refuse_unsure_root(root)?;
    let id = paths::root_id(root).map_err(|e| git_failed(&e))?;
    refuse_foreign_data(data)?;
    record(&id, digest, data)
}

/// Approves the repository file of `root` as it is read here, once, and gives its path and
/// digest. The root and its ID are settled before the read. A file that does not load is refused
/// before `show`, and nothing is recorded or created unless `show` succeeds.
pub(super) fn approve_file(
    root: &RepoRoot,
    data: &Location,
    show: impl FnOnce(&Path, &str) -> Result<(), CliError>,
) -> Result<(PathBuf, String), CliError> {
    refuse_unsure_root(root)?;
    let id = paths::root_id(root).map_err(|e| git_failed(&e))?;
    refuse_foreign_data(data)?;
    let path = root.path.join(FILE);
    let fix = "fix the file named in the message, then rerun `blindhunk config approve`";
    let Some((bytes, digest)) = config::read(&path).map_err(|e| config_failed(e, fix))? else {
        let mut missing = CliError::new(
            ErrorCode::IoError,
            format!(
                "there is no {} to approve",
                cell(&path.display().to_string())
            ),
        );
        missing.remedy = Some(
            "run `blindhunk init` to propose one, or write the file, then rerun `blindhunk config approve`",
        );
        return Err(missing);
    };
    load(&path, &bytes, &digest).map_err(|e| config_failed(e, fix))?;
    show(&path, &digest)?;
    record(&id, &digest, data)?;
    Ok((path, digest))
}

#[cfg(test)]
mod tests {
    use super::super::paths::RootUnsure;
    use super::*;
    use blindhunk_repo::git::GitError;
    use blindhunk_repo::record::RootKind;
    use std::fs;

    const APPROVED: &str = "schema_version = 1\n[repair]\nmax_iterations = 1\n";
    const OTHER: &str = "schema_version = 1\n[repair]\nmax_iterations = 2\n";

    /// A directory root, so that no git is asked.
    fn setup() -> (tempfile::TempDir, RepoRoot, Location) {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().canonicalize().unwrap();
        let root = RepoRoot {
            path: at.join("repo"),
            kind: RootKind::Directory,
            root_unsure: None,
        };
        fs::create_dir(&root.path).unwrap();
        let data = Location {
            data: at.join("data"),
            cache: at.join("cache"),
        };
        (tmp, root, data)
    }

    /// The state and `repair.max_iterations`, with `swap` written right after the read.
    fn seen(root: &RepoRoot, data: &Location, swap: Option<&str>) -> (RepoState, String) {
        let none = root.path.join("no-config");
        let (effective, state) = effective_in(root, None, &none, data, || {
            if let Some(body) = swap {
                fs::write(root.path.join(FILE), body).unwrap();
            }
        })
        .unwrap();
        let value = effective.get("repair.max_iterations").unwrap().value;
        (state, value.to_string())
    }

    #[test]
    fn a_file_swapped_after_the_read_is_neither_applied_nor_approved() {
        let (_tmp, root, data) = setup();
        let file = root.path.join(FILE);
        fs::write(&file, APPROVED).unwrap();
        // `approve` records what it read and showed, not what the file holds by then.
        let (_, digest) = approve_file(&root, &data, |_, _| {
            fs::write(&file, OTHER).unwrap();
            Ok(())
        })
        .unwrap();
        let (state, value) = seen(&root, &data, None);
        assert!(
            matches!(&state, RepoState::Untrusted { digest: other, why: None } if *other != digest),
            "{state:?}"
        );
        assert_eq!(value, "3");
        // Unapproved bytes are not applied because approved ones arrive after the read.
        let (state, value) = seen(&root, &data, Some(APPROVED));
        assert!(matches!(state, RepoState::Untrusted { .. }), "{state:?}");
        assert_eq!(value, "3");
        // Approved bytes are applied as they were read, whatever replaces them.
        let applied = (RepoState::Applied { digest }, "1".to_owned());
        assert_eq!(seen(&root, &data, Some(OTHER)), applied);
    }

    #[test]
    fn a_caller_learns_an_invalid_file_and_no_user_file_is_skipped() {
        let (tmp, root, data) = setup();
        fs::write(
            root.path.join(FILE),
            "schema_version = 1\n[quality]\nx = 1\n",
        )
        .unwrap();
        let config_dir = tmp.path().join("config");
        let effective = || effective_in(&root, None, &config_dir, &data, || ());
        let (values, state) = effective().unwrap();
        assert!(
            matches!(&state, RepoState::Invalid(e)
                if e.layer == Some(Layer::Repo) && e.key.as_deref() == Some("quality.x")),
            "{state:?}"
        );
        assert_eq!(
            values.get("repair.max_iterations").unwrap().origin,
            Layer::Builtin
        );
        // A directory where the user file belongs is an error, not a missing file.
        fs::create_dir_all(config_dir.join("config.toml")).unwrap();
        let error = effective().unwrap_err();
        assert_eq!(error.layer, Some(Layer::User), "{error:?}");
    }

    /// A repository that Git accepts, made without a `git` process.
    fn repository(dir: &Path) {
        for sub in ["objects", "refs"] {
            fs::create_dir_all(dir.join(".git").join(sub)).unwrap();
        }
        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    }

    fn git_root(path: &Path) -> RepoRoot {
        RepoRoot {
            path: path.to_owned(),
            kind: RootKind::Git,
            root_unsure: None,
        }
    }

    #[test]
    fn an_approval_stays_on_the_root_that_was_read() {
        let (tmp, _, data) = setup();
        let outer = tmp.path().canonicalize().unwrap().join("outer");
        let inner = outer.join("inner");
        for dir in [&outer, &inner] {
            repository(dir);
            fs::write(dir.join(FILE), APPROVED).unwrap();
        }
        // The `.git` goes while the digest is shown: git would now name `outer`.
        let (_, digest) = approve_file(&git_root(&inner), &data, |_, _| {
            fs::remove_dir_all(inner.join(".git")).unwrap();
            Ok(())
        })
        .unwrap();
        let (state, value) = seen(&git_root(&outer), &data, None);
        assert!(matches!(state, RepoState::Untrusted { .. }), "{state:?}");
        assert_eq!(value, "3");
        // Once it is gone, `inner` is no root of its own for anyone.
        let error = approve(&git_root(&inner), &digest, &data).unwrap_err();
        assert_eq!(error.code, ErrorCode::GitFailed);
        assert!(error.message.contains("work tree"), "{}", error.message);
        let none = inner.join("no-config");
        let error = effective_in(&git_root(&inner), None, &none, &data, || ()).unwrap_err();
        assert_eq!(error.code, ErrorCode::GitFailed);
    }

    #[test]
    fn approve_and_state_hold_for_a_direct_caller() {
        let (_tmp, mut root, data) = setup();
        let file = root.path.join(FILE);
        root.root_unsure = Some(RootUnsure::GitUnavailable {
            dot_git: root.path.join(".git"),
        });
        let error = approve(&root, "d", &data).unwrap_err();
        assert_eq!(error.code, ErrorCode::GitFailed);
        assert!(!data.data.exists());
        root.root_unsure = None;

        fs::write(&file, APPROVED).unwrap();
        let (_, digest) = approve_file(&root, &data, |_, _| Ok(())).unwrap();
        let id = paths::root_id(&root).unwrap();
        let store = ReadOnlyStore::open(&data).unwrap();
        let view = store.setup(SetupScope::Project(&id));
        let applied = RepoState::Applied {
            digest: digest.clone(),
        };
        assert_eq!(state(&root, view.as_ref()), applied);
        let untrusted = RepoState::Untrusted { digest, why: None };
        assert_eq!(state(&root, None), untrusted);

        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("nowhere", &file).unwrap();
        let invalid = state(&root, view.as_ref());
        assert!(
            matches!(&invalid, RepoState::Invalid(e) if e.layer == Some(Layer::Repo)),
            "{invalid:?}"
        );
    }

    #[test]
    fn approve_guards_the_store_for_a_direct_caller() {
        let (tmp, root, data) = setup();
        let other = tmp.path().join("other");
        fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&other, &data.data).unwrap();
        let error = approve(&root, "d", &data).unwrap_err();
        assert_eq!(error.code, ErrorCode::StoreError);
        assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
        fs::remove_file(&data.data).unwrap();
        // Accepted: a stray file without a marker, and a cache of another program.
        fs::create_dir(&data.data).unwrap();
        fs::write(data.data.join("notes"), "").unwrap();
        fs::create_dir(&data.cache).unwrap();
        fs::write(data.cache.join(".blindhunk-store"), "another program\n").unwrap();
        approve(&root, "d", &data).unwrap();
        // Now with the marker that the first one wrote.
        approve(&root, "e", &data).unwrap();
    }

    #[test]
    fn a_directory_without_a_work_tree_has_no_git_root_id() {
        let (tmp, _, _) = setup();
        let bare = tmp.path().canonicalize().unwrap().join("bare.git");
        for sub in ["objects", "refs"] {
            fs::create_dir_all(bare.join(sub)).unwrap();
        }
        fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let id = paths::root_id(&git_root(&bare));
        assert!(matches!(id, Err(GitError::Repository(_))), "{id:?}");
    }
}
