//! Hardened, read-only git runner and plumbing wrappers (DEC-003, DEC-011).
//!
//! Only plumbing that never refreshes the index, applies a filter, textconv or external diff, or
//! runs a hook: no `status`, `diff`, `diff-index`, `diff-files` and no `cat-file --filters`. The
//! one porcelain command is `log`, for history statistics, with what could run a program turned off
//! ([`Git::log_numstat`]). The environment is cleared but for `PATH`, the character type, the time
//! zone and where their files are, global and system config are disabled, fsmonitor is forced off
//! and `core.hooksPath` points at a private empty directory. Revisions always follow
//! `--end-of-options`.

use crate::record::Mode;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Wall-clock limit per git invocation.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(120);
const PROTOCOLS: [&str; 6] = ["ssh", "git", "http", "https", "file", "ext"];
/// Cap on buffered listings; the `cat-file --batch` stream is capped per object instead.
pub const MAX_LISTING_BYTES: usize = 512 * 1024 * 1024;
/// Largest blob whose bytes are read (EDGE-006).
pub const MAX_BLOB_BYTES: u64 = crate::walk::MAX_FILE_BYTES;
const MAX_STDERR_BYTES: u64 = 64 * 1024;
/// The `why` of the `Protocol` error for a listing above `MAX_LISTING_BYTES`.
pub const LISTING_CAP: &str = "listing exceeds 512 MiB";

/// What stands behind a name that gives no commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoCommit {
    /// Nothing is by this name.
    Absent,
    /// It is a symbolic ref whose target gives nothing.
    Dangling,
    /// It resolves to an ID whose object git cannot give as a commit.
    NoObject,
    /// git cannot read what HEAD names, as of a reftable it cannot read.
    NoHead,
}

#[derive(Debug)]
pub enum GitError {
    /// No runnable `git` on `PATH`.
    Unavailable,
    /// The same, for a selection (named by its flag) that only Git can answer.
    NeededBy(&'static str),
    /// The work tree Git reports is not the directory whose `.git` entry led to the repository.
    ForeignWorkTree(PathBuf),
    /// Git does not accept this `.git` entry as a work tree's repository.
    UnusableDotGit {
        path: PathBuf,
        fault: DotGitFault,
        why: String,
    },
    TimedOut(String),
    /// Something in the repository cannot be read, or is not what it has to be.
    Repository(String),
    /// A tree, or without one the index, holds a path twice (at one stage).
    Repeated {
        tree: Option<String>,
        path: Vec<u8>,
    },
    /// The first parent a commit names does not resolve to itself as a commit.
    ParentNotACommit {
        commit: String,
        parent: String,
    },
    /// Output that does not follow the documented plumbing format.
    Protocol(String),
    Failed {
        args: String,
        code: Option<i32>,
        stderr: String,
    },
    Io(io::Error),
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("no usable git 2.44 or newer on PATH"),
            Self::NeededBy(flag) => {
                write!(f, "`{flag}` needs git: {}", Self::Unavailable)
            }
            Self::ForeignWorkTree(top) => write!(
                f,
                "git reports the work tree `{}`, which is not the directory holding the `.git` \
                 entry of the requested path; check `core.worktree` in the repository config",
                top.display()
            ),
            Self::UnusableDotGit { path, why, .. } => {
                // The reason may start with that very file: it is named once.
                let path = format!("`{}`", path.display());
                match why.starts_with(&path) {
                    true => f.write_str(why),
                    false => write!(f, "{path}: {why}"),
                }
            }
            Self::TimedOut(args) => write!(f, "git timed out after 120 s: {args}"),
            Self::Repository(why) => f.write_str(why),
            Self::Repeated { tree, path } => {
                match tree {
                    Some(tree) => write!(f, "the tree of `{tree}`")?,
                    None => f.write_str("the index")?,
                }
                write!(f, " holds `{}` twice", String::from_utf8_lossy(path))
            }
            Self::ParentNotACommit { commit, parent } => write!(
                f,
                "commit {commit} names {parent} as its parent, which is not a commit in this \
                 repository"
            ),
            Self::Protocol(why) => write!(f, "git protocol error: {why}"),
            Self::Failed { args, code, stderr } => {
                let code = code.map_or_else(|| "a signal".into(), |c| c.to_string());
                write!(f, "git {args} failed with {code}: {}", stderr.trim())
            }
            Self::Io(e) => write!(f, "cannot run git: {e}"),
        }
    }
}

impl std::error::Error for GitError {}

impl GitError {
    /// Whether a listing was larger than `MAX_LISTING_BYTES`.
    pub fn is_listing_cap(&self) -> bool {
        matches!(self, Self::Protocol(why) if why == LISTING_CAP)
    }
}

/// What is told apart about a `.git` entry that is no work tree's repository; Git's own message
/// says the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DotGitFault {
    /// Git itself calls the repository bare.
    Bare,
    /// The requested directory lies inside the `.git` directory.
    Inside,
    Other,
}

fn protocol(why: impl Into<String>) -> GitError {
    GitError::Protocol(why.into())
}

/// A private, empty directory removed on drop; hooks resolve inside it and find nothing.
struct EmptyDir(PathBuf);

impl EmptyDir {
    fn create() -> io::Result<Self> {
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(|e| io::Error::other(e.to_string()))?;
        let name: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let path = std::env::temp_dir().join(format!("blindhunk-hooks-{name}"));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for EmptyDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Kills the child's whole process group, then reaps the child.
fn kill_group(child: &mut Child) {
    if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: plain syscall; the group was created by `process_group(0)` for this child.
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Test builds only: one `tool:git <argv>` line per spawn, in the runner's audit log format.
#[cfg(feature = "test-hooks")]
fn log_spawn(cmd: &Command) {
    let Some(path) = std::env::var_os("BLINDHUNK_TEST_SPAWN_LOG") else {
        return;
    };
    let mut line = String::from("tool:git");
    for word in std::iter::once(cmd.get_program()).chain(cmd.get_args()) {
        line.push(' ');
        line.push_str(&word.to_string_lossy());
    }
    line.push('\n');
    // One `write_all` of a single buffer on an O_APPEND file is one atomic append.
    // A lost line would make the zero counts the tests read from this log meaningless.
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .expect("write the spawn log");
}

/// Test builds only: a shorter wait per run, so that a hanging git can be tested.
#[cfg(feature = "test-hooks")]
fn test_timeout() -> Option<Duration> {
    let ms = std::env::var("BLINDHUNK_TEST_GIT_TIMEOUT_MS").ok()?;
    ms.parse().ok().map(Duration::from_millis)
}

/// Runs `cmd` with `input` on stdin, hands stdout to `read`, and kills and reaps the child at `limit`.
fn supervise<T: Send>(
    mut cmd: Command,
    input: &[u8],
    limit: Duration,
    read: impl FnOnce(ChildStdout) -> Result<T, GitError> + Send,
    what: &str,
) -> Result<(T, ExitStatus, Vec<u8>), GitError> {
    #[cfg(feature = "test-hooks")]
    log_spawn(&cmd);
    // Its own process group, so a timeout can kill helpers that inherited the pipes too.
    let mut child = cmd
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => GitError::Unavailable,
            _ => GitError::Io(e),
        })?;
    let (mut stdin, stdout, mut stderr) = (
        child.stdin.take().expect("piped stdin"),
        child.stdout.take().expect("piped stdout"),
        child.stderr.take().expect("piped stderr"),
    );
    std::thread::scope(|scope| {
        scope.spawn(move || {
            // The child may exit before reading everything; its status tells the story.
            let _ = stdin.write_all(input);
        });
        let out = scope.spawn(move || read(stdout));
        let err = scope.spawn(move || {
            let mut buf = Vec::new();
            let _ = (&mut stderr).take(MAX_STDERR_BYTES).read_to_end(&mut buf);
            let _ = io::copy(&mut stderr, &mut io::sink());
            buf
        });
        let deadline = Instant::now() + limit;
        let waited = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(None) => {
                    kill_group(&mut child);
                    break Err(GitError::TimedOut(what.into()));
                }
                Err(e) => {
                    kill_group(&mut child);
                    break Err(GitError::Io(e));
                }
            }
        };
        let out = out
            .join()
            .unwrap_or_else(|_| Err(protocol("reader thread panicked")));
        let err = err.join().unwrap_or_default();
        let status = waited?;
        Ok((out?, status, err))
    })
}

