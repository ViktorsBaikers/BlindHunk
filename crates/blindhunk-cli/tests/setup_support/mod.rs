#![allow(
    dead_code,
    reason = "each setup test binary uses only some of these helpers"
)]
//! Shared support of the setup tests (INV-008): temp homes, committed fixtures and manifests.
//! Every `blindhunk` and `git` it starts sees only the `Env` variables.

use std::collections::BTreeMap;
use std::ffi::{CStr, OsStr};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use blindhunk_repo::store::Location;
use serde_json::Value;

pub const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");

/// Whether `said` is a text plan, as a `--yes --json` that writes puts it on standard error:
/// that of an install command or of `init`.
fn is_plan(said: &str) -> bool {
    let said = said.trim_end();
    if said.starts_with("writing ") {
        let mut rest = said.lines().skip(1);
        return rest.all(|line| line.starts_with("  ") || line.starts_with("note: "));
    }
    said.starts_with("scope: ")
        && said
            .lines()
            .last()
            .is_some_and(|l| l.starts_with("host_trust_prompt: "))
}

/// The error object, the last line of the standard error of a `--json` command; only a plan
/// stands before it.
pub fn error_object(stderr: &[u8]) -> serde_json::Value {
    let said = String::from_utf8_lossy(stderr);
    let said = said.trim_end();
    let (before, last) = said.rsplit_once('\n').unwrap_or(("", said));
    assert!(before.is_empty() || is_plan(before), "{said}");
    serde_json::from_str(last).unwrap_or_else(|e| panic!("{e}: {said}"))
}

/// The standard error of a `--json` command that exited 0: nothing, or the plan of what it
/// applied.
pub fn only_plan(out: &Output) {
    if out.stderr.is_empty() {
        return;
    }
    assert!(is_plan(&String::from_utf8_lossy(&out.stderr)), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let applied = report["applied"] == true || report["aborted"].is_array();
    assert!(applied, "{out:?}");
}

/// A private machine under one temp directory. `blindhunk_home` is not created, so the store is
/// absent until a command makes it.
pub struct Env {
    pub root: tempfile::TempDir,
    pub home: PathBuf,
    pub xdg_config: PathBuf,
    pub xdg_data: PathBuf,
    pub xdg_cache: PathBuf,
    pub blindhunk_home: PathBuf,
    /// The whole `PATH`: a `git` link, plus the stubs a test adds.
    pub bin: PathBuf,
}

/// A test that fails may leave a directory closed, which would keep the scratch tree from going.
impl Drop for Env {
    fn drop(&mut self) {
        open_dirs(self.root.path());
    }
}

/// Gives the owner `dir` and every directory below it back; no link is followed.
fn open_dirs(dir: &Path) {
    let Ok(at) = fs::symlink_metadata(dir) else {
        return;
    };
    if !at.is_dir() {
        return;
    }
    let mode = at.permissions().mode() | 0o700;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        open_dirs(&entry.path());
    }
}

impl Env {
    pub fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("bh-setup-")
            .tempdir()
            .unwrap();
        let at = root.path().canonicalize().unwrap();
        let env = Self {
            root,
            home: at.join("home"),
            xdg_config: at.join("config"),
            xdg_data: at.join("data"),
            xdg_cache: at.join("cache"),
            blindhunk_home: at.join("blindhunk"),
            bin: at.join("bin"),
        };
        for dir in [
            &env.home,
            &env.xdg_config,
            &env.xdg_data,
            &env.xdg_cache,
            &env.bin,
        ] {
            fs::create_dir(dir).unwrap();
        }
        symlink(find_git(), env.bin.join("git")).unwrap();
        // Panics here, before any use, on a real `HOME`.
        env.vars();
        env
    }

    /// The only variables a child gets. Panics when `home` is a real home.
    pub fn vars(&self) -> [(&'static str, &Path); 6] {
        let process = std::env::var_os("HOME").map(PathBuf::from);
        refuse_real_home(&self.home, &passwd_home(), process.as_deref());
        [
            ("HOME", &self.home),
            ("XDG_CONFIG_HOME", &self.xdg_config),
            ("XDG_DATA_HOME", &self.xdg_data),
            ("XDG_CACHE_HOME", &self.xdg_cache),
            ("BLINDHUNK_HOME", &self.blindhunk_home),
            ("PATH", &self.bin),
        ]
    }
}

