#![allow(dead_code, reason = "each test binary uses only some of these helpers")]
//! Shared fixtures for tests that drive `blindhunk` against real Git repositories (built with the
//! `git` CLI at test time, never checked in). Frozen after the git-snapshot slice.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

use blindhunk_core::report::Report;
use serde_json::Value;

pub const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");

/// Writes the executable script `path`. A child process writes the file that runs: a write
/// descriptor held here would be inherited by another test's fork and make it "Text file busy".
pub fn script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    let draft = tempfile::NamedTempFile::new().unwrap();
    fs::write(draft.path(), text).unwrap();
    fs::set_permissions(draft.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let mut copy = Command::new("cp");
    let status = copy.arg("-p").arg(draft.path()).arg(path).status();
    assert!(status.unwrap().success(), "cp to {}", path.display());
}

/// Gives this test process a temp `BLINDHUNK_HOME`, so an in-process adapter never journals into
/// the user's data directory. Call before anything in the test reads it.
pub fn temp_home() {
    static SET: std::sync::Once = std::sync::Once::new();
    SET.call_once(|| {
        let home = tempfile::Builder::new()
            .prefix("bh-home-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap()
            .keep();
        // SAFETY: readers of the variable call this first and `Once` holds them until it is set;
        // std's other environment reads take the same lock as `set_var`.
        unsafe { std::env::set_var("BLINDHUNK_HOME", home) };
    });
}

pub fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// A Git repository in a temporary directory; `dir` is canonical.
pub struct GitRepo {
    pub tmp: tempfile::TempDir,
    pub dir: PathBuf,
}

impl GitRepo {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("repo");
        fs::create_dir(&dir).unwrap();
        let repo = Self {
            dir: dir.canonicalize().unwrap(),
            tmp,
        };
        repo.git(&["init", "-q", "-b", "main"]);
        repo
    }

    pub fn command(&self) -> Command {
        let mut cmd = Command::new("git");
        // A test run started by a git hook inherits `GIT_DIR` and friends: the fixture's traps and
        // commits would land in the developer's own repository.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(name);
            }
        }
        let home = self.tmp.path().join("home");
        cmd.current_dir(&self.dir)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("HOME", home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("LC_ALL", "C");
        cmd
    }

    /// Runs `git` in the repository and returns stdout; any failure fails the test.
    pub fn git_out(&self, args: &[&str]) -> Vec<u8> {
        let out = self.command().args(args).output().expect("spawn git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out.stdout
    }

    pub fn git(&self, args: &[&str]) -> String {
        String::from_utf8(self.git_out(args)).unwrap().trim().into()
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    pub fn write(&self, rel: &str, bytes: &str) {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    pub fn commit_all(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }
}

/// Runs the binary and fails the test when it does not finish within `limit`.
pub fn run_with_timeout(
    args: &[&str],
    cwd: Option<&Path>,
    env: &[(&str, &Path)],
    limit: Duration,
) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn blindhunk");
    let start = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "blindhunk {args:?} did not finish within {} s",
                limit.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

/// Runs the binary and fails the test when it does not finish within a minute.
pub fn run_blindhunk_env(args: &[&str], cwd: &Path, env: &[(&str, &Path)]) -> Output {
    run_with_timeout(args, Some(cwd), env, Duration::from_secs(60))
}

pub fn run_blindhunk(args: &[&str], cwd: &Path) -> Output {
    run_blindhunk_env(args, cwd, &[])
}

/// `snapshot --format json` of `dir` with extra flags; exit 0 and valid JSON are asserted.
pub fn snapshot_json(dir: &Path, extra: &[&str]) -> Value {
    let mut args = vec!["snapshot", "--format", "json"];
    args.extend_from_slice(extra);
    let out = run_blindhunk(&args, dir);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

/// `snapshot --format json` of `dir` with `BLINDHUNK_HOME` set to `home`; exit 0 and valid JSON are asserted.
pub fn ok_json_env(args: &[&str], dir: &Path, home: &Path) -> Value {
    let mut full = vec!["snapshot", "--format", "json"];
    full.extend_from_slice(args);
    let out = run_blindhunk_env(&full, dir, &[("BLINDHUNK_HOME", home)]);
    assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

/// The one JSON error object on stderr.
pub fn error_of(out: &Output) -> Value {
    let v: Value = serde_json::from_slice(&out.stderr)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    v["error"].clone()
}

/// `(a, b)` string fields of every element of `v["entries"]`.
pub fn pairs(v: &Value, a: &str, b: &str) -> Vec<(String, String)> {
    v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e[a].as_str().unwrap().to_owned(),
                e[b].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

pub fn rows(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(p, s)| ((*p).into(), (*s).into()))
        .collect()
}

pub fn entry<'a>(v: &'a Value, path: &str) -> &'a Value {
    v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == path)
        .unwrap_or_else(|| panic!("no entry {path}: {}", v["entries"]))
}

fn manifest_walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
    for e in fs::read_dir(dir).unwrap() {
        let path = e.unwrap().path();
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let md = fs::symlink_metadata(&path).unwrap();
        if md.is_dir() {
            // A directory is an entry of its own, so a new empty directory shows up.
            out.insert(
                format!("{rel}/"),
                format!("dir:{:o}:{}.{:09}", md.mode(), md.mtime(), md.mtime_nsec()),
            );
            manifest_walk(root, &path, out);
        } else if md.is_symlink() {
            let target = fs::read_link(&path).unwrap();
            out.insert(rel, format!("link:{}", target.display()));
        } else {
            let sum = digest(&fs::read(&path).unwrap());
            out.insert(
                rel,
                format!(
                    "{:o}:{sum}:{}.{:09}",
                    md.mode(),
                    md.mtime(),
                    md.mtime_nsec()
                ),
            );
        }
    }
}