fn read_capped(stdout: ChildStdout) -> Result<Vec<u8>, GitError> {
    read_up_to(stdout, MAX_LISTING_BYTES)
}

fn read_up_to(source: impl Read, cap: usize) -> Result<Vec<u8>, GitError> {
    let mut buf = Vec::new();
    source
        .take(cap as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(GitError::Io)?;
    if buf.len() > cap {
        return Err(protocol(LISTING_CAP));
    }
    Ok(buf)
}

fn parse_mode(text: &str) -> Result<Mode, GitError> {
    Mode::ALL
        .into_iter()
        .find(|m| m.as_str() == text)
        .ok_or_else(|| protocol(format!("unexpected file mode {text:?}")))
}

/// Paths come from untrusted objects: absolute or `..` paths are never accepted.
fn safe_path(path: &[u8]) -> Result<Vec<u8>, GitError> {
    if path.is_empty() || path[0] == b'/' || path.split(|b| *b == b'/').any(|c| c == b"..") {
        return Err(protocol(format!(
            "unsafe path {:?}",
            String::from_utf8_lossy(path)
        )));
    }
    Ok(path.to_vec())
}

/// What stands before the revision of [`Git::log_numstat`]. Repository config cannot make it run a
/// signature check (`log.showSignature`, so no `gpg.program`; `--no-show-signature`), a textconv or
/// external diff driver (`--no-textconv`, `--no-ext-diff`) or read a mailmap or notes
/// (`--no-mailmap`, `--no-notes`), nor break the framing or hide what is read: an order file that
/// fails the run (`diff.orderFile`), a re-encoded subject or framing (`i18n.logOutputEncoding`), a
/// root commit without its files (`log.showRoot`), files outside the current directory left out
/// (`diff.relative`), a submodule bump left out (`diff.ignoreSubmodules`, `.gitmodules`), color
/// codes (`color.ui`), counts lost above a low `core.bigFileThreshold`.
/// Counts and renames still follow `diff.algorithm`, `diff.renameLimit` and the `binary` of a
/// `diff.<driver>` that an attribute names. Only the first parent of a merge is walked and compared.
const LOG_ARGS: [&str; 26] = [
    "-c",
    "log.showSignature=false",
    "-c",
    "diff.orderFile=/dev/null",
    "-c",
    "i18n.logOutputEncoding=UTF-8",
    "-c",
    "log.showRoot=true",
    "-c",
    "diff.relative=false",
    "-c",
    "core.bigFileThreshold=512m",
    "log",
    "--first-parent",
    "--diff-merges=first-parent",
    "--numstat",
    "-M",
    "--no-textconv",
    "--no-ext-diff",
    "--no-color",
    "--no-show-signature",
    "--no-notes",
    "--no-mailmap",
    "--ignore-submodules=none",
    "-z",
    "--format=%x01%H%x00%ct%x00%s",
];

/// The `-z` output of [`LOG_ARGS`]: for each commit `\x01<id>`, the time and the subject, then its
/// entries `added TAB deleted TAB path`, the first after a newline; a rename has an empty path and
/// the two names follow. Every field is taken by position, so no subject or name is read as another.
fn parse_log(out: &[u8]) -> Result<Vec<LogCommit>, GitError> {
    let mut fields = out.split(|b| *b == 0);
    let cut = || protocol("log output is cut off");
    let mut commits: Vec<LogCommit> = Vec::new();
    while let Some(field) = fields.next() {
        let field = field.strip_prefix(b"\n").unwrap_or(field);
        if field.is_empty() {
            continue;
        }
        if let Some(id) = field.strip_prefix(b"\x01") {
            if id.is_empty() || !id.iter().all(u8::is_ascii_hexdigit) {
                return Err(protocol("bad commit id in the log"));
            }
            commits.push(LogCommit {
                commit: text(id)?.to_owned(),
                // A broken committer line gives no date, or one beyond any clock.
                time: text(fields.next().ok_or_else(cut)?)?.parse().unwrap_or(0),
                subject: fields.next().ok_or_else(cut)?.to_vec(),
                files: Vec::new(),
            });
            continue;
        }
        let bad = || protocol("bad numstat entry");
        let count = |count: &[u8]| match count {
            b"-" => Ok(None),
            count => text(count)?.parse().map(Some).map_err(|_| bad()),
        };
        let mut parts = field.splitn(3, |b| *b == b'\t');
        let (Some(added), Some(deleted), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(bad());
        };
        let (added, deleted) = (count(added)?, count(deleted)?);
        let (old_path, path) = match path {
            b"" => {
                // The output ends in a NUL, so a cut rename leaves an empty name.
                let mut name = || fields.next().filter(|n| !n.is_empty()).ok_or_else(cut);
                (Some(name()?.to_vec()), name()?.to_vec())
            }
            path => (None, path.to_vec()),
        };
        let commit = commits.last_mut().ok_or_else(bad)?;
        commit.files.push(NumstatEntry {
            path,
            old_path,
            added,
            deleted,
        });
    }
    Ok(commits)
}

/// `NUL`-terminated records, the last one included.
fn records(bytes: &[u8]) -> Result<Vec<&[u8]>, GitError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let body = bytes
        .strip_suffix(&[0])
        .ok_or_else(|| protocol("listing is not NUL terminated"))?;
    Ok(body.split(|b| *b == 0).collect())
}

fn text(bytes: &[u8]) -> Result<&str, GitError> {
    std::str::from_utf8(bytes).map_err(|_| protocol("non-UTF-8 metadata"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: Mode,
    pub oid: String,
    pub path: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    pub mode: Mode,
    pub oid: String,
    pub stage: u8,
    pub path: Vec<u8>,
}

/// One commit of [`Git::log_numstat`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogCommit {
    pub commit: String,
    /// Committer date in Unix seconds; 0 when the commit gives none.
    pub time: i64,
    /// Untrusted text, not necessarily UTF-8.
    pub subject: Vec<u8>,
    pub files: Vec<NumstatEntry>,
}

/// One `--numstat` line; a binary file has no counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumstatEntry {
    pub path: Vec<u8>,
    /// The name before a rename.
    pub old_path: Option<Vec<u8>>,
    pub added: Option<u32>,
    pub deleted: Option<u32>,
}

/// Where `check-attr` reads `.gitattributes` from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttrSource<'a> {
    /// The work tree's files (the index fills in for paths not on disk).
    Worktree,
    /// The index only (`--cached`): what a commit of the index would carry.
    Index,
    /// A tree-ish (`--source`).
    Tree(&'a str),
}

/// Object header from `cat-file --batch-check`: `None` when the object is absent.
pub type ObjectSize = Option<u64>;

/// `fixed` options, then `--end-of-options`, then the user-controlled `tail`: a revision can never
/// be read as an option.
fn args_with_revisions(fixed: &[&str], tail: &[&str]) -> Vec<String> {
    fixed
        .iter()
        .copied()
        .chain(["--end-of-options"])
        .chain(tail.iter().copied())
        .map(String::from)
        .collect()
}

/// An abbreviated ID that a commit shares with a tree or a blob means the commit.
fn rev_verify_args(rev: &str) -> Vec<String> {
    let fixed = [
        "-c",
        "core.disambiguate=committish",
        "rev-parse",
        "--verify",
        "--quiet",
    ];
    args_with_revisions(&fixed, &[rev])
}

