//! The mechanical fixes of `doctor --fix` (REQ-005, DEC-024): which of them apply, and applying
//! one. A design fix is doctor's own and is never applied; a preparation is M03's.

use std::ffi::CString;
use std::fs::{File, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

pub use blindhunk_core::doctor::Fix;
use blindhunk_core::doctor::FixKind;
use blindhunk_repo::store::readonly::{ReadOnlyStore, StoreFile};
use blindhunk_repo::store::setup::{SetupScope, TxnState};
use blindhunk_repo::store::{Location, Store, StoreError};

use super::doctor::repo::{journal_remedy, unopened, unread_named};
use super::journal::repair_command;
use super::lifecycle;
use super::paths::RepoRoot;
use super::registry::Scope;
use crate::cli::{CliError, ErrorCode, Format, InstallAction, InstallArgs, OutputOpts, ScopeArg};
use crate::render::cell;

const STORE_DIRS: &str = "store-dirs";
const STORE_PERMISSIONS: &str = "store-permissions";
const REPAIRS: [(&str, Scope); 2] = [
    ("install-repair-project", Scope::Project),
    ("install-repair-user", Scope::User),
];
const MOVE_ASIDE: &str =
    "move the path named in the message aside, then rerun `blindhunk doctor --fix`";
const MOVE_LEFT: &str =
    "move aside the path that the message says is left alone, then rerun `blindhunk doctor --fix`";
const KEEP: &str = "make the path named in the message yours (`chown`) or set its mode by hand, or keep BlindHunk's data (`BLINDHUNK_HOME`) where the file system keeps modes, then rerun `blindhunk doctor --fix`; do not delete or move a file of the store";
const UNREADABLE: &str = "make the path named in the message yours (`chown`) and readable to you (`chmod u+rwX`), then rerun `blindhunk doctor --fix`";
const CLOSE_OTHERS: &str = "close other blindhunk processes, then rerun `blindhunk doctor --fix`";
const SEE_STORE: &str =
    "do what the `store` item of `blindhunk doctor` says, then rerun `blindhunk doctor --fix`";

fn shown(path: &Path) -> String {
    cell(&path.to_string_lossy())
}

/// A mechanical fix and what applying it does.
#[derive(Debug)]
pub struct Listed {
    pub fix: Fix,
    pub todo: Todo,
}

#[derive(Debug)]
pub enum Todo {
    StoreDirs,
    /// The files that were listed: each is tried, also when it cannot be found the same way again.
    /// Then what could not be listed beside them, which fails the fix.
    Private(Vec<StoreFile>, Option<String>),
    Repair(Scope),
    /// What the fix applies to cannot be listed: nothing is applied.
    Unlisted(Box<CliError>),
}

fn listed(id: &str, paths: Vec<String>, action: String, todo: Todo) -> Listed {
    let fix = Fix {
        id: id.to_owned(),
        kind: FixKind::Mechanical,
        paths,
        action,
        route: None,
        handoff: None,
        remedy: None,
    };
    Listed { fix, todo }
}

fn unlisted(id: &str, mut error: CliError, remedy: Option<String>) -> Listed {
    let action = format!("cannot list what this applies to: {}", cell(&error.message));
    let mut all = listed(id, Vec::new(), action, Todo::StoreDirs);
    // Else the remedy that the printed error has, also the one of its code alone.
    error.command.get_or_insert("doctor");
    let mut said = Vec::new();
    error.print(true, &mut said);
    let said = serde_json::from_slice::<serde_json::Value>(&said).ok();
    let printed = said.and_then(|v| v["error"]["remedy"].as_str().map(str::to_owned));
    all.fix.remedy = remedy.or(printed);
    all.todo = Todo::Unlisted(Box::new(error));
    all
}

/// The error of the store, printable.
fn told(error: StoreError) -> CliError {
    let mut error = CliError::from(error);
    error.message = cell(&error.message);
    error
}

/// The error of a store or journal that cannot be read: its remedy is static, and the listed fix
/// holds the one that names the paths.
fn unreadable(mut error: CliError) -> CliError {
    error.remedy = Some(if error.code == ErrorCode::StoreBusy {
        CLOSE_OTHERS
    } else {
        SEE_STORE
    });
    error
}

/// The failure of what cannot be listed because the user is refused.
fn closed_to_listing(message: String) -> CliError {
    let mut error = CliError::new(ErrorCode::StoreError, message);
    error.remedy = Some(UNREADABLE);
    error
}

/// The mechanical fixes that apply to the store at `data` and to the journals of `root`, in the
/// order in which they are applied. Nothing is written.
pub fn list(data: &Result<Location, StoreError>, root: &RepoRoot, root_id: &str) -> Vec<Listed> {
    let data = match data {
        Ok(data) => data,
        Err(e) => {
            let error = CliError::new(ErrorCode::StoreError, cell(&e.to_string()));
            return vec![unlisted(STORE_PERMISSIONS, error, None)];
        }
    };
    let mut all = Vec::new();
    if store_absent(data) {
        let paths = vec![shown(&data.data), shown(&data.cache)];
        let mut action =
            "create the store: its directories, markers and key, all private".to_owned();
        if data.data.join("key").symlink_metadata().is_err() && cached(data) {
            action.push_str("; the new key ends the reuse of the results cached so far");
        }
        all.push(listed(STORE_DIRS, paths, action, Todo::StoreDirs));
    }
    match loose(data) {
        Ok((files, closed)) if files.is_empty() && closed.is_empty() => {}
        Ok((files, closed)) => {
            let named: Vec<String> = closed.iter().map(|p| format!("`{}`", shown(p))).collect();
            let why = named.iter().map(|path| format!("{path}: cannot be read"));
            let why = why.collect::<Vec<_>>().join("; ");
            let remedy = (!closed.is_empty()).then(|| {
                UNREADABLE.replacen("the path named in the message", &named.join(" and "), 1)
            });
            if files.is_empty() {
                let error = closed_to_listing(why);
                all.push(unlisted(STORE_PERMISSIONS, error, remedy));
            } else {
                let paths = files.iter().map(|file| shown(&file.path)).collect();
                let mut action = "set each directory to mode 0700 and each file to 0600".to_owned();
                if !closed.is_empty() {
                    action.push_str("; cannot list what this applies to beside them: ");
                    action.push_str(&why);
                }
                let todo = Todo::Private(files, (!closed.is_empty()).then_some(why));
                let mut fix = listed(STORE_PERMISSIONS, paths, action, todo);
                fix.fix.remedy = remedy;
                all.push(fix);
            }
        }
        Err(e) => all.push(unlisted(STORE_PERMISSIONS, e, Some(unopened(data).1))),
    }
    for (id, scope) in REPAIRS {
        // A guessed root has no journal of its own.
        if scope == Scope::Project && root.root_unsure.is_some() {
            continue;
        }
        let (plan, remedy) = match pending(data, scope, root_id) {
            Ok(false) => continue,
            Ok(true) => {
                let args = repair_args(scope, false, Format::Text);
                (lifecycle::repair_files(&args), None)
            }
            Err(e) => {
                let dir = match scope {
                    Scope::Project => data.data.join("roots").join(root_id),
                    Scope::User => data.data.join("user"),
                };
                let db = dir.join("setup.sqlite");
                let again = || pending(data, scope, root_id).err();
                let remedy = journal_remedy(data, &db, e.code, again);
                (Err(unreadable(e)), Some(remedy))
            }
        };
        all.push(match plan {
            Ok((paths, left)) => {
                let mut action = format!(
                    "run `{} --yes`: put every file back to the last committed state and create the missing blocks",
                    repair_command(scope)
                );
                if !left.is_empty() {
                    action.push_str("; except: ");
                    action.push_str(&left.join("; "));
                }
                listed(id, paths, action, Todo::Repair(scope))
            }
            Err(e) => unlisted(id, e, remedy),
        });
    }
    all
}

/// The failure of a path that is left alone.
fn left_alone(message: String) -> CliError {
    let mut error = CliError::new(ErrorCode::StoreError, message);
    error.remedy = Some(MOVE_ASIDE);
    error
}

/// Applies the listed fix, judging again what there is now, and gives each of its failures.
/// Nothing is done where it applies no more; `repair` runs the repair of one scope.
pub fn apply(
    listed: &Listed,
    data: &Result<Location, StoreError>,
    root: &RepoRoot,
    root_id: &str,
    repair: &mut dyn FnMut(Scope) -> Result<(), CliError>,
) -> Vec<CliError> {
    let Ok(data) = data else { return Vec::new() };
    let done = match &listed.todo {
        Todo::StoreDirs => make_store(data),
        Todo::Private(files, closed) => {
            let failed = files.iter().filter_map(|file| tighten(data, file).err());
            let closed = closed.clone().map(closed_to_listing);
            return failed.chain(closed).collect();
        }
        Todo::Repair(scope) if *scope == Scope::Project && root.root_unsure.is_some() => Ok(()),
        Todo::Repair(scope) => match pending(data, *scope, root_id) {
            Ok(true) => repair(*scope),
            Ok(false) => Ok(()),
            Err(e) => Err(unreadable(e)),
        },
        Todo::Unlisted(_) => Ok(()),
    };
    done.err().into_iter().collect()
}

fn make_store(data: &Location) -> Result<(), CliError> {
    let store = ReadOnlyStore::open(data).map_err(told)?;
    if keyed(data) && store.complete() {
        return Ok(());
    }
    if let Some(path) = out_of_place(data, &store) {
        let path = shown(&path);
        return Err(left_alone(format!(
            "the store is not made: `{path}` is not what it was or has to be, and is left alone"
        )));
    }
    Store::open(data).map(drop).map_err(told)
}

fn repair_args(scope: Scope, yes: bool, format: Format) -> InstallArgs {
    InstallArgs {
        action: Some(InstallAction::Repair),
        host: Vec::new(),
        scope: match scope {
            Scope::Project => ScopeArg::Project,
            Scope::User => ScopeArg::User,
        },
        yes,
        policy: None,
        output: OutputOpts {
            format,
            json: false,
            no_color: false,
        },
    }
}

/// The function behind `install repair --yes`, which says what it keeps and what it refuses.
pub fn repair(
    scope: Scope,
    output: &OutputOpts,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), CliError> {
    let mut args = repair_args(scope, true, output.format());
    args.output.no_color = output.no_color;
    lifecycle::execute(&args, out, err)
        .map(drop)
        .map_err(|e| match e.command {
            Some(_) => e,
            None => e.in_command("install repair"),
        })
}

/// Whether the journal of `scope` holds an unfinished transaction.
fn pending(data: &Location, scope: Scope, root_id: &str) -> Result<bool, CliError> {
    let scope = match scope {
        Scope::Project => SetupScope::Project(root_id),
        Scope::User => SetupScope::User,
    };
    let Some(view) = ReadOnlyStore::open(data).map_err(told)?.setup(scope) else {
        return Ok(false);
    };
    let all = view.transactions().map_err(told)?;
    Ok(all.iter().any(|txn| txn.state == TxnState::Pending))
}

fn keyed(data: &Location) -> bool {
    let key = data.data.join("key");
    key.symlink_metadata().is_ok_and(|at| at.is_file())
}

fn cached(data: &Location) -> bool {
    let files = ReadOnlyStore::open(data).and_then(|store| store.files());
    files.is_ok_and(|files| {
        let mut names = files.iter().filter_map(|file| file.path.file_name());
        names.any(|name| name == "history.sqlite" || name == "cache.sqlite")
    })
}

/// Whether the store is not there yet and `Store::open` would write nothing but its own.
fn store_absent(data: &Location) -> bool {
    ReadOnlyStore::open(data).is_ok_and(|store| {
        !(keyed(data) && store.complete()) && out_of_place(data, &store).is_none()
    })
}

/// A path that keeps `Store::open` from writing only its own: a directory of the store that is
/// foreign, or something that it opens and that is a link or of another type.
fn out_of_place(data: &Location, store: &ReadOnlyStore) -> Option<PathBuf> {
    if let Some(foreign) = store.unmarked().into_iter().next() {
        return Some(foreign.path.into());
    }
    // Whether `path` is there and is not what `of` accepts, a link never being followed.
    let unfit = |path: &Path, of: fn(&std::fs::Metadata) -> bool| match path.symlink_metadata() {
        Ok(at) => !of(&at),
        Err(e) => e.kind() != ErrorKind::NotFound,
    };
    for dir in [&data.data, &data.cache] {
        let marker = dir.join(".blindhunk-store");
        let roots = dir.join("roots");
        for path in [dir, &roots] {
            if unfit(path, |at| at.is_dir()) {
                return Some(path.clone());
            }
        }
        if unfit(&marker, |at| at.is_file()) {
            return Some(marker);
        }
    }
    let key = data.data.join("key");
    if unfit(&key, |at| at.is_file() && at.len() == 32) {
        return Some(key);
    }
    let wrong = store.entries().map(|all| all.wrong).unwrap_or_default();
    wrong.into_iter().find(|path| {
        let in_roots = path.parent().is_some_and(|dir| dir.ends_with("roots"));
        path.is_symlink() && (in_roots || path.ends_with("user"))
    })
}

fn private(dir: bool) -> u32 {
    if dir { 0o700 } else { 0o600 }
}

/// The store's own directories and files that others than the user can reach, or that the user
/// cannot; a directory stands before what it holds. Then what cannot be read, and is not listed.
fn loose(data: &Location) -> Result<(Vec<StoreFile>, Vec<PathBuf>), CliError> {
    let store = ReadOnlyStore::open(data).map_err(|e| unreadable(told(e)))?;
    // What cannot be read is skipped by the listing, so it is told instead.
    let unread = store.unmarked().into_iter();
    let unread = unread.filter(|dir| dir.reason == "cannot be read");
    let mut closed: Vec<PathBuf> = unread
        .map(|dir| unread_named(Path::new(&dir.path)))
        .collect();
    // The listing of the store ends at the first path that it cannot examine.
    let mut files = store
        .files()
        .unwrap_or_else(|_| files_beside(data, &mut closed));
    files.retain(|file| file.mode != private(file.dir) && !closed.contains(&file.path));
    closed.sort();
    closed.dedup();
    Ok((files, closed))
}

/// What `ReadOnlyStore::files` lists, passing over each directory that cannot be read, which is
/// added to `closed`.
fn files_beside(data: &Location, closed: &mut Vec<PathBuf>) -> Vec<StoreFile> {
    let mut files = Vec::new();
    // Whether it is listed: a link is not, so nothing is looked for behind one.
    let mut see = |path: PathBuf, dir: bool, closed: &mut Vec<PathBuf>| {
        match path.symlink_metadata() {
            Ok(at) if (dir && at.is_dir()) || (!dir && at.is_file()) => {
                let mode = at.permissions().mode() & 0o7777;
                files.push(StoreFile { path, mode, dir });
                return true;
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => closed.extend(path.parent().map(Path::to_owned)),
        }
        false
    };
    let held = |dir: &Path, closed: &mut Vec<PathBuf>| {
        let all = std::fs::read_dir(dir);
        let all = all.and_then(|all| all.map(|e| e.map(|e| e.path())).collect());
        all.unwrap_or_else(|e: io::Error| {
            if e.kind() != ErrorKind::NotFound {
                closed.push(dir.to_owned());
            }
            Vec::<PathBuf>::new()
        })
    };
    // A database stands with its sidecars and backups, the lock alone.
    let named = |path: &Path, known: &[&str]| {
        let name = path.file_name().map_or(&[][..], |n| n.as_bytes());
        known.iter().any(|known| {
            name == known.as_bytes()
                || (known.ends_with(".sqlite") && name.starts_with(known.as_bytes()))
        })
    };
    let root_id = |path: &PathBuf| {
        let name = path.file_name().and_then(|n| n.to_str());
        let id = name.and_then(|n| n.strip_prefix("BH-ROOT-"));
        id.is_some_and(|h| {
            h.len() == 16 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    };
    let below_data: &[&str] = &["history.sqlite", "setup.sqlite", "install.lock"];
    for (base, names, is_data) in [
        (&data.data, below_data, true),
        (&data.cache, &["cache.sqlite"][..], false),
    ] {
        let marker = base.join(".blindhunk-store");
        // As the store judges it: a marker that is a link marks nothing.
        let marked = marker.symlink_metadata().is_ok_and(|at| at.is_file())
            && std::fs::read(&marker).is_ok_and(|m| m == b"blindhunk-store v1\n");
        if !marked || !see(base.clone(), true, closed) {
            continue;
        }
        see(marker, false, closed);
        let roots = base.join("roots");
        if see(roots.clone(), true, closed) {
            for root in held(&roots, closed).into_iter().filter(root_id) {
                if !see(root.clone(), true, closed) {
                    continue;
                }
                for file in held(&root, closed).into_iter().filter(|f| named(f, names)) {
                    see(file, false, closed);
                }
            }
        }
        if !is_data {
            continue;
        }
        see(base.join("key"), false, closed);
        let user = base.join("user");
        if see(user.clone(), true, closed) {
            let known = ["setup.sqlite", "install.lock"];
            for file in held(&user, closed).into_iter().filter(|f| named(f, &known)) {
                see(file, false, closed);
            }
        }
    }
    files
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// A test makes the mode change of one file name be refused or ignored (`refused:<name>`).
#[cfg(feature = "test-hooks")]
pub(crate) fn chmod_fault(name: &[u8]) -> Option<io::Result<()>> {
    let set = std::env::var_os("BLINDHUNK_TEST_CHMOD")?;
    let (fault, at) = set.to_str()?.split_once(':')?;
    (at.as_bytes() == name).then(|| match fault {
        "ignored" => Ok(()),
        _ => Err(io::Error::from_raw_os_error(libc::EPERM)),
    })
}

#[cfg(not(feature = "test-hooks"))]
pub(crate) fn chmod_fault(_: &[u8]) -> Option<io::Result<()>> {
    None
}

/// Opens `name` below `at` without following a link in its place.
fn open_below(at: RawFd, name: &CString, flags: libc::c_int) -> io::Result<OwnedFd> {
    let flags = flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated and alive; `openat` only reads it.
    let fd = check(unsafe { libc::openat(at, name.as_ptr(), flags) })?;
    // SAFETY: `openat` just gave this descriptor, which nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn another_type() -> io::Error {
    io::Error::new(ErrorKind::NotADirectory, "it is now of another type")
}

fn stat_at(at: RawFd, name: &CString) -> io::Result<libc::stat> {
    let mut found = std::mem::MaybeUninit::<libc::stat>::uninit();
    let nofollow = libc::AT_SYMLINK_NOFOLLOW;
    // SAFETY: `name` is NUL-terminated and `found` has room for one `stat`.
    check(unsafe { libc::fstatat(at, name.as_ptr(), found.as_mut_ptr(), nofollow) })?;
    // SAFETY: `fstatat` succeeded, so it filled `found`.
    Ok(unsafe { found.assume_init() })
}

/// Sets the mode of `name` below `at`, which has to be a directory when `dir`, else a file, and
/// looks whether it has that mode then.
fn set_mode(at: RawFd, name: &CString, dir: bool) -> io::Result<()> {
    let mode = private(dir);
    let expected = if dir { libc::S_IFDIR } else { libc::S_IFREG };
    match open_below(at, name, libc::O_NONBLOCK) {
        Ok(fd) => {
            let file = File::from(fd);
            let found = file.metadata()?;
            if (dir && !found.is_dir()) || (!dir && !found.is_file()) {
                return Err(another_type());
            }
            chmod_fault(name.to_bytes())
                .unwrap_or_else(|| file.set_permissions(Permissions::from_mode(mode)))?;
        }
        // The user cannot read it, so it cannot be opened: its mode is set by name, and a link
        // in its place is refused here too.
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            if stat_at(at, name)?.st_mode & libc::S_IFMT != expected {
                return Err(another_type());
            }
            let nofollow = libc::AT_SYMLINK_NOFOLLOW;
            chmod_fault(name.to_bytes()).unwrap_or_else(|| {
                // SAFETY: `name` is NUL-terminated and alive.
                check(unsafe { libc::fchmodat(at, name.as_ptr(), mode as libc::mode_t, nofollow) })
                    .map(drop)
            })?;
        }
        Err(e) => return Err(e),
    }
    let found = stat_at(at, name)?.st_mode;
    if found & libc::S_IFMT != expected {
        Err(another_type())
    } else if found & 0o7777 != mode as libc::mode_t {
        Err(io::Error::other("its file system did not keep the mode"))
    } else {
        Ok(())
    }
}

/// Sets the mode of `file` of the store at `data`, walking down from the store directory without
/// following a link: one that took a place since the listing is left alone.
fn set_below(data: &Location, file: &StoreFile) -> io::Result<()> {
    let name = |part: &std::ffi::OsStr| CString::new(part.as_bytes()).map_err(io::Error::other);
    let Some((base, below)) = [&data.data, &data.cache]
        .into_iter()
        .find_map(|base| Some((base, file.path.strip_prefix(base).ok()?)))
    else {
        return Ok(());
    };
    let base = name(base.as_os_str())?;
    let mut parts: Vec<Component<'_>> = below.components().collect();
    let Some(last) = parts.pop() else {
        return set_mode(libc::AT_FDCWD, &base, file.dir);
    };
    let directory = libc::O_DIRECTORY;
    let mut at = open_below(libc::AT_FDCWD, &base, directory)?;
    for part in parts {
        at = open_below(at.as_raw_fd(), &name(part.as_os_str())?, directory)?;
    }
    set_mode(at.as_raw_fd(), &name(last.as_os_str())?, file.dir)
}

/// Makes `file` private. One that is gone needs nothing.
fn tighten(data: &Location, file: &StoreFile) -> Result<(), CliError> {
    let e = match set_below(data, file) {
        Err(e) if e.kind() != ErrorKind::NotFound => e,
        _ => return Ok(()),
    };
    let moved = e.kind() == ErrorKind::NotADirectory || e.raw_os_error() == Some(libc::ELOOP);
    if !moved {
        let path = shown(&file.path);
        let mut error = left_alone(format!("cannot make `{path}` private: {e}"));
        error.remedy = Some(KEEP);
        return Err(error);
    }
    // The highest link or file on the way, else the listed path: what has to be moved.
    let mut bases = [&data.data, &data.cache].into_iter();
    let base = bases.find(|base| file.path.starts_with(base));
    let way = file.path.ancestors();
    let way = way.take_while(|p| base.is_some_and(|base| p.starts_with(base)));
    let odd = |p: &&Path| {
        let at = p.symlink_metadata();
        at.is_ok_and(|at| at.is_symlink() || (*p != file.path && !at.is_dir()))
    };
    let at = shown(way.filter(odd).last().unwrap_or(&file.path));
    let path = shown(&file.path);
    let mut error = left_alone(format!(
        "cannot make `{path}` private: a link or another type took the place of `{at}`, which is left alone: {e}"
    ));
    error.remedy = Some(MOVE_LEFT);
    Err(error)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use blindhunk_repo::store::setup::TxnKind;

    use super::*;

    const ROOT_ID: &str = "BH-ROOT-0000000000000000";

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// Applies `listed`; no repair may run.
    fn applied(
        listed: &Listed,
        data: &Result<Location, StoreError>,
        root: &RepoRoot,
    ) -> Vec<CliError> {
        let repair = &mut |scope| panic!("repair of {scope:?} ran");
        apply(listed, data, root, ROOT_ID, repair)
    }

    #[test]
    fn a_fix_that_applies_no_more_does_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let data = Location {
            data: tmp.path().join("data"),
            cache: tmp.path().join("cache"),
        };
        let mut root = RepoRoot {
            path: tmp.path().into(),
            kind: blindhunk_repo::record::RootKind::Directory,
            root_unsure: None,
        };
        let store_dirs = list(&Ok(data.clone()), &root, ROOT_ID);
        // Something that is not the store's came since the listing.
        fs::create_dir(&data.data).unwrap();
        fs::write(data.data.join("foreign"), "x").unwrap();
        let done = applied(&store_dirs[0], &Ok(data.clone()), &root);
        let named = data.data.to_str().unwrap();
        assert!(done[0].message.contains("left alone"), "{done:?}");
        assert!(done[0].message.contains(named), "{done:?}");
        assert!(!data.data.join("key").exists() && !data.cache.exists());

        // The repair that another run has finished, and one of a root that is a guess now.
        fs::remove_file(data.data.join("foreign")).unwrap();
        Store::open(&data).unwrap();
        let repair = |scope| super::listed("x", Vec::new(), String::new(), Todo::Repair(scope));
        for scope in [Scope::Project, Scope::User] {
            assert!(applied(&repair(scope), &Ok(data.clone()), &root).is_empty());
        }
        // The one of a guessed root stays unfinished.
        let db = Store::open(&data).unwrap();
        let db = db.setup(SetupScope::Project(ROOT_ID)).unwrap();
        db.begin(TxnKind::Install, None, &[]).unwrap();
        root.root_unsure = Some(crate::setup::paths::RootUnsure::GitUnavailable {
            dot_git: tmp.path().join(".git"),
        });
        assert!(applied(&repair(Scope::Project), &Ok(data), &root).is_empty());
    }

    #[test]
    fn a_listed_path_that_is_gone_is_done_and_another_type_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let data = Location {
            data: tmp.path().join("data"),
            cache: tmp.path().join("cache"),
        };
        fs::create_dir(&data.data).unwrap();
        fs::write(data.data.join("key"), "kept").unwrap();
        fs::set_permissions(data.data.join("key"), Permissions::from_mode(0o644)).unwrap();
        let at = |rel: &str, dir| StoreFile {
            path: data.data.join(rel),
            mode: 0o644,
            dir,
        };
        tighten(&data, &at("setup.sqlite-wal", false)).unwrap();
        tighten(&data, &at("roots/gone/key", false)).unwrap();
        for file in [at("key", true), at("key/below", false)] {
            let error = tighten(&data, &file).unwrap_err();
            assert!(error.message.contains("left alone"), "{}", error.message);
        }
        assert_eq!(mode(&data.data.join("key")), 0o644);
    }

    #[test]
    fn a_listed_path_that_became_a_link_is_told() {
        let tmp = tempfile::tempdir().unwrap();
        let data = Location {
            data: tmp.path().join("data"),
            cache: tmp.path().join("cache"),
        };
        let root = RepoRoot {
            path: tmp.path().into(),
            kind: blindhunk_repo::record::RootKind::Directory,
            root_unsure: None,
        };
        let outside = tmp.path().join("outside");
        fs::write(&outside, "kept").unwrap();
        fs::set_permissions(&outside, Permissions::from_mode(0o644)).unwrap();
        Store::open(&data).unwrap();
        let key = data.data.join("key");
        fs::set_permissions(&key, Permissions::from_mode(0o644)).unwrap();
        let data = Ok(data);
        let listed = list(&data, &root, ROOT_ID);
        assert_eq!(listed.len(), 1, "{listed:?}");
        fs::remove_file(&key).unwrap();
        symlink(&outside, &key).unwrap();
        let done = applied(&listed[0], &data, &root);
        let error = &done[0];
        assert!(error.message.contains("left alone"), "{}", error.message);
        assert_eq!(error.remedy, Some(MOVE_LEFT));
        assert_eq!(mode(&outside), 0o644);
    }

    #[test]
    fn a_path_that_became_a_link_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let data = Location {
            data: tmp.path().join("data"),
            cache: tmp.path().join("cache"),
        };
        let outside = tmp.path().join("outside");
        fs::create_dir_all(data.data.join("roots")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("key"), "kept").unwrap();
        for (path, mode) in [(outside.join("key"), 0o644), (outside.clone(), 0o755)] {
            fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
        }
        let listed = |rel: &str, dir| StoreFile {
            path: data.data.join(rel),
            mode: 0o644,
            dir,
        };
        // The file itself, and a directory on the way to it.
        symlink(outside.join("key"), data.data.join("key")).unwrap();
        symlink(&outside, data.data.join("roots/id")).unwrap();
        for file in [
            listed("key", false),
            listed("roots/id", true),
            listed("roots/id/key", false),
        ] {
            let error = tighten(&data, &file).unwrap_err();
            assert_eq!(error.code, ErrorCode::StoreError, "{}", error.message);
        }
        assert_eq!((mode(&outside), mode(&outside.join("key"))), (0o755, 0o644));
        // A file that its owner cannot read is made private all the same.
        let closed = data.data.join("roots/closed");
        for start in [0o000, 0o200] {
            fs::write(&closed, "x").unwrap();
            fs::set_permissions(&closed, Permissions::from_mode(start)).unwrap();
            tighten(&data, &listed("roots/closed", false)).unwrap();
            assert_eq!(mode(&closed), 0o600);
            fs::remove_file(&closed).unwrap();
        }
    }

    #[test]
    fn a_directory_above_a_listed_path_that_became_a_link_is_told() {
        let tmp = tempfile::tempdir().unwrap();
        let data = Location {
            data: tmp.path().join("data"),
            cache: tmp.path().join("cache"),
        };
        let root = RepoRoot {
            path: tmp.path().into(),
            kind: blindhunk_repo::record::RootKind::Directory,
            root_unsure: None,
        };
        Store::open(&data).unwrap();
        let key = data.data.join("key");
        fs::set_permissions(&key, Permissions::from_mode(0o644)).unwrap();
        let moved = tmp.path().join("moved");
        let data_at = data.data.clone();
        let data = Ok(data);
        let listed = list(&data, &root, ROOT_ID);
        fs::rename(&data_at, &moved).unwrap();
        symlink(&moved, &data_at).unwrap();
        let done = applied(&listed[0], &data, &root);
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(
            done[0].message.contains("left alone"),
            "{}",
            done[0].message
        );
        // What to move is the link, not the file behind it.
        let link = format!("the place of `{}`, which is left alone", data_at.display());
        assert!(done[0].message.contains(&link), "{done:?}");
        assert_eq!(done[0].remedy, Some(MOVE_LEFT));
        assert_eq!(mode(&moved.join("key")), 0o644);
    }

    #[test]
    fn a_journal_that_reads_again_asks_for_the_other_processes() {
        let tmp = tempfile::tempdir().unwrap();
        let data = Location {
            data: tmp.path().join("data"),
            cache: tmp.path().join("cache"),
        };
        let store = Store::open(&data).unwrap();
        drop(store.setup(SetupScope::Project(ROOT_ID)).unwrap());
        // A read that failed a moment ago: the second one answers.
        let db = data.data.join("roots").join(ROOT_ID).join("setup.sqlite");
        let close = "close other blindhunk processes, then rerun blindhunk doctor";
        let again = || pending(&data, Scope::Project, ROOT_ID).err();
        let remedy_after = |code| journal_remedy(&data, &db, code, again);
        assert_eq!(remedy_after(ErrorCode::StoreError), close);
        let unasked = || panic!("a second query after a busy one");
        assert_eq!(
            journal_remedy(&data, &db, ErrorCode::StoreBusy, unasked),
            close
        );
        let passing = "x cannot be read without changing it (store_changed)";
        let passing = || Some(CliError::new(ErrorCode::StoreError, passing.to_owned()));
        assert_eq!(
            journal_remedy(&data, &db, ErrorCode::StoreError, passing),
            close
        );
        // It opens, but the query of the journal does not answer: nothing else is wrong.
        for damage in ["no table", "unknown state", "damaged page"] {
            let store = Store::open(&data).unwrap();
            drop(store.setup(SetupScope::Project(ROOT_ID)).unwrap());
            let conn = rusqlite::Connection::open(&db).unwrap();
            let number = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, u32>(0)).unwrap();
            let page =
                number("SELECT rootpage FROM sqlite_schema WHERE name = 'transactions'") as usize;
            let size = number("PRAGMA page_size") as usize;
            match damage {
                "no table" => conn.execute_batch("DROP TABLE transactions").unwrap(),
                "unknown state" => conn
                    .execute_batch(
                        "INSERT INTO transactions VALUES ('t', 'install', 'project', '?', NULL, 0)",
                    )
                    .unwrap(),
                _ => {}
            }
            drop(conn);
            if damage == "damaged page" {
                let mut bytes = fs::read(&db).unwrap();
                bytes[(page - 1) * size..page * size].fill(b'x');
                fs::write(&db, bytes).unwrap();
            }
            let code = pending(&data, Scope::Project, ROOT_ID).unwrap_err().code;
            let remedy = remedy_after(code);
            for part in ["`blindhunk install repair --yes`", " aside, which loses "] {
                assert!(remedy.contains(part), "{damage}: {remedy}");
            }
            // Its last step leads out.
            for end in ["", "-wal", "-shm"] {
                let from = db.with_file_name(format!("setup.sqlite{end}"));
                if from.exists() {
                    fs::rename(from, tmp.path().join(format!("aside{end}"))).unwrap();
                }
            }
            assert!(
                !pending(&data, Scope::Project, ROOT_ID).unwrap(),
                "{damage}"
            );
        }
    }

    #[test]
    fn a_store_that_cannot_be_made_names_the_path_in_printable_text() {
        let tmp = tempfile::tempdir().unwrap();
        let closed = tmp.path().join("a\u{1b}b");
        fs::create_dir(&closed).unwrap();
        let data = Ok(Location {
            data: closed.join("data"),
            cache: closed.join("cache"),
        });
        let root = RepoRoot {
            path: tmp.path().into(),
            kind: blindhunk_repo::record::RootKind::Directory,
            root_unsure: None,
        };
        let listed = list(&data, &root, ROOT_ID);
        fs::set_permissions(&closed, Permissions::from_mode(0o500)).unwrap();
        let done = applied(&listed[0], &data, &root);
        fs::set_permissions(&closed, Permissions::from_mode(0o700)).unwrap();
        let message = &done[0].message;
        assert!(!message.contains('\u{1b}'), "{message}");
        let path = cell(&closed.join("data").to_string_lossy());
        assert!(message.contains(&path), "{message}");
    }
}