/// BLAKE3, mode and mtime of every file in the worktree and under `.git/`, mode and mtime of every
/// directory (so an empty new one, or an entry created and removed, shows up), plus the `.git/index`
/// mtime in nanoseconds under the key `.git/index mtime`.
pub fn tree_manifest(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    manifest_walk(root, root, &mut out);
    let md = fs::metadata(root.join(".git/index")).unwrap();
    out.insert(
        ".git/index mtime".into(),
        format!("{}.{:09}", md.mtime(), md.mtime_nsec()),
    );
    out
}

fn set_mtime(path: &Path, secs_ago: u64) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(secs_ago))
        .unwrap();
}

/// A dirty checkout armed to trip a careless reader: an untracked file, `src/lib.rs` staged as `v2`
/// and edited to `v3`, a stash, a tracked file with a touched mtime and unchanged content, and a
/// `.git/index` older than that file so a refresh would rewrite it.
pub fn armed_dirty_repo() -> GitRepo {
    let r = GitRepo::new();
    r.write("src/lib.rs", "v1\n");
    r.write("tests/t.rs", "t\n");
    r.write("touched.txt", "same\n");
    r.write("stashed.txt", "s1\n");
    r.commit_all("base");
    r.write("src/lib.rs", "v2\n");
    r.git(&["add", "src/lib.rs"]);
    r.write("src/lib.rs", "v3\n");
    r.write("stashed.txt", "s2\n");
    r.git(&["stash", "push", "-q", "--", "stashed.txt"]);
    r.write("untracked.txt", "u\n");
    set_mtime(&r.path("touched.txt"), 60);
    set_mtime(&r.path(".git/index"), 2 * 86_400);
    r
}

/// A dirty repo whose config would run code on every Git command that honours it: clean, smudge,
/// textconv, external diff, fsmonitor (with the index extension) and three hooks, each creating a
/// marker file in `markers` (empty when this returns). The clean filter upper-cases bytes, so a
/// digest of filtered content never equals the raw one.
pub struct ConfigRepo {
    pub repo: GitRepo,
    pub markers: PathBuf,
}

impl ConfigRepo {
    pub fn marker_names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.markers)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    pub fn clear_markers(&self) {
        for e in fs::read_dir(&self.markers).unwrap() {
            fs::remove_file(e.unwrap().path()).unwrap();
        }
    }
}