fn merge_base_args(a: &str, b: &str) -> Vec<String> {
    args_with_revisions(&["merge-base"], &[a, b])
}

fn first_parent_args(commit: &str) -> Vec<String> {
    args_with_revisions(
        &["rev-parse", "--verify", "--quiet"],
        &[&format!("{commit}^1")],
    )
}

fn ls_tree_args(tree_ish: &str) -> Vec<String> {
    args_with_revisions(&["ls-tree", "-r", "-z", "-l", "--full-tree"], &[tree_ish])
}

pub struct Git {
    cwd: PathBuf,
    /// The requested path as given, where a link into a `.git` still shows.
    given: PathBuf,
    /// Created on first use; `None` when no private directory could be made, in which case hooks
    /// resolve below `/dev/null` (also empty, and plumbing never runs hooks anyway).
    hooks: OnceLock<Option<EmptyDir>>,
    timeout: Duration,
    program: OsString,
    /// The `PATH` handed to git: the trusted entries only.
    path: OsString,
    /// Set by `toplevel`: what every later command is told to read.
    checked: OnceLock<Checked>,
}

struct Checked {
    git_dir: PathBuf,
    work_tree: PathBuf,
    /// The work tree's file system tells names apart by case, whatever the config says.
    case_sensitive: bool,
}

/// The directory named `.git` that `dir` is: what an ancestor of `given` so named really is, which
/// shows links and mounts, else `dir` by its own name.
pub fn dot_git_named<'a>(given: &'a Path, dir: &'a Path) -> Option<&'a Path> {
    let is_dot_git = |path: &Path| path.file_name() == Some(OsStr::new(".git"));
    let named = given
        .ancestors()
        .find(|path| is_dot_git(path) && path.canonicalize().is_ok_and(|real| real == dir));
    named.or_else(|| is_dot_git(dir).then_some(dir))
}

/// Whether `dir` has a `.git` entry that Git stops at: anything but an empty directory.
pub fn holds_dot_git(dir: &Path) -> bool {
    let dot_git = dir.join(".git");
    match dot_git.symlink_metadata() {
        Err(e) => !matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        ),
        Ok(_) => !fs::read_dir(&dot_git).is_ok_and(|mut entries| entries.next().is_none()),
    }
}

/// Whether the file system of `work_tree` takes `.git` and `.GIT` for different names. One inode
/// behind both proves nothing: they may be hard links.
fn tells_case_apart(work_tree: &Path) -> bool {
    match work_tree.join(".GIT").symlink_metadata() {
        Err(e) => e.kind() == io::ErrorKind::NotFound,
        // It answers: the file system ignores case, unless both names are really listed.
        Ok(_) => fs::read_dir(work_tree).is_ok_and(|entries| {
            let spellings = entries.flatten().map(|e| e.file_name());
            spellings.filter(|n| n.eq_ignore_ascii_case(".git")).count() > 1
        }),
    }
}

/// Longest `.git`, `commondir` or `gitdir` file read: real ones hold one path line.
const MAX_GITDIR_FILE: u64 = 4096;

/// The bytes of a regular file of at most `max`, `None` when it does not exist. A FIFO, a device,
/// a longer file or any other failure is an error: it is refused rather than read unbounded or
/// waited on (`O_NONBLOCK` keeps even the open of a FIFO from blocking).
pub(crate) fn read_regular(path: &Path, max: u64, flags: i32) -> Result<Option<Vec<u8>>, GitError> {
    use std::os::unix::fs::OpenOptionsExt;
    let unread =
        |e: io::Error| GitError::Repository(format!("`{}` cannot be read: {e}", path.display()));
    let refuse = || {
        let kib = max / 1024;
        let path = path.display();
        GitError::Repository(format!(
            "`{path}` is not a regular file of at most {kib} KiB"
        ))
    };
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | flags)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unread(e)),
    };
    let meta = file.metadata().map_err(unread)?;
    if !meta.is_file() || meta.len() > max {
        return Err(refuse());
    }
    let mut buf = Vec::new();
    file.take(max + 1).read_to_end(&mut buf).map_err(unread)?;
    if buf.len() as u64 > max {
        return Err(refuse());
    }
    Ok(Some(buf))
}

/// A `.git`, `commondir` or `gitdir` file. A symlink is never followed (`O_NOFOLLOW`): the file
/// must be the one at that name.
fn read_gitdir_file(path: &Path) -> Result<Option<Vec<u8>>, GitError> {
    read_regular(path, MAX_GITDIR_FILE, libc::O_NOFOLLOW)
}

/// Where `.git` (a file) points: its `gitdir:` target, the common directory that holds, and that
/// directory's parent, the main work tree a linked worktree or submodule belongs to.
fn linked_roots(dot_git: &Path, out: &mut Vec<PathBuf>) -> Result<(), GitError> {
    let Some(text) = read_gitdir_file(dot_git)? else {
        return Ok(());
    };
    let Some(target) = text
        .split(|b| *b == b'\n')
        .find_map(|l| l.strip_prefix(b"gitdir:"))
    else {
        return Ok(());
    };
    let base = dot_git.parent().unwrap_or(Path::new("/"));
    let Ok(gitdir) = base
        .join(OsStr::from_bytes(target.trim_ascii()))
        .canonicalize()
    else {
        return Ok(());
    };
    // Only a real git directory counts: `gitdir: /` must not distrust the whole system.
    let is_git_dir = |dir: &Path| dir.join("HEAD").is_file();
    let common = match read_gitdir_file(&gitdir.join("commondir"))? {
        Some(c) => gitdir
            .join(OsStr::from_bytes(c.trim_ascii()))
            .canonicalize()
            .ok(),
        None => None,
    }
    .unwrap_or_else(|| gitdir.clone());
    if !is_git_dir(&gitdir) || !is_git_dir(&common) {
        return Ok(());
    }
    // Never `/`: a root with no parent is not a work tree.
    out.extend(
        common
            .parent()
            .filter(|p| p.parent().is_some())
            .map(Path::to_owned),
    );
    out.extend([gitdir, common]);
    Ok(())
}

/// Directories whose contents are not trusted to supply a program for work on `dir`: the
/// outermost ancestor holding `.git` (a nested repository, a submodule or a bogus `.git` below it
/// all count as the outer tree) or `dir` itself, plus the main work tree of any linked worktree
/// or submodule along the way. An unreadable or oversized `.git` file is an error.
pub fn untrusted_roots(dir: &Path) -> Result<Vec<PathBuf>, GitError> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
    let mut roots = Vec::new();
    let mut outermost = None;
    for ancestor in dir.ancestors() {
        let dot_git = ancestor.join(".git");
        if dot_git.exists() {
            outermost = Some(ancestor);
            if dot_git.is_file() {
                linked_roots(&dot_git, &mut roots).map_err(|e| {
                    let why = if dot_git.is_symlink() {
                        "it is a symbolic link to a `.git` file, which is not followed".into()
                    } else {
                        e.to_string()
                    };
                    GitError::UnusableDotGit {
                        path: dot_git.clone(),
                        fault: DotGitFault::Other,
                        why,
                    }
                })?;
            }
        }
    }
    roots.push(outermost.unwrap_or(&dir).to_owned());
    Ok(roots)
}

