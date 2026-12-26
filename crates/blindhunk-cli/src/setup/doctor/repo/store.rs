//! The store of this machine: what is wrong with its databases, and what brings one back.

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use blindhunk_core::doctor::{Item, Status};
use blindhunk_repo::store::migrate::{CACHE_MIGRATIONS, MIGRATIONS};
use blindhunk_repo::store::readonly::{DbState, ReadOnlyStore};
use blindhunk_repo::store::setup::SETUP_MIGRATIONS;
use blindhunk_repo::store::{Location, StoreError};

use super::{MAX_PATH, MAX_TEXT, SET_HOME, access, gone, readable, rerun, shown_path, unknown};
use crate::cli::{CliError, ErrorCode};
use crate::render::clipped;
use crate::setup::journal::repair_command;
use crate::setup::registry::Scope;

const FIX_STORE: &str = "blindhunk doctor --fix --yes";
/// What `ReadOnlyStore` says of a directory or marker that could not be examined.
const UNREAD: &str = "cannot be read";
/// What it says of one that has no marker.
const UNMARKED: &str = "has no .blindhunk-store marker";

/// The newest schema of the database named `path`, when it is one.
fn latest(path: &Path) -> Option<u32> {
    let migrations = match path.file_name()?.to_str()? {
        "history.sqlite" => &MIGRATIONS[..],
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
                clipped(&id, MAX_TEXT)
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
                let id = clipped(&id, MAX_TEXT);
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
pub(super) fn permissions(location: &Result<Location, StoreError>) -> Item {
    let location = match location {
        Ok(location) => location,
        Err(e) => return unknown("store", clipped(&e.to_string(), MAX_PATH), SET_HOME),
    };
    let store = match ReadOnlyStore::open(location) {
        Ok(store) => store,
        Err(e) => {
            let (dir, remedy) = unopened(location);
            return Item {
                remedy: Some(remedy),
                ..unexaminable(dir, Some(clipped(&e.to_string(), MAX_PATH)))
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
        let path = clipped(&unmarked.path, MAX_PATH);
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
        return unexaminable(path, Some(clipped(&e.to_string(), MAX_PATH)));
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
