//! `blindhunk init` (REQ-009, DEC-020): proposes a minimal `.blindhunk.toml`, and with `--yes`
//! writes it, never over a file that is there, and approves it.

use std::fmt::Write as _;
use std::fs::{File, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use blindhunk_repo::identity::file_digest;
use blindhunk_repo::record::RootKind;
use blindhunk_repo::store::readonly::ReadOnlyStore;
use blindhunk_repo::store::setup::SetupScope;
use blindhunk_repo::store::{Location, Store, StoreError, publish_new};
use serde_json::json;

use super::approval::{self, config_failed};
use super::config::{self, Layer, LayerSource};
use super::fix;
use super::paths::{self, RepoRoot};
use crate::cli::{CliError, ErrorCode, Format, InitArgs};
use crate::render::{cell, shell_word, write_report};

const FIX_FILE: &str = "fix the file named in the message, then rerun {run}";
const NOT_APPROVED: &str =
    "fix what is named in the message, then run `blindhunk config approve` for the written file";

/// The file that `init` writes for `root`: the version, and only the keys whose value here is not
/// the built-in one.
pub fn propose(root: &RepoRoot) -> &'static str {
    match root.kind {
        RootKind::Git => "schema_version = 1\n",
        // Without git there is nothing to compare a change with.
        RootKind::Directory => "schema_version = 1\n\n[core]\nincremental = false\n",
    }
}

/// Loads `content` as the file at `path` would be, between the `--policy` and the user's layer: a
/// proposal that any command would refuse is not written.
fn check(path: &Path, content: &str, policy: Option<&Path>) -> Result<(), CliError> {
    let source = LayerSource {
        layer: Layer::Repo,
        path: Some(path.to_owned()),
        digest: Some(file_digest(content.as_bytes())),
    };
    let load = || {
        let repo = config::load_bytes(source, content.as_bytes())?;
        let policy = match policy {
            Some(path) => config::load_file(Layer::Policy, path)?,
            None => None,
        };
        Ok((policy, repo))
    };
    let (policy, repo) = load().map_err(|e| config_failed(e, FIX_FILE))?;
    let user = paths::config_dir()?.join("config.toml");
    let user = config::load_file(Layer::User, &user).map_err(|e| config_failed(e, FIX_FILE))?;
    let layers: Vec<_> = [policy, Some(repo), user].into_iter().flatten().collect();
    config::resolve(&layers).map_err(|e| config_failed(e, FIX_FILE))?;
    Ok(())
}

/// The store that will record the approval, refused before anything is written when it cannot.
fn store(root: &RepoRoot) -> Result<Location, CliError> {
    let data = Location::from_env()?;
    let id = paths::root_id(root).map_err(|e| paths::git_failed(&e))?;
    approval::refuse_foreign_data(&data)?;
    let fault = match approval::store_fault(&data, &id)? {
        Some(fault) => Some(fault),
        None => approval::unread(&data, &id)?,
    };
    match fault {
        Some(why) => Err(StoreError::Store(format!(
            "{why}, so the approval of the file would not be recorded"
        ))
        .into()),
        None => {
            Store::refuse_unfit_files(&data)?;
            Ok(data)
        }
    }
}

fn exists(path: &Path) -> CliError {
    let path = cell(&path.display().to_string());
    let mut error = CliError::new(ErrorCode::OutputExists, format!("`{path}` already exists"));
    error.remedy = Some(
        "run `blindhunk config approve` to use it; to propose a new one, move it aside and rerun {run}",
    );
    error
}

fn unwritable(path: &Path, e: &std::io::Error) -> CliError {
    let path = cell(&path.display().to_string());
    CliError::new(ErrorCode::IoError, format!("cannot write `{path}`: {e}"))
}

/// Writes `content` at `path` with the mode of a new project file, never over one that is there.
/// Gives a note when the file is written and its mode cannot be set.
fn publish(path: &Path, content: &str) -> Result<Option<String>, CliError> {
    publish_new(path, content.as_bytes()).map_err(|e| match e.kind() {
        ErrorKind::AlreadyExists => exists(path),
        _ => unwritable(path, &e),
    })?;
    // `publish_new` makes private files, and this one is the project's.
    let mode = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .and_then(|file| {
            let name = path.file_name().map_or(&[][..], |n| n.as_encoded_bytes());
            fix::chmod_fault(name)
                .unwrap_or_else(|| file.set_permissions(Permissions::from_mode(0o644)))
        });
    Ok(mode_note(mode, path))
}

/// The note on a written file that does not have the mode of a project file: the change failed,
/// or the file system took it and ignored it.
fn mode_note(set: std::io::Result<()>, path: &Path) -> Option<String> {
    let at = path.symlink_metadata().map(|m| m.mode() & 0o7777);
    if set.is_ok() && matches!(at, Ok(0o644)) {
        return None;
    }
    let at = at.map_or_else(|_| "unknown".to_owned(), |mode| format!("{mode:04o}"));
    let why = set
        .err()
        .map_or_else(|| "the change is ignored".to_owned(), |e| e.to_string());
    Some(format!(
        "the file is written with mode {at}: its mode cannot be set to 0644: {why}"
    ))
}