/// `path` with `.` and `..` resolved by name alone, symlinks untouched.
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// Canonical `PATH` directories that are absolute and outside every untrusted root, and the
/// canonical path of the first executable regular file named `git` in them that is also outside.
/// A repository can ship its own `git` (`.`, `node_modules/.bin`, an absolute entry or a symlink
/// into it); that one is never run, and the canonical path leaves no symlink to retarget.
fn trusted_git(path: &OsStr, untrusted: &[PathBuf]) -> (Vec<PathBuf>, Option<PathBuf>) {
    let outside = |real: &Path| !untrusted.iter().any(|root| real.starts_with(root));
    // Both spellings must be outside: a symlink inside the repository (`<repo>/tools`) leads
    // elsewhere, but the repository still chose where.
    let dirs: Vec<PathBuf> = std::env::split_paths(path)
        .filter(|dir| dir.is_absolute() && outside(&lexical(dir)))
        .filter_map(|dir| dir.canonicalize().ok())
        .filter(|real| outside(real))
        .collect();
    let found = dirs.iter().find_map(|dir| {
        let real = dir.join("git").canonicalize().ok()?;
        let runnable =
            fs::metadata(&real).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
        (runnable && outside(&real)).then_some(real)
    });
    (dirs, found)
}

/// `GIT_NO_LAZY_FETCH` and the other hardening below need this; older gits would lazily fetch
/// (and so run `core.sshCommand` of) a partial clone, so they are refused.
const MIN_GIT: (u32, u32) = (2, 44);

/// `(major, minor)` of `git version 2.47.3` and its vendor-suffixed spellings.
fn parse_version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text
        .trim()
        .strip_prefix("git version ")?
        .split_whitespace()
        .next()?
        .split('.');
    let major = parts.next()?.parse().ok()?;
    let minor: String = parts
        .next()?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Some((major, minor.parse().ok()?))
}

/// `Unavailable` below 2.44; a `--version` that does not parse is a protocol error (fail closed).
fn check_version(program: &Path, path: &OsStr) -> Result<(), GitError> {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", path)
        .env("LC_ALL", "C")
        .current_dir("/")
        .arg("--version");
    let (out, status, _) = supervise(cmd, b"", Duration::from_secs(10), read_capped, "--version")?;
    let text = String::from_utf8_lossy(&out);
    match parse_version(&text) {
        Some(version) if status.success() => {
            if version < MIN_GIT {
                return Err(GitError::Unavailable);
            }
            Ok(())
        }
        _ => Err(protocol(format!(
            "unreadable `git --version` output {:?}",
            text.trim()
        ))),
    }
}