/// The guard of INV-008: `home` is neither the password home nor the test process `HOME`, links
/// resolved.
pub fn refuse_real_home(home: &Path, passwd: &Path, process: Option<&Path>) {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let passed = real(home);
    for other in [Some(passwd), process].into_iter().flatten() {
        assert!(
            passed != real(other),
            "INV-008: a test would run with the real home {}",
            other.display()
        );
    }
}

/// The invoking user's home in the password database, whatever `HOME` says.
pub fn passwd_home() -> PathBuf {
    let mut buf: Vec<libc::c_char> = vec![0; 16 * 1024];
    // SAFETY: an all-zero `passwd` is valid: integers and null pointers.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    // SAFETY: every pointer is to a live local and `buf.len()` is the length of `buf`.
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut entry,
            buf.as_mut_ptr(),
            buf.len(),
            &mut found,
        )
    };
    assert!(
        rc == 0 && !found.is_null(),
        "INV-008: no password entry, so the real home is unknown"
    );
    // SAFETY: `pw_dir` of a found entry is a NUL-terminated string inside `buf`, still alive.
    let dir = unsafe { CStr::from_ptr(entry.pw_dir) };
    PathBuf::from(OsStr::from_bytes(dir.to_bytes()))
}

fn find_git() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|git| git.is_absolute() && git.is_file())
        .expect("git on PATH")
}

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// Copies `fixtures/<name>` into `dest` with the spec modes, whatever the umask: 0755 directories,
/// 0644 files and 0640 for `.fixturehost/settings.toml`, which git cannot record.
pub fn copy_fixture(name: &str, dest: &Path) {
    copy_tree(&repo_root().join("fixtures").join(name), dest);
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    set_mode(to, 0o755);
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let (source, dest) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&source, &dest);
        } else {
            fs::write(&dest, fs::read(&source).unwrap()).unwrap();
            let private = dest.ends_with(".fixturehost/settings.toml");
            set_mode(&dest, if private { 0o640 } else { 0o644 });
        }
    }
}

/// Every path below `dir`, relative to it, with its BLAKE3 and mode. A directory reads `dir` and
/// a symlink `link:<target>`; neither is followed.
pub fn manifest(dir: &Path) -> BTreeMap<PathBuf, (String, u32)> {
    let mut out = BTreeMap::new();
    list(dir, dir, &mut out);
    out
}

fn list(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, (String, u32)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = fs::symlink_metadata(&path).unwrap();
        let digest = if meta.is_dir() {
            list(root, &path, out);
            "dir".to_owned()
        } else if meta.is_symlink() {
            format!("link:{}", fs::read_link(&path).unwrap().display())
        } else if meta.is_file() {
            blake3::hash(&fs::read(&path).unwrap()).to_hex().to_string()
        } else {
            "special".to_owned()
        };
        let name = path.strip_prefix(root).unwrap().to_path_buf();
        out.insert(name, (digest, meta.mode() & 0o7777));
    }
}

const START_MARKERS: [&[u8]; 2] = [b"# >>> blindhunk:", b"<!-- >>> blindhunk:"];
const END_MARKERS: [&[u8]; 2] = [b"# <<< blindhunk:", b"<!-- <<< blindhunk:"];

fn strip_eol(bytes: &mut Vec<u8>) {
    let eol = if bytes.ends_with(b"\r\n") {
        2
    } else {
        usize::from(bytes.ends_with(b"\n"))
    };
    bytes.truncate(bytes.len() - eol);
}