/// The digest of the approval that one of `digest` replaces. A store that cannot be read says
/// nothing here: with `--yes` it was refused before.
fn replaced(root: &RepoRoot, data: &Location, digest: &str) -> Option<String> {
    let id = paths::root_id(root).ok()?;
    let view = ReadOnlyStore::open(data)
        .ok()?
        .setup(SetupScope::Project(&id))?;
    let approval = view.approval(approval::FILE).ok()??;
    (approval.digest != digest).then(|| cell(&approval.digest))
}

/// The line that a preview ends with.
fn rerun(args: &InitArgs) -> String {
    let mut command = "blindhunk init".to_owned();
    if let Some(policy) = &args.policy {
        let _ = write!(
            command,
            " --policy={}",
            shell_word(&policy.to_string_lossy())
        );
    }
    if args.output.no_color {
        command.push_str(" --no-color");
    }
    format!("NOT APPLIED, rerun with --yes: {} --yes\n", cell(&command))
}

pub fn execute(args: &InitArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<u8, CliError> {
    let cwd: PathBuf = std::env::current_dir().map_err(|e| unwritable(Path::new("."), &e))?;
    let root = paths::repo_root(&cwd).map_err(|e| paths::git_failed(&e))?;
    // A guessed root is no place for a file, and its proposal would be a guess too.
    paths::refuse_unsure_root(&root)?;
    let path = root.path.join(approval::FILE);
    match path.symlink_metadata() {
        Ok(_) => return Err(exists(&path)),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(unwritable(&path, &e)),
    }
    let content = propose(&root);
    check(&path, content, args.policy.as_deref())?;
    let writes = args.yes && !args.dry_run;
    let data = writes.then(|| store(&root)).transpose()?;
    let text = args.format() == Format::Text;
    let shown = cell(&path.display().to_string());
    let digest = file_digest(content.as_bytes());
    // Linked worktrees of one repository share the approval.
    let at = data.clone().or_else(|| Location::from_env().ok());
    let replaces = at.and_then(|data| replaced(&root, &data, &digest));
    let mut body = String::new();
    let lead = if writes { "writing" } else { "proposed" };
    let _ = writeln!(body, "{lead} {shown}:");
    for line in content.lines() {
        let _ = writeln!(body, "  {line}");
    }
    if let Some(old) = &replaces {
        let _ = writeln!(
            body,
            "note: this replaces the approval of other content ({old}), which linked worktrees of this repository share"
        );
    }
    let report = |applied, note: Option<&str>| {
        let mut report =
            json!({"path": shown, "content": content, "digest": digest, "applied": applied});
        if let Some(old) = &replaces {
            report["replaces"] = old.as_str().into();
        }
        if let Some(note) = note {
            report["note"] = note.into();
        }
        format!("{report:#}\n")
    };
    let Some(data) = data else {
        if text {
            body.push_str(&rerun(args));
        } else {
            body = report(false, None);
        }
        return write_report(out, &body, "the proposal", 0);
    };
    // Nothing is written that was not shown: with `--json` on standard error.
    let shown_first = if text {
        approval::show(out, &body)
    } else {
        approval::show(out, "").and_then(|()| approval::show_aside(err, &body))
    };
    shown_first.map_err(|e| {
        let why = format!("cannot write the proposal, so nothing was written: {e}");
        let mut error = CliError::new(ErrorCode::IoError, why);
        error.remedy = Some("make standard output writable, then rerun `blindhunk init --yes`");
        error
    })?;
    let note = publish(&path, content)?;
    approval::approve(&root, &digest, &data).map_err(|mut e| {
        e.message = format!("`{shown}` is written but not approved: {}", e.message);
        e.remedy = Some(NOT_APPROVED);
        e
    })?;
    let body = if text {
        let mut body = format!("wrote and approved {shown}\n  digest: {digest}\n");
        if let Some(note) = &note {
            let _ = writeln!(body, "  note: {note}");
        }
        body
    } else {
        report(true, note.as_deref())
    };
    write_report(out, &body, "the result", 0).map_err(|mut e| {
        e.message = format!("`{shown}` is written and approved, but {}", e.message);
        e.remedy = Some(
            "make standard output writable; the file is written and approved, so nothing is left to apply: `blindhunk doctor` shows the state",
        );
        e
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mode_note_names_the_mode_that_is_there() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
        let refused = std::io::Error::from(ErrorKind::PermissionDenied);
        for set in [Err(refused), Ok(())] {
            let note = mode_note(set, &path).unwrap_or_default();
            assert!(note.contains("mode 0755:"), "{note}");
        }
        std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert_eq!(mode_note(Ok(()), &path), None);
    }

    #[test]
    fn directory_root_proposes_incremental_false() {
        let root = |kind| RepoRoot {
            path: "/nowhere".into(),
            kind,
            root_unsure: None,
        };
        assert_eq!(
            propose(&root(RootKind::Directory)),
            "schema_version = 1\n\n[core]\nincremental = false\n"
        );
        assert_eq!(propose(&root(RootKind::Git)), "schema_version = 1\n");
    }

    #[test]
    fn publish_never_replaces_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".blindhunk.toml");
        std::fs::write(&path, "theirs").unwrap();
        let error = publish(&path, "x").unwrap_err();
        assert_eq!(error.code, ErrorCode::OutputExists, "{}", error.message);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs");
    }
}