impl Git {
    /// Runs every command with `cwd` as its working directory, through the `git` found on a
    /// `PATH` stripped of relative entries and of anything inside the work tree. `Unavailable`
    /// when there is none.
    pub fn new(cwd: &Path) -> Result<Self, GitError> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        // The target's trees, and the process's own: `blindhunk snapshot /clean` run from inside
        // a hostile repository must not use that repository's `bin` either.
        let mut untrusted = untrusted_roots(cwd)?;
        if let Ok(process_cwd) = std::env::current_dir() {
            untrusted.extend(untrusted_roots(&process_cwd)?);
        }
        let (dirs, program) = trusted_git(&path, &untrusted);
        let program = program.ok_or(GitError::Unavailable)?;
        let path = std::env::join_paths(dirs).unwrap_or_default();
        check_version(&program, &path)?;
        let timeout = GIT_TIMEOUT;
        #[cfg(feature = "test-hooks")]
        let timeout = test_timeout().unwrap_or(timeout);
        Ok(Self {
            cwd: cwd.to_owned(),
            given: cwd.to_owned(),
            hooks: OnceLock::new(),
            timeout,
            program: program.into(),
            path,
            checked: OnceLock::new(),
        })
    }

    /// For a `cwd` that is what `given` resolves to: `toplevel` refuses a `given` that leads into
    /// a `.git`.
    pub fn asked_as(mut self, given: &Path) -> Self {
        self.given = given.to_owned();
        self
    }

    fn hooks_path(&self) -> &Path {
        match self.hooks.get_or_init(|| EmptyDir::create().ok()) {
            Some(dir) => &dir.0,
            None => Path::new("/dev/null"),
        }
    }

    /// The same runner rooted at `dir` (the work tree's top level once discovered). The paths
    /// checked for one work tree are not carried to another directory.
    pub fn with_dir(mut self, dir: PathBuf) -> Self {
        if self.checked.get().is_some_and(|c| c.work_tree != dir) {
            self.checked = OnceLock::new();
        }
        self.cwd = dir;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.cwd
    }

    fn command(&self, args: &[String]) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.env_clear();
        cmd.env("PATH", &self.path);
        cmd.envs([
            // Messages are read here.
            ("LC_MESSAGES", "C"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_ATTR_NOSYSTEM", "1"),
            ("GIT_OPTIONAL_LOCKS", "0"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_NO_LAZY_FETCH", "1"),
            ("GIT_NO_REPLACE_OBJECTS", "1"),
            // Parents come from the commit objects only: no grafts, and no commit-graph below.
            ("GIT_GRAFT_FILE", "/dev/null"),
        ]);
        // As in the caller's shell: `^{/…}` matches by the character type, `<ref>@{<date>}` is read
        // in the time zone, and both are found where the last three say.
        let character_type = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|n| std::env::var_os(n).filter(|v| !v.is_empty()));
        cmd.envs(character_type.map(|v| ("LC_CTYPE", v)));
        cmd.envs(
            ["TZ", "TZDIR", "LOCPATH", "LOCALE_ARCHIVE"]
                .map(|n| std::env::var_os(n).map(|v| (n, v)))
                .into_iter()
                .flatten(),
        );
        if let Some(checked) = self.checked.get() {
            cmd.env("GIT_DIR", &checked.git_dir)
                .env("GIT_WORK_TREE", &checked.work_tree);
            if checked.case_sensitive {
                cmd.args(["-c", "core.ignoreCase=false"]);
            }
        }
        cmd.current_dir(&self.cwd)
            .args(["--no-pager", "-c", "core.fsmonitor=false"])
            // Defence in depth with the >= 2.44 gate: forbid every transport so a lazy fetch cannot
            // run `core.sshCommand`; per-protocol keys outrank `protocol.allow` in repo config.
            .args(["-c", "protocol.allow=never"])
            .args(
                PROTOCOLS
                    .iter()
                    .flat_map(|p| ["-c".to_owned(), format!("protocol.{p}.allow=never")]),
            )
            .arg("-c")
            .arg(format!("core.hooksPath={}", self.hooks_path().display()))
            .args(["-c", "core.untrackedCache=false"])
            .args(["-c", "core.commitGraph=false"])
            .args(["-c", "advice.graftFileDeprecated=false"])
            .args(args);
        cmd
    }

    /// Buffered run; the caller inspects the exit status.
    fn run(&self, args: &[String], input: &[u8]) -> Result<Output, GitError> {
        self.run_command(self.command(args), args, input)
    }

    fn run_command(&self, cmd: Command, args: &[String], input: &[u8]) -> Result<Output, GitError> {
        let what = args.join(" ");
        let (stdout, status, stderr) = supervise(cmd, input, self.timeout, read_capped, &what)?;
        let out = Output {
            status,
            stdout,
            stderr,
        };
        // A signal cut Git off: it answered nothing, whatever the caller asked.
        if out.status.code().is_none() {
            return Err(Self::failed(args, &out));
        }
        Ok(out)
    }

    fn failed(args: &[String], out: &Output) -> GitError {
        GitError::Failed {
            args: args.join(" "),
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    /// Stdout of a command that must succeed.
    fn ok<S: AsRef<str>>(&self, args: &[S], input: &[u8]) -> Result<Vec<u8>, GitError> {
        let args: Vec<String> = args.iter().map(|a| a.as_ref().into()).collect();
        let out = self.run(&args, input)?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(Self::failed(&args, &out))
        }
    }

    fn path_line(out: &[u8]) -> Result<PathBuf, GitError> {
        let line = out.strip_suffix(b"\n").unwrap_or(out);
        if line.is_empty() {
            return Err(protocol("empty path"));
        }
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(line)))
    }

    /// The work tree's top level, or `None` when no `.git` is at or above the directory on its
    /// file system. The holder of that `.git` is found here, not by Git, and must be a work tree
    /// that Git accepts under its ownership check, with that directory as the top level. Later
    /// commands are told both paths, so nothing is discovered twice and `core.worktree` has no
    /// effect on them.
    pub fn toplevel(&self) -> Result<Option<PathBuf>, GitError> {
        use std::os::unix::fs::MetadataExt;
        let cwd = self.cwd.canonicalize().map_err(GitError::Io)?;
        // Inside a `.git`, with no work tree in between: a directory of that name on the way up,
        // or what a `.git` of the path as given really is. The latter shows links, and mounts that
        // would end the search below. The system resolves `..`, never the name alone.
        let given = std::path::absolute(&self.given).map_err(GitError::Io)?;
        let inside = cwd
            .ancestors()
            .take_while(|dir| !holds_dot_git(dir))
            .find_map(|dir| dot_git_named(&given, dir));
        if let Some(dot_git) = inside {
            return Err(GitError::UnusableDotGit {
                path: dot_git.to_owned(),
                fault: DotGitFault::Inside,
                why: "the requested directory is inside it, not in the work tree".into(),
            });
        }
        // Where Git stops searching, so do we.
        let device = |dir: &Path| fs::metadata(dir).map(|m| m.dev()).ok();
        let start = device(&cwd);
        let Some(holder) = cwd
            .ancestors()
            .take_while(|dir| device(dir) == start)
            .find(|dir| holds_dot_git(dir))
        else {
            return Ok(None);
        };
        let dot_git = holder.join(".git");
        // Discovery from the holder, with nothing carried over from an earlier check.
        let ask = |args: &[&str]| -> Result<PathBuf, GitError> {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let mut cmd = self.command(&args);
            cmd.current_dir(holder)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE");
            let out = self.run_command(cmd, &args, b"")?;
            if out.status.success() {
                Self::path_line(&out.stdout)
            } else {
                Err(Self::failed(&args, &out))
            }
        };
        let unusable = |e: GitError, fault: DotGitFault| match e {
            GitError::Failed {
                code: Some(_),
                stderr,
                ..
            } if !stderr.contains("detected dubious ownership") => GitError::UnusableDotGit {
                path: dot_git.clone(),
                fault,
                why: format!("git does not accept it: {}", stderr.trim()),
            },
            e => e,
        };
        // What the holder's own `.git` names: Git would skip a broken one for an outer repository.
        let git_dir = ask(&["rev-parse", "--resolve-git-dir", ".git"])
            .map_err(|e| unusable(e, DotGitFault::Other))?;
        let git_dir = holder.join(git_dir);
        let top = ask(&["rev-parse", "--show-toplevel"]).map_err(|e| {
            // Only Git's own answer tells a bare repository from the rest. No second wait for a Git
            // that did not answer.
            let answered = matches!(e, GitError::Failed { code: Some(_), .. });
            let fault = match answered.then(|| ask(&["rev-parse", "--is-bare-repository"])) {
                Some(Ok(answer)) if answer == Path::new("true") => DotGitFault::Bare,
                _ => DotGitFault::Other,
            };
            unusable(e, fault)
        })?;
        if !top.canonicalize().is_ok_and(|real| real == holder) {
            return Err(GitError::ForeignWorkTree(top));
        }
        let _ = self.checked.set(Checked {
            git_dir,
            work_tree: holder.to_owned(),
            case_sensitive: tells_case_apart(holder),
        });
        Ok(Some(holder.to_owned()))
    }

    pub fn common_dir(&self) -> Result<PathBuf, GitError> {
        let out = self.ok(
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            b"",
        )?;
        Self::path_line(&out)
    }

    pub fn is_shallow(&self) -> Result<bool, GitError> {
        let out = self.ok(&["rev-parse", "--is-shallow-repository"], b"")?;
        Ok(out.trim_ascii() == b"true")
    }

    /// The commit `rev` names, or `None` when it does not resolve to one. `rev` is resolved as it
    /// stands, then peeled: glued on, a suffix can become part of the text (a date, a path).
    pub fn rev_parse_commit(&self, rev: &str) -> Result<Option<String>, GitError> {
        let args = rev_verify_args(rev);
        let out = self.run_command(self.command(&args), &args, b"")?;
        // Past the end of a reflog (`HEAD@{99}`) git exits 128 without a word.
        if out.status.code() == Some(128) && out.stdout.is_empty() && out.stderr.is_empty() {
            return Ok(None);
        }
        match Self::printed_id(&args, &out)? {
            // Only a plain object ID is peeled.
            Some(id) if id.bytes().all(|b| b.is_ascii_hexdigit()) => {
                let args = rev_verify_args(&format!("{id}^{{commit}}"));
                self.verify(self.command(&args), &args)
            }
            _ => Ok(None),
        }
    }

    /// Whether the ref of exactly the full name `name` is there and names something: `rev-parse`
    /// also takes `refs/tags/<name>` and `refs/heads/<name>` for a ref that is not.
    pub fn has_exact_ref(&self, name: &str) -> Result<bool, GitError> {
        let args = args_with_revisions(&["show-ref", "--verify", "--quiet"], &[name]);
        let out = self.run(&args, b"")?;
        match out.status.code() {
            // 128: it is there, and git cannot give its object.
            Some(0 | 128) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(Self::failed(&args, &out)),
        }
    }

    /// Why [`Git::rev_parse_commit`] gives no commit for `rev`.
    pub fn why_no_commit(&self, rev: &str) -> Result<NoCommit, GitError> {
        if self.run(&rev_verify_args(rev), b"")?.status.success() {
            return Ok(NoCommit::NoObject);
        }
        self.why_unresolved(rev)
    }

    /// Why `rev`, which names no object, does not: never [`NoCommit::NoObject`].
    pub fn why_unresolved(&self, rev: &str) -> Result<NoCommit, GitError> {
        // With one name `symbolic-ref` only reads.
        let symref = ["symbolic-ref", "-q", "--", rev].map(String::from);
        if self.run(&symref, b"")?.status.success() {
            return Ok(NoCommit::Dangling);
        }
        // An unreadable reftable is silent but here: HEAD is symbolic (0) or detached (1).
        let head = self.run(&["symbolic-ref", "-q", "HEAD"].map(String::from), b"")?;
        Ok(match head.status.code() {
            Some(0 | 1) => NoCommit::Absent,
            _ => NoCommit::NoHead,
        })
    }

    /// What git says on stderr while it resolves `rev`, `None` when nothing: an ambiguous name, a
    /// date before the reflog. `--quiet` drops that, and the repository's config could too.
    pub fn rev_parse_warning(&self, rev: &str) -> Result<Option<String>, GitError> {
        let fixed = [
            "-c",
            "core.disambiguate=committish",
            "-c",
            "core.warnAmbiguousRefs=true",
            "rev-parse",
            "--verify",
        ];
        let args = args_with_revisions(&fixed, &[rev]);
        let out = self.run(&args, b"")?;
        if !out.status.success() {
            return Err(Self::failed(&args, &out));
        }
        let said = || String::from_utf8_lossy(&out.stderr).trim_end().to_owned();
        Ok((!out.stderr.is_empty()).then(said))
    }

    fn verify(&self, cmd: Command, args: &[String]) -> Result<Option<String>, GitError> {
        Self::printed_id(args, &self.run_command(cmd, args, b"")?)
    }

    /// The ID a `rev-parse --verify --quiet` prints, `None` on its exit 1.
    fn printed_id(args: &[String], out: &Output) -> Result<Option<String>, GitError> {
        match out.status.code() {
            Some(0) => Ok(Some(text(out.stdout.trim_ascii())?.to_owned())),
            Some(1) => Ok(None),
            _ => Err(Self::failed(args, out)),
        }
    }

    /// Whether HEAD names a branch whose ref does not exist. A ref that is there but broken (empty,
    /// junk, unreadable) already fails `symbolic-ref`, as does a detached HEAD.
    pub fn head_is_unborn(&self) -> Result<bool, GitError> {
        let out = self.run(&["symbolic-ref", "-q", "HEAD"].map(String::from), b"")?;
        if !out.status.success() {
            return Ok(false);
        }
        let branch = text(out.stdout.trim_ascii())?;
        let exists = |name: &str| -> Result<Option<i32>, GitError> {
            let args = args_with_revisions(&["show-ref", "--exists"], &[name]);
            Ok(self.run(&args, b"")?.status.code())
        };
        Ok(match exists(branch)? {
            Some(2) => true,
            Some(0) => false,
            // The lookup failed. A ref in the place of a parent (`a` for `a/b`) explains it,
            // unless a ref of the branch's own name is there all the same, packed.
            _ => {
                // One listing below the branch's first component: no run per slash.
                let top = branch
                    .match_indices('/')
                    .nth(2)
                    .map_or(branch, |(end, _)| &branch[..end]);
                let args = args_with_revisions(&["for-each-ref", "--format=%(refname)"], &[top]);
                let listed = self.ok(&args, b"")?;
                let names = || listed.split(|b| *b == b'\n');
                let parent = |name: &[u8]| {
                    let rest = branch.as_bytes().strip_prefix(name);
                    rest.is_some_and(|rest| rest.starts_with(b"/"))
                };
                !names().any(|name| name == branch.as_bytes()) && names().any(parent)
            }
        })
    }

    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>, GitError> {
        let args = merge_base_args(a, b);
        let out = self.run(&args, b"")?;
        match out.status.code() {
            Some(0) => Ok(Some(text(out.stdout.trim_ascii())?.to_owned())),
            Some(1) => Ok(None),
            _ => Err(Self::failed(&args, &out)),
        }
    }

    /// The first parent of `commit` as Git parses the commit, `None` for a root commit. No
    /// `shallow` list, graft or commit-graph applies: the parent is the one the commit names, held
    /// or not.
    pub fn first_parent(&self, commit: &str) -> Result<Option<String>, GitError> {
        let args = first_parent_args(commit);
        let mut cmd = self.command(&args);
        cmd.env("GIT_SHALLOW_FILE", "");
        self.verify(cmd, &args)
    }

    /// The commits reachable from `a` or `b` but not from `base`.
    pub fn commits_outside(&self, a: &str, b: &str, base: &str) -> Result<Vec<String>, GitError> {
        let base = format!("^{base}");
        let out = self.ok(&args_with_revisions(&["rev-list"], &[a, b, &base]), b"")?;
        Ok(text(&out)?.lines().map(String::from).collect())
    }

    /// Every blob and gitlink below `tree_ish`, in git's path order.
    pub fn ls_tree(&self, tree_ish: &str) -> Result<Vec<TreeEntry>, GitError> {
        let out = self.ok(&ls_tree_args(tree_ish), b"")?;
        let mut seen = HashSet::new();
        records(&out)?
            .into_iter()
            .map(|rec| {
                let tab = rec
                    .iter()
                    .position(|b| *b == b'\t')
                    .ok_or_else(|| protocol("ls-tree record without a tab"))?;
                let mut head = text(&rec[..tab])?.split_whitespace();
                let (Some(mode), Some(_kind), Some(oid)) = (head.next(), head.next(), head.next())
                else {
                    return Err(protocol("short ls-tree header"));
                };
                let path = safe_path(&rec[tab + 1..])?;
                // Git shows the first of a repeated name, a record would keep the last.
                if !seen.insert(path.clone()) {
                    let tree = Some(tree_ish.to_owned());
                    return Err(GitError::Repeated { tree, path });
                }
                Ok(TreeEntry {
                    mode: parse_mode(mode)?,
                    oid: oid.to_owned(),
                    path,
                })
            })
            .collect()
    }

    /// Index entries, one per stage (a conflicted path has stages 1 to 3).
    pub fn ls_files_stage(&self) -> Result<Vec<IndexEntry>, GitError> {
        let out = self.ok(&["ls-files", "-s", "-z"], b"")?;
        let mut seen = HashSet::new();
        records(&out)?
            .into_iter()
            .map(|rec| {
                let tab = rec
                    .iter()
                    .position(|b| *b == b'\t')
                    .ok_or_else(|| protocol("ls-files record without a tab"))?;
                let mut head = text(&rec[..tab])?.split(' ');
                let (Some(mode), Some(oid), Some(stage)) = (head.next(), head.next(), head.next())
                else {
                    return Err(protocol("short ls-files header"));
                };
                let stage = stage
                    .parse()
                    .map_err(|_| protocol("bad index stage number"))?;
                let path = safe_path(&rec[tab + 1..])?;
                // As in a tree: git and the record would not show the same one.
                if !seen.insert((path.clone(), stage)) {
                    return Err(GitError::Repeated { tree: None, path });
                }
                Ok(IndexEntry {
                    mode: parse_mode(mode)?,
                    oid: oid.to_owned(),
                    stage,
                    path,
                })
            })
            .collect()
    }

    /// Paths whose index entry is flagged skip-worktree (`ls-files -t` tag `S`).
    pub fn ls_files_skip_worktree(&self) -> Result<Vec<Vec<u8>>, GitError> {
        let out = self.ok(&["ls-files", "-t", "-z"], b"")?;
        records(&out)?
            .into_iter()
            .filter_map(|rec| rec.strip_prefix(b"S "))
            .map(safe_path)
            .collect()
    }

    fn ls_files_others(&self, extra: &[&str]) -> Result<Vec<Vec<u8>>, GitError> {
        let mut args = vec!["ls-files", "-z", "--others", "--exclude-standard"];
        args.extend_from_slice(extra);
        let out = self.ok(&args, b"")?;
        records(&out)?.into_iter().map(safe_path).collect()
    }

    /// Untracked, non-ignored paths; a nested repository is listed as `dir/`.
    pub fn ls_files_untracked(&self) -> Result<Vec<Vec<u8>>, GitError> {
        self.ls_files_others(&[])
    }

    /// Ignored paths (a wholly ignored directory is listed as `dir/`); never read or hashed.
    pub fn ls_files_ignored(&self) -> Result<Vec<Vec<u8>>, GitError> {
        self.ls_files_others(&["--ignored", "--directory"])
    }

    /// The first-parent history of `head`, newest first, at most `max` commits, each with the
    /// `--numstat` of its change against that parent. With `ignore_ws`, changes in white space and
    /// blank lines count nothing.
    /// A path is as the commit holds it, `..` or absolute too: only compare it, never open it.
    pub fn log_numstat(
        &self,
        head: &str,
        max: u32,
        ignore_ws: bool,
    ) -> Result<Vec<LogCommit>, GitError> {
        let count = format!("--max-count={max}");
        let mut args = LOG_ARGS.to_vec();
        args.push(&count);
        if ignore_ws {
            args.extend(["-w", "--ignore-blank-lines"]);
        }
        // The last `--` keeps `head` from being taken for a file of the work tree.
        args.extend(["--end-of-options", head, "--"]);
        parse_log(&self.ok(&args, b"")?)
    }

    /// Whether each path has each of `attrs` set, one row per path in the order of `attrs`,
    /// reading attribute files from `source`.
    pub fn check_attr(
        &self,
        source: AttrSource<'_>,
        paths: &[Vec<u8>],
        attrs: &[&str],
    ) -> Result<Vec<Vec<bool>>, GitError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let source = match source {
            AttrSource::Worktree => None,
            AttrSource::Index => Some("--cached".to_owned()),
            AttrSource::Tree(tree) => Some(format!("--source={tree}")),
        };
        // git refuses to run without an attribute.
        if attrs.is_empty() {
            return Ok(vec![Vec::new(); paths.len()]);
        }
        let mut args = vec!["check-attr", "-z", "--stdin"];
        args.extend(source.as_deref());
        args.extend(attrs);
        let input: Vec<u8> = paths
            .iter()
            .flat_map(|p| p.iter().chain(&[0]))
            .copied()
            .collect();
        let out = self.ok(&args, &input)?;
        let recs = records(&out)?;
        // For each path, `path NUL attribute NUL value NUL` for each attribute in order.
        if recs.len() != paths.len() * attrs.len() * 3 {
            return Err(protocol("check-attr answered a different number of paths"));
        }
        Ok(recs
            .chunks(3 * attrs.len())
            .map(|path| {
                path.chunks(3)
                    .map(|c| matches!(c[2], b"set" | b"true"))
                    .collect()
            })
            .collect())
    }

    /// Object sizes from `cat-file --batch-check`, in input order.
    pub fn object_sizes(&self, oids: &[String]) -> Result<Vec<ObjectSize>, GitError> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let input: String = oids.iter().map(|o| format!("{o}\n")).collect();
        let out = self.ok(&["cat-file", "--batch-check"], input.as_bytes())?;
        let lines: Vec<&str> = text(&out)?.lines().collect();
        if lines.len() != oids.len() {
            return Err(protocol(
                "batch-check answered a different number of objects",
            ));
        }
        lines
            .into_iter()
            .map(|line| {
                let mut f = line.split(' ');
                match (f.next(), f.next(), f.next()) {
                    (Some(_), Some("missing"), None) => Ok(None),
                    (Some(_), Some(_kind), Some(size)) => size
                        .parse()
                        .map(Some)
                        .map_err(|_| protocol("bad object size")),
                    _ => Err(protocol("short batch-check line")),
                }
            })
            .collect()
    }

    /// Streams `cat-file --batch` (never `--filters`): `visit` sees each object's raw bytes (at most
    /// `MAX_BLOB_BYTES`; a larger one is a protocol error, so check sizes first) and only its result
    /// is kept. A missing object yields `None`.
    pub fn read_objects<T: Send>(
        &self,
        oids: &[String],
        visit: impl Fn(&[u8]) -> T + Send,
    ) -> Result<Vec<Option<T>>, GitError> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let args = ["cat-file", "--batch"].map(String::from);
        let input: String = oids.iter().map(|o| format!("{o}\n")).collect();
        let count = oids.len();
        let (results, status, stderr) = supervise(
            self.command(&args),
            input.as_bytes(),
            self.timeout,
            move |stdout| {
                let mut reader = io::BufReader::new(stdout);
                let mut found = Vec::with_capacity(count);
                for _ in 0..count {
                    let mut header = String::new();
                    let n =
                        io::BufRead::read_line(&mut reader, &mut header).map_err(GitError::Io)?;
                    if n == 0 {
                        return Err(protocol("batch stream ended early"));
                    }
                    let mut f = header.trim_end().split(' ');
                    let size: u64 = match (f.next(), f.next(), f.next()) {
                        (Some(_), Some("missing"), None) => {
                            found.push(None);
                            continue;
                        }
                        (Some(_), Some(_), Some(size)) => {
                            size.parse().map_err(|_| protocol("bad object size"))?
                        }
                        _ => return Err(protocol("short batch header")),
                    };
                    if size > MAX_BLOB_BYTES {
                        return Err(protocol("object above the read cap"));
                    }
                    let mut body = vec![0u8; size as usize + 1];
                    reader.read_exact(&mut body).map_err(GitError::Io)?;
                    if body.pop() != Some(b'\n') {
                        return Err(protocol("object not newline terminated"));
                    }
                    found.push(Some(visit(&body)));
                }
                Ok(found)
            },
            &args.join(" "),
        )?;
        if status.success() {
            Ok(results)
        } else {
            Err(Self::failed(
                &args,
                &Output {
                    status,
                    stdout: Vec::new(),
                    stderr,
                },
            ))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::Command as Std;

    #[test]
    fn a_log_whose_framing_is_broken_is_an_error() {
        let why = |out: &[u8]| parse_log(out).unwrap_err().to_string();
        // The output ends inside a header or a rename, at a field or with an empty name.
        for out in [
            &b"\x01ab"[..],
            b"\x01ab\x001",
            b"\x01ab\x001\0s\0\n0\t0\t",
            b"\x01ab\x001\0s\0\n0\t0\t\0",
            b"\x01ab\x001\0s\0\n0\t0\t\0old\0",
        ] {
            assert!(why(out).contains("cut off"), "{out:?}: {}", why(out));
        }
        for out in [&b"\x01\x001\0s\0"[..], b"\x01xy\x001\0s\0"] {
            assert!(why(out).contains("bad commit id"), "{out:?}: {}", why(out));
        }
        for out in [&b"1\t0\ta\0"[..], b"\x01ab\x001\0s\0\nx\t0\ta\0"] {
            assert!(why(out).contains("bad numstat"), "{out:?}: {}", why(out));
        }
    }

    #[test]
    fn timeout_kills_child() {
        let tmp = tempfile::tempdir().unwrap();
        let pidfile = tmp.path().join("pid");
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("echo $$ > {}; exec sleep 30", pidfile.display()));
        let start = Instant::now();
        let err =
            supervise(cmd, b"", Duration::from_millis(400), read_capped, "sleep").unwrap_err();
        assert!(matches!(err, GitError::TimedOut(_)), "{err}");
        assert!(start.elapsed() < Duration::from_secs(10));
        let pid = fs::read_to_string(&pidfile).unwrap();
        assert!(
            !Path::new("/proc").join(pid.trim()).exists(),
            "child {pid} must be killed and reaped"
        );
    }

    #[test]
    fn toplevel_refuses_a_work_tree_its_dot_git_entry_does_not_hold() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("repo");
        fs::create_dir_all(dir.join("sub")).unwrap();
        let config =
            |args: &[&str]| assert!(plain_git(&dir).args(args).status().unwrap().success());
        config(&["init", "-q"]);
        let top = |at: &Path| Git::new(at).unwrap().toplevel();
        let real = dir.canonicalize().unwrap();
        assert_eq!(top(&dir.join("sub")).unwrap(), Some(real));
        config(&["config", "core.worktree", tmp.path().to_str().unwrap()]);
        assert!(matches!(top(&dir), Err(GitError::ForeignWorkTree(_))));
    }

    #[test]
    fn with_dir_keeps_the_checked_paths_for_the_checked_work_tree_only() {
        let (a, b) = (init_repo(), init_repo());
        let git = Git::new(a.path()).unwrap();
        let top = git.toplevel().unwrap().unwrap();
        let git = git.with_dir(top.clone());
        assert!(git.checked.get().is_some(), "kept for its own work tree");
        assert_eq!(git.common_dir().unwrap(), top.join(".git"));
        let other = b.path().canonicalize().unwrap();
        let git = git.with_dir(other.clone());
        assert_eq!(git.common_dir().unwrap(), other.join(".git"));
    }

    /// Plain `git` for test setup, in `dir`. A run started by a git hook inherits `GIT_DIR` and
    /// friends, which would aim the setup at the developer's own repository.
    pub(crate) fn plain_git(dir: &Path) -> Std {
        let mut cmd = Std::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(name);
            }
        }
        let home = dir.join(".git/test-home");
        cmd.current_dir(dir)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("HOME", home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        cmd
    }

    fn init_repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ],
        ] {
            let out = plain_git(tmp.path()).args(args).output().unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        tmp
    }

    fn plain_commit(dir: &Path) {
        let out = plain_git(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["commit", "-q", "--allow-empty", "-m", "again"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let (draft, path) = (dir.join(format!("{name}.draft")), dir.join(name));
        fs::write(&draft, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&draft, fs::Permissions::from_mode(0o755)).unwrap();
        // `cp` writes the file that runs: a write descriptor held here would be inherited by
        // another test's fork and make the script "Text file busy".
        let copy = Command::new("cp").arg("-p").args([&draft, &path]).status();
        assert!(copy.unwrap().success());
        path
    }

    #[test]
    fn revisions_passed_after_end_of_options() {
        let cases = [
            (rev_verify_args("--all"), vec!["--all"]),
            (
                merge_base_args("--octopus", "--all"),
                vec!["--octopus", "--all"],
            ),
            (first_parent_args("--all"), vec!["--all^1"]),
            (ls_tree_args("--name-only"), vec!["--name-only"]),
        ];
        for (args, revisions) in cases {
            let marker = args.iter().position(|a| a == "--end-of-options").unwrap();
            assert_eq!(args[marker + 1..], revisions, "{args:?}");
            assert!(
                args[..marker]
                    .iter()
                    .all(|a| !revisions.contains(&a.as_str()))
            );
        }
        let repo = init_repo();
        plain_commit(repo.path());
        let git = Git::new(repo.path()).unwrap();
        // Without the marker each of these would succeed: `merge-base --octopus HEAD` prints HEAD,
        // `rev-list --max-count=1 --parents --all` names the newest commit and its parent.
        assert!(!matches!(git.merge_base("--octopus", "HEAD"), Ok(Some(_))));
        // `--all^1` is no revision; read as an option it would not be silent.
        assert_eq!(git.first_parent("--all").unwrap(), None);
        assert!(git.ls_tree("--name-only").is_err());
        assert_eq!(git.rev_parse_commit("--all").unwrap(), None);
        let head = git.rev_parse_commit("HEAD").unwrap().unwrap();
        assert_eq!(head.len(), 40);
        assert!(git.first_parent(&head).unwrap().is_some());
    }

    #[test]
    fn timeout_kills_the_whole_process_group_through_run() {
        let tmp = tempfile::tempdir().unwrap();
        let pidfile = tmp.path().join("pid");
        let stub = script(
            tmp.path(),
            "git",
            &format!("sleep 8 &\necho $! > {}\nwait", pidfile.display()),
        );
        let mut git = Git::new(tmp.path()).unwrap();
        git.program = stub.into();
        git.timeout = Duration::from_millis(300);
        let start = Instant::now();
        let err = git.is_shallow().unwrap_err();
        assert!(matches!(err, GitError::TimedOut(_)), "{err}");
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "a grandchild kept the pipe open: {:?}",
            start.elapsed()
        );
        let pid = fs::read_to_string(&pidfile).unwrap();
        let proc = Path::new("/proc").join(pid.trim());
        let gone = (0..60).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            !proc.exists()
        });
        assert!(gone, "grandchild {pid} survived the timeout");
    }

    #[test]
    fn hooks_never_run_through_the_runner() {
        let repo = init_repo();
        let marker = repo.path().join("hook-ran");
        script(
            &repo.path().join(".git/hooks"),
            "pre-commit",
            &format!("touch {}", marker.display()),
        );
        let git = Git::new(repo.path()).unwrap();
        git.ok(
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "y",
            ],
            b"",
        )
        .unwrap();
        assert!(!marker.exists(), "the runner ran a hook");
        let effective = git.ok(&["config", "--get", "core.hooksPath"], b"").unwrap();
        let effective = PathBuf::from(String::from_utf8(effective).unwrap().trim());
        assert_eq!(fs::read_dir(effective).unwrap().count(), 0);
        plain_commit(repo.path());
        assert!(marker.exists(), "control: a plain commit runs the hook");
    }

    #[test]
    fn plumbing_wrappers_answer_on_a_tiny_repo() {
        let repo = init_repo();
        let git = Git::new(repo.path()).unwrap();
        let head = git.rev_parse_commit("HEAD").unwrap().unwrap();
        assert_eq!(git.first_parent(&head).unwrap(), None);
        assert_eq!(git.merge_base("HEAD", "HEAD").unwrap(), Some(head));
        assert!(!git.is_shallow().unwrap());
        assert_eq!(
            git.toplevel().unwrap(),
            Some(repo.path().canonicalize().unwrap())
        );
        assert_eq!(
            git.common_dir().unwrap(),
            repo.path().canonicalize().unwrap().join(".git")
        );
        fs::write(repo.path().join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(
            repo.path().join(".gitattributes"),
            "gen.txt linguist-generated\n",
        )
        .unwrap();
        fs::write(repo.path().join("ignored.txt"), "i").unwrap();
        assert_eq!(git.ls_files_ignored().unwrap(), [b"ignored.txt".to_vec()]);
        let paths = [b"gen.txt".to_vec(), b"other.txt".to_vec()];
        assert_eq!(
            git.check_attr(AttrSource::Worktree, &paths, &["linguist-generated"])
                .unwrap(),
            [[true], [false]]
        );
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(Git::new(outside.path()).unwrap().toplevel().unwrap(), None);
    }

    #[test]
    fn version_parsing_and_old_git_refusal() {
        for (text, want) in [
            ("git version 2.47.3\n", Some((2, 47))),
            ("git version 2.39.5 (Apple Git-154)\n", Some((2, 39))),
            ("git version 2.45.0-rc1", Some((2, 45))),
            ("git version 2.44.0.windows.1", Some((2, 44))),
            ("git version 10.2", Some((10, 2))),
            ("", None),
            ("version 2.47.3", None),
            ("git version two.1", None),
            ("git version 2", None),
        ] {
            assert_eq!(parse_version(text), want, "{text:?}");
        }
        let tmp = tempfile::tempdir().unwrap();
        let check = |reported: &str| {
            let stub = script(tmp.path(), "git", &format!("echo '{reported}'"));
            check_version(&stub, OsStr::new("/usr/bin"))
        };
        assert!(matches!(
            check("git version 2.43.9"),
            Err(GitError::Unavailable)
        ));
        assert!(matches!(
            check("git version 1.9.1"),
            Err(GitError::Unavailable)
        ));
        assert!(check("git version 2.44.0").is_ok());
        assert!(check("git version 3.0.0").is_ok());
        assert!(matches!(check("not git"), Err(GitError::Protocol(_))));
        assert!(GitError::Unavailable.to_string().contains("2.44"));
    }

    #[test]
    fn every_command_forbids_network_protocols() {
        let repo = init_repo();
        let git = Git::new(repo.path()).unwrap();
        let args: Vec<_> = git
            .command(&["status".to_owned()])
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args
            .iter()
            .position(|a| a == "protocol.allow=never")
            .unwrap();
        assert_eq!(args[at - 1], "-c");
        let out = git.ok(&["config", "--get", "protocol.allow"], b"").unwrap();
        assert_eq!(out, b"never\n");
        plain_git(repo.path())
            .args(["config", "protocol.ssh.allow", "always"])
            .status()
            .unwrap();
        let out = git
            .ok(&["config", "--get", "protocol.ssh.allow"], b"")
            .unwrap();
        assert_eq!(out, b"never\n");
    }

    #[test]
    fn a_listing_above_its_cap_is_told_apart() {
        assert_eq!(read_up_to(&b"1234"[..], 4).unwrap(), b"1234");
        let err = read_up_to(&b"12345"[..], 4).unwrap_err();
        assert!(err.is_listing_cap(), "{err}");
        assert!(!protocol("listing is not NUL terminated").is_listing_cap());
    }

    #[test]
    fn unsafe_paths_are_rejected() {
        for bad in [&b"/abs"[..], b"a/../b", b"..", b""] {
            assert!(safe_path(bad).is_err(), "{bad:?}");
        }
        assert!(safe_path(b"a/b..c/d").is_ok());
    }
}