/// The bytes outside every managed region: the marker lines, the body, the end line's EOL and the
/// separator before the region go. A region at EOF is taken to follow a file that had no final
/// EOL, as both committed targets do (`AGENTS.md`, `settings.toml`); for an original that ended
/// with one, compare with its bytes less that EOL. Panics on an unpaired marker.
pub fn outside_regions(bytes: &[u8]) -> Vec<u8> {
    let mut blocks = Vec::new();
    let (mut open, mut at) = (None, 0);
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        if START_MARKERS.iter().any(|m| line.starts_with(m)) {
            assert!(open.replace(at).is_none(), "nested managed region");
        }
        at += line.len();
        if END_MARKERS.iter().any(|m| line.starts_with(m)) {
            blocks.push((open.take().expect("end marker without a start"), at));
        }
    }
    assert!(open.is_none(), "unterminated managed region");
    // Regions with only their blank line between them form one run.
    let adjacent = |i: usize| matches!(&bytes[blocks[i - 1].1..blocks[i].0], b"\n" | b"\r\n");
    let mut out = Vec::new();
    let mut copied = 0;
    for (i, &(start, end)) in blocks.iter().enumerate() {
        out.extend_from_slice(&bytes[copied..start]);
        strip_eol(&mut out);
        let first_of_run = i == 0 || !adjacent(i);
        let run_end = (i + 1..blocks.len())
            .take_while(|&j| adjacent(j))
            .last()
            .map_or(end, |j| blocks[j].1);
        if first_of_run && run_end == bytes.len() {
            strip_eol(&mut out);
        }
        copied = end;
    }
    out.extend_from_slice(&bytes[copied..]);
    out
}

/// The `doctor-mixed` repository in `env`: committed on `main`, with `origin/main` at HEAD.
pub fn doctor_mixed(env: &Env) -> PathBuf {
    let repo = env.root.path().canonicalize().unwrap().join("doctor-mixed");
    copy_fixture("repos/doctor-mixed", &repo);
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "-A"],
        &["commit", "-q", "-m", "doctor-mixed"],
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    ] {
        git(env, &repo, args);
    }
    repo
}

/// Runs the private `git` in `cwd` without any inherited variable and returns its stdout.
pub fn git(env: &Env, cwd: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new(env.bin.join("git"));
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.vars())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C");
    for who in ["AUTHOR", "COMMITTER"] {
        cmd.env(format!("GIT_{who}_NAME"), "t")
            .env(format!("GIT_{who}_EMAIL"), "t@example.com")
            .env(format!("GIT_{who}_DATE"), "2026-01-01T00:00:00Z");
    }
    let out = cmd.output().expect("spawn git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// Gives `cmd` only the `Env` variables, no stdin and no core file: a crash test's abort must
/// not leave one in a manifest.
pub fn confine<'a>(env: &Env, cwd: &Path, cmd: &'a mut Command) -> &'a mut Command {
    cmd.current_dir(cwd)
        .env_clear()
        .envs(env.vars())
        .stdin(Stdio::null());
    // SAFETY: the hook only calls `setrlimit`, which is async-signal-safe, and allocates nothing.
    unsafe { cmd.pre_exec(no_core) }
}

fn no_core() -> io::Result<()> {
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `setrlimit` only reads the live local it is given.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The binary, confined to `env`; a test adds its hook variables to it.
pub fn command(env: &Env, cwd: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    confine(env, cwd, cmd.args(args));
    cmd
}

pub fn run(env: &Env, cwd: &Path, args: &[&str]) -> Output {
    command(env, cwd, args).output().expect("spawn blindhunk")
}

/// The domain `name` of the doctor report.
pub fn domain<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["domains"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == name)
        .unwrap()
}

/// The ID and status of each item of the domain `name`.
pub fn items(report: &Value, name: &str) -> Vec<(String, String)> {
    let text = |v: &Value| v.as_str().unwrap().to_owned();
    domain(report, name)["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (text(&i["id"]), text(&i["status"])))
        .collect()
}

/// `all` as owned pairs.
pub fn pairs(all: &[(&str, &str)]) -> Vec<(String, String)> {
    all.iter()
        .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
        .collect()
}

/// The item `id` of the domain `name`.
pub fn item<'a>(report: &'a Value, name: &str, id: &str) -> &'a Value {
    domain(report, name)["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id)
        .unwrap_or_else(|| panic!("no `{id}` in {name}: {}", domain(report, name)))
}

/// The numerator, denominator and unknown count of the domain `name`.
pub fn counts(report: &Value, name: &str) -> (u64, u64, u64) {
    let d = domain(report, name);
    let n = |field: &str| d[field].as_u64().unwrap();
    (n("numerator"), n("denominator"), n("unknown"))
}

/// The store of `env`.
pub fn location(env: &Env) -> Location {
    Location {
        data: env.blindhunk_home.join("data"),
        cache: env.blindhunk_home.join("cache"),
    }
}

/// The canonical root of `env`.
pub fn base(env: &Env) -> PathBuf {
    env.root.path().canonicalize().unwrap()
}