pub fn armed_config_repo() -> ConfigRepo {
    let r = GitRepo::new();
    let markers = r.tmp.path().join("markers");
    fs::create_dir(&markers).unwrap();
    let m = markers.display();
    r.write("src/lib.rs", "alpha\n");
    r.write("b.txt", "beta\n");
    r.write("c.txt", "gamma\n");
    r.write("d.txt", "delta\n");
    r.commit_all("base");
    r.write(".gitattributes", "* filter=mark diff=mark\n");
    r.commit_all("attributes");
    r.write("b.txt", "beta2\n");
    r.git(&["add", "b.txt"]);
    r.write("src/lib.rs", "alpha-edit\n");
    let fsmonitor = r.tmp.path().join("fsmonitor.sh");
    script(
        &fsmonitor,
        &format!("#!/bin/sh\ntouch {m}/fsmonitor\nprintf '\\0/'\n"),
    );
    let configs = [
        ("filter.mark.clean", format!("touch {m}/clean; tr a-z A-Z")),
        ("filter.mark.smudge", format!("touch {m}/smudge; cat")),
        ("diff.mark.textconv", format!("touch {m}/textconv; cat")),
        ("diff.external", format!("touch {m}/external; true")),
        ("core.fsmonitor", fsmonitor.display().to_string()),
    ];
    for (key, value) in configs {
        r.git(&["config", key, &value]);
    }
    for hook in ["pre-commit", "post-checkout", "post-index-change"] {
        let path = r.path(&format!(".git/hooks/{hook}"));
        script(&path, &format!("#!/bin/sh\ntouch {m}/{hook}\n"));
    }
    r.git(&["update-index", "--fsmonitor"]);
    let repo = ConfigRepo { repo: r, markers };
    repo.clear_markers();
    // Same content, different stat data: a refresh (`diff-files`, `diff-index`) must run the clean
    // filter on it to find out, so any injected one fires the marker.
    set_mtime(&repo.repo.path("d.txt"), 60);
    repo
}

/// Two independent copies of the same fixture: one to measure, one to run the positive control on.
pub fn twin<T>(build: impl Fn() -> T) -> (T, T) {
    (build(), build())
}

/// A directory holding an executable `git` that runs `body`; put it alone on `PATH`.
pub fn stub_git(body: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    script(&dir.path().join("git"), &format!("#!/bin/sh\n{body}\n"));
    dir
}

/// Copies the directory `from` to `to`.
pub fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The root of this repository.
pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// Writes the `sh` script `name` of `dir` that runs `body`.
pub fn sh_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    script(&path, &format!("#!/bin/sh\n{body}\n"));
    path
}

/// The line `path` holds once a child has written it.
pub fn wait_for(path: &Path) -> String {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        match fs::read_to_string(path) {
            Ok(text) if text.ends_with('\n') => return text,
            _ => assert!(Instant::now() < end, "{} never written", path.display()),
        }
        sleep(Duration::from_millis(20));
    }
}

/// Live processes whose working directory or command line names `dir`.
pub fn survivors(dir: &Path) -> Vec<String> {
    let needle = dir.display().to_string();
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| {
            let proc = e.ok()?.path();
            let pid = proc.file_name()?.to_str()?.parse::<u32>().ok()?;
            let cmdline =
                String::from_utf8_lossy(&fs::read(proc.join("cmdline")).ok()?).replace('\0', " ");
            let cwd = fs::read_link(proc.join("cwd")).unwrap_or_default();
            (cwd.starts_with(dir) || cmdline.contains(&needle)).then(|| format!("{pid} {cmdline}"))
        })
        .collect()
}

/// Each stage of `r` with its verdict and findings.
pub fn shape(r: &Report) -> Vec<String> {
    r.stages
        .iter()
        .map(|s| {
            let findings: Vec<_> = s
                .findings
                .iter()
                .map(|f| {
                    let case = f.witness.as_ref().map(|w| w.case_id.as_str());
                    (f.rule.as_str(), f.certainty, case)
                })
                .collect();
            format!("{} {:?} {findings:?}", s.stage, s.verdict.state)
        })
        .collect()
}

/// The number of work directories below `dir`.
pub fn bh_work_entries(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("bh-work-")
        })
        .count()
}
