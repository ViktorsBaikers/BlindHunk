#![cfg(target_os = "linux")]
#![cfg_attr(
    not(feature = "test-hooks"),
    allow(dead_code, reason = "some helpers serve only the `test-hooks` tests")
)]
//! Crash recovery through the binary. Every store is a temp `BLINDHUNK_HOME` and every scratch a
//! temp `TMPDIR`; the isolated test reads the prepared dependencies through a link.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const DEMO: [&str; 4] = ["demo", "--runtime", "python", "--json"];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

struct Sandbox {
    _dir: tempfile::TempDir,
    tmp: PathBuf,
    home: PathBuf,
    checkout: PathBuf,
}

impl Sandbox {
    /// A temp root, store and Git checkout.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let [tmp, home, checkout] = ["tmp", "home", "checkout"].map(|n| {
            let path = base.join(n);
            fs::create_dir(&path).unwrap();
            path
        });
        fs::write(checkout.join("retry.py"), "def retry():\n    pass\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "."],
            &["commit", "-qm", "base"],
        ] {
            let status = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .current_dir(&checkout)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();
            assert!(status.success());
        }
        Self {
            _dir: dir,
            tmp,
            home,
            checkout,
        }
    }

    fn blindhunk(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .current_dir(&self.checkout)
            .env("TMPDIR", &self.tmp)
            .env("BLINDHUNK_HOME", &self.home)
            .env_remove("BLINDHUNK_PYTHON")
            .env_remove("BLINDHUNK_TEST_ABORT_AFTER_SPAWN")
            .stdin(Stdio::null());
        cmd
    }

    fn journal(&self) -> PathBuf {
        self.home.join("data/journal")
    }

    /// The records of the only journal entry.
    fn entry(&self) -> Vec<Value> {
        let mut entries: Vec<_> = fs::read_dir(self.journal())
            .expect("a journal")
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1, "{entries:?}");
        let text = fs::read_to_string(entries.pop().unwrap()).unwrap();
        println!("journal:\n{text}");
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Every file of the checkout, `.git` included, with its digest and mode.
    fn manifest(&self) -> BTreeMap<PathBuf, (String, u32)> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, (String, u32)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    out.insert(path.clone(), ("dir".into(), meta.mode()));
                    walk(&path, out);
                } else {
                    let digest = blake3::hash(&fs::read(&path).unwrap()).to_hex().to_string();
                    out.insert(path, (digest, meta.mode()));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.checkout, &mut out);
        out
    }

    /// The next executing start: the demo at trusted-local, which must report `recovered` runs.
    fn next_start(&self, recovered: u64) {
        let out = self.blindhunk(&DEMO).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["run"]["execution"]["recovered_runs"], recovered);
    }
}

fn script(path: &Path, body: &str) -> PathBuf {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    path.to_path_buf()
}

/// The journal entry of a dead owner whose process group still lives: its sleeper, the sleeper's
/// pid and the entry. The next recovery ends both and counts one run.
fn plant(sandbox: &Sandbox) -> (Orphans, String, PathBuf) {
    let orphan = Command::new("sh")
        .args(["-c", "sleep 120 >/dev/null 2>&1 & echo $!"])
        .output()
        .unwrap();
    let pid = String::from_utf8(orphan.stdout).unwrap().trim().to_owned();
    let sleeper = Orphans(vec![pid.clone()]);
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<&str> = stat
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .collect();
    let (pgid, start): (u32, u64) = (fields[2].parse().unwrap(), fields[19].parse().unwrap());
    let me = std::process::id();
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let pid_ns = fs::metadata("/proc/self/ns/pid").unwrap().ino();
    let entry = format!(
        "{}\n{}\n",
        serde_json::json!({"v": 1, "type": "start", "run_id": "run-planted",
            "owner": {"pid": me, "starttime": 1}, "tier": "trusted-local",
            "temp_root": sandbox.tmp, "scratch": sandbox.tmp.join("bh-work-planted"),
            "container": null, "label": null, "at": 0,
            "boot": boot.trim(), "pid_ns": pid_ns}),
        serde_json::json!({"v": 1, "type": "root", "pid": pid.parse::<u32>().unwrap(),
            "starttime": start, "pgid": pgid}),
    );
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(sandbox.journal())
        .unwrap();
    let planted = sandbox.journal().join("run-planted.jsonl");
    fs::write(&planted, entry).unwrap();
    fs::set_permissions(&planted, fs::Permissions::from_mode(0o600)).unwrap();
    (sleeper, pid, planted)
}

/// An interpreter whose every run sleeps with a child, both ignoring SIGPIPE.
fn sleeper(dir: &Path) -> (PathBuf, PathBuf) {
    let pids = dir.join("pids");
    let body = format!(
        "trap '' PIPE\nsleep 120 &\necho \"$$ $!\" > {}\nwait",
        pids.display()
    );
    (script(&dir.join("python"), &body), pids)
}

fn wait_for(path: &Path) -> String {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        match fs::read_to_string(path) {
            Ok(text) if text.ends_with('\n') => return text,
            _ => assert!(Instant::now() < end, "{} never written", path.display()),
        }
        sleep(Duration::from_millis(20));
    }
}

fn alive(pid: &str) -> bool {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let state = stat.rsplit(')').next().unwrap_or_default().trim_start();
    !state.is_empty() && !state.starts_with('Z')
}

/// Live processes whose working directory or command line names `dir`.
fn survivors(dir: &Path) -> Vec<String> {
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

/// The `bh-work-*` directories in `tmp`: run scratches and the CLI's staging directories.
fn work_dirs(tmp: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<_> = fs::read_dir(tmp)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains("/bh-work-"))
        .collect();
    dirs.sort();
    dirs
}

/// A `bh-work-` directory no journal names; recovery must leave it.
fn bystander(tmp: &Path) -> PathBuf {
    let dir = tmp.join("bh-work-bystander");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("keep"), "keep").unwrap();
    dir
}

/// Kills the given pids of the sleeping interpreter, should a test fail before recovery does.
struct Orphans(Vec<String>);

impl Drop for Orphans {
    fn drop(&mut self) {
        for pid in self.0.iter().filter(|p| alive(p)) {
            let _ = Command::new("kill").args(["-KILL", pid]).status();
        }
    }
}

fn killed(mut command: Command) -> u32 {
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let status = child.wait().unwrap();
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(9),
        "{status:?}"
    );
    pid
}

#[test]
fn the_recovery_count_is_on_stderr_only_when_no_report_shows_it() {
    let sandbox = Sandbox::new();
    let count = "recovered 1 interrupted run(s)";
    // Passes the check for an existing file, then cannot be written after the run.
    let unwritable = sandbox.tmp.join("missing/report");
    let out_args = ["--output", unwritable.to_str().unwrap()];
    for (extra, code, on_stderr) in [(&out_args[..], 3, 1), (&[], 0, 0)] {
        let _planted = plant(&sandbox);
        let out = sandbox.blindhunk(&DEMO).args(extra).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{stderr}");
        assert_eq!(stderr.matches(count).count(), on_stderr, "{stderr}");
    }
}

#[cfg(feature = "test-hooks")]
#[test]
fn sigkill_mid_run_trusted_local_recovers_on_next_start() {
    let venv = root().join("fixtures/retry/python/.venv/bin/python");
    assert!(venv.is_file(), "pytest is not provisioned");
    let sandbox = Sandbox::new();
    let (python, pidfile) = sleeper(&sandbox.tmp);
    let bystander = bystander(&sandbox.tmp);
    let before = sandbox.manifest();
    let mut command = sandbox.blindhunk(&DEMO);
    command
        .env("BLINDHUNK_PYTHON", &python)
        .env("BLINDHUNK_TEST_ABORT_AFTER_SPAWN", "2");
    killed(command);
    let pids: Vec<String> = wait_for(&pidfile)
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let _orphans = Orphans(pids.clone());

    let records = sandbox.entry();
    assert_eq!(records[0]["type"], "start");
    for pid in &pids {
        assert!(alive(pid), "{pid} is not alive before the next start");
        assert!(
            records
                .iter()
                .any(|r| r["pid"] == pid.parse::<u32>().unwrap()),
            "{pid} is not journaled"
        );
    }
    let scratch = PathBuf::from(records[0]["scratch"].as_str().unwrap());
    assert!(scratch.is_dir());
    let left = work_dirs(&sandbox.tmp);
    assert_eq!(left.len(), 3, "bystander, scratch and staging: {left:?}");

    sandbox.next_start(1);
    assert_eq!(work_dirs(&sandbox.tmp), [bystander.as_path()]);
    assert!(bystander.join("keep").is_file());
    assert!(!pids.iter().any(|p| alive(p)), "{pids:?}");
    fs::remove_file(&python).unwrap();
    assert_eq!(survivors(&sandbox.tmp), Vec::<String>::new());
    assert!(!scratch.exists());
    assert!(!sandbox.journal().exists());
    let after = sandbox.manifest();
    let digest = |m| blake3::hash(format!("{m:?}").as_bytes()).to_hex();
    println!(
        "manifest {} entries: before {} after {}",
        before.len(),
        digest(&before),
        digest(&after)
    );
    assert_eq!(before, after);
    sandbox.next_start(0);
}

/// Copies the prepared dependency cache's location into the sandbox store by link.
fn link_prepared(sandbox: &Sandbox) {
    let deps = root().join("target/bh-isolated-home/cache/deps");
    assert!(deps.is_dir(), "run prepare-isolated-home first");
    fs::create_dir(sandbox.home.join("cache")).unwrap();
    symlink(deps, sandbox.home.join("cache/deps")).unwrap();
}

/// The containers, running or not, of the blindhunk process `pid`.
fn owned_by(pid: u64) -> Vec<String> {
    let out: Output = Command::new("docker")
        .args(["ps", "-a", "--filter", "label=blindhunk.run", "--format"])
        .arg("{{.ID}} {{.State}} {{.Label \"blindhunk.owner\"}}")
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| {
            l.split(' ')
                .nth(2)
                .is_some_and(|o| o.starts_with(&format!("{pid}-")))
        })
        .map(str::to_owned)
        .collect()
}

/// Whether recovery warned that Docker did not answer within its limit.
fn docker_stalled(stderr: &str) -> bool {
    let stalls = [
        "(docker info ran past ",
        "cannot remove its containers: docker ps ran past ",
        "cannot remove its containers: docker rm ran past ",
        "Docker did not answer in time",
    ];
    stderr.lines().any(|line| {
        line.starts_with("warning: recovery: journal ") && stalls.iter().any(|s| line.contains(s))
    })
}

/// Removes what the killed process `0` left, should a test fail before recovery does.
struct Owned(u32);

impl Drop for Owned {
    fn drop(&mut self) {
        for line in owned_by(u64::from(self.0)) {
            if let Some(id) = line.split(' ').next() {
                let _ = Command::new("docker").args(["rm", "-f", id]).output();
            }
        }
    }
}

#[cfg(feature = "test-hooks")]
#[test]
fn sigkill_mid_run_isolated_recovers_on_next_start() {
    let up = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !up {
        assert!(
            std::env::var_os("BLINDHUNK_REQUIRE_DOCKER").is_none(),
            "docker is required but unavailable"
        );
        std::io::stderr()
            .write_all(b"NOT-RUN: docker unavailable\n")
            .unwrap();
        return;
    }
    let sandbox = Sandbox::new();
    link_prepared(&sandbox);
    // Holds every plan exec for a second, so the run is alive at the second poll.
    let bin = sandbox.tmp.join("bin");
    fs::create_dir(&bin).unwrap();
    let real = Command::new("sh")
        .args(["-c", "command -v docker"])
        .output()
        .unwrap();
    assert!(real.status.success(), "no docker on PATH: {real:?}");
    let real = String::from_utf8(real.stdout).unwrap();
    script(
        &bin.join("docker"),
        &format!(
            "case \"$*\" in *\" -i \"*) sleep 1;; esac\nexec {} \"$@\"",
            real.trim()
        ),
    );
    let bystander = bystander(&sandbox.tmp);
    let before = sandbox.manifest();
    let mut command = sandbox.blindhunk(&["demo", "--runtime", "python", "--tier", "isolated"]);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    command
        .env("PATH", path)
        .env("BLINDHUNK_TEST_ABORT_AFTER_SPAWN", "2");
    let _left = Owned(killed(command));

    let records = sandbox.entry();
    let run = records[0]["run_id"].as_str().unwrap().to_owned();
    assert!(records.iter().any(|r| r["type"] == "container"));
    let owner = records[0]["owner"]["pid"].as_u64().unwrap();
    let left = owned_by(owner);
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].contains(" running "), "{left:?}");
    let scratch = PathBuf::from(records[0]["scratch"].as_str().unwrap());
    assert!(scratch.is_dir());
    let dirs = work_dirs(&sandbox.tmp);
    assert_eq!(dirs.len(), 3, "bystander, scratch and staging: {dirs:?}");

    // Docker may stall past the time recovery gives it. That start keeps the entry, says why and
    // counts nothing, so a later one has to recover it. Any other empty start is a failure.
    let mut recovered = 0;
    for start in 1..=5 {
        let out = sandbox.blindhunk(&DEMO).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        recovered += report["run"]["execution"]["recovered_runs"]
            .as_u64()
            .unwrap();
        if recovered > 0 {
            break;
        }
        assert!(docker_stalled(&stderr), "nothing recovered: {stderr}");
        // Past libtest's capture: a pass that needed a retry must not look like a first one.
        let said = stderr.trim_end().replace('\n', "\\n");
        std::io::stderr()
            .write_all(
                format!("TOLERATED: Docker stall on next start {start}: {said}\n").as_bytes(),
            )
            .unwrap();
    }
    assert_eq!(recovered, 1);
    assert_eq!(work_dirs(&sandbox.tmp), [bystander.as_path()]);
    assert!(bystander.join("keep").is_file());
    let filter = format!("label=blindhunk.run={run}");
    let out = Command::new("docker")
        .args(["ps", "-aq", "--filter", &filter])
        .output()
        .unwrap();
    assert!(out.status.success());
    println!("label filter after recovery: {:?}", out.stdout);
    assert!(out.stdout.is_empty());
    assert!(!scratch.exists());
    assert!(!sandbox.journal().exists());
    assert_eq!(survivors(&sandbox.tmp), Vec::<String>::new());
    assert_eq!(before, sandbox.manifest());
}

#[test]
fn execution_journal_honors_blindhunk_home() {
    let sandbox = Sandbox::new();
    let decoy = sandbox.tmp.join("decoy");
    fs::create_dir(&decoy).unwrap();
    let (python, pidfile) = sleeper(&sandbox.tmp);
    let mut command = sandbox.blindhunk(&DEMO);
    let child = command
        .env("BLINDHUNK_PYTHON", &python)
        .env("HOME", &decoy)
        .env("XDG_DATA_HOME", decoy.join("data"))
        .env("SENTINEL_NAME", "SENTINEL_VALUE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pids = wait_for(&pidfile);
    let _orphans = Orphans(pids.split_whitespace().map(str::to_owned).collect());
    let records = sandbox.entry();
    let text = format!("{records:?}");
    assert!(
        !text.contains("SENTINEL") && !text.contains("pytest"),
        "{text}"
    );
    assert_eq!(
        fs::metadata(sandbox.journal()).unwrap().mode() & 0o777,
        0o700
    );
    assert_eq!(fs::read_dir(&decoy).unwrap().count(), 0);
    let kill = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    assert_eq!(child.wait_with_output().unwrap().status.code(), Some(130));
    assert!(!sandbox.journal().exists(), "a clean end leaves no entry");

    // A dead owner's entry waits for an executing command: snapshot, native demo and the
    // preparation preview leave it and what it names alone.
    let (_sleeper, pid, planted) = plant(&sandbox);
    for args in [
        &["snapshot", "--json"][..],
        &["demo", "--runtime", "native", "--json"],
        &["demo", "prepare", "--runtime", "python"],
    ] {
        let out = sandbox.blindhunk(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert!(planted.exists() && alive(&pid), "{args:?} recovered");
    }
    sandbox.next_start(1);
    assert!(!planted.exists() && !alive(&pid));
}

/// Ctrl-C during the demo's last runner call, whose container then cannot be removed: the cancel
/// stays the ending, and the user is told what was left.
#[test]
fn a_cancel_on_the_last_check_with_a_stuck_container_exits_130() {
    let up = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !up {
        assert!(
            std::env::var_os("BLINDHUNK_REQUIRE_DOCKER").is_none(),
            "docker is required but unavailable"
        );
        std::io::stderr()
            .write_all(b"NOT-RUN: docker unavailable\n")
            .unwrap();
        return;
    }
    let real = Command::new("sh")
        .args(["-c", "command -v docker"])
        .output()
        .unwrap();
    assert!(real.status.success(), "no docker on PATH: {real:?}");
    let real = String::from_utf8(real.stdout).unwrap();
    // Cancels at the start of runner call number `last`, and counts the calls.
    let demo = |last: usize| {
        let sandbox = Sandbox::new();
        link_prepared(&sandbox);
        let bin = sandbox.tmp.join("bin");
        fs::create_dir(&bin).unwrap();
        let calls = bin.join("calls");
        script(
            &bin.join("docker"),
            &format!(
                "case \"$1\" in\ncreate) echo >> {calls};;\nstart) if [ $(wc -l < {calls}) -eq {last} ]; then : > {stuck}; kill -INT $PPID; exec sleep 5; fi;;\nrm) [ -e {stuck} ] && exit 1;;\nesac\nexec {real} \"$@\"",
                calls = calls.display(),
                stuck = bin.join("stuck").display(),
                real = real.trim()
            ),
        );
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let child = sandbox
            .blindhunk(&["demo", "--runtime", "python", "--tier", "isolated"])
            .current_dir(root().join("fixtures/retry/python"))
            .env("PATH", path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _left = Owned(child.id());
        let out = child.wait_with_output().unwrap();
        let made = fs::read_to_string(&calls).unwrap().lines().count();
        // The run ids the journal still holds, one per entry.
        let entries: Vec<String> = fs::read_dir(sandbox.journal()).map_or_else(
            |_| Vec::new(),
            |d| {
                d.map(|e| e.unwrap().path())
                    .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
                    .collect()
            },
        );
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.code(), made, entries, stderr)
    };
    let (_, calls, entries, stderr) = demo(0);
    assert!(entries.is_empty(), "{entries:?} {stderr}");
    let (code, made, entries, stderr) = demo(calls);
    assert_eq!(made, calls, "{stderr}");
    assert_eq!(code, Some(130), "{stderr}");
    assert_eq!(entries.len(), 1, "{stderr}");
    let told = format!(
        "warning: left behind: cannot remove the container bh-{}:",
        entries[0]
    );
    assert!(stderr.contains(&told), "{stderr}");
}

#[test]
fn a_recovery_without_an_execution_record_is_still_told() {
    let sandbox = Sandbox::new();
    let (_sleeper, _, planted) = plant(&sandbox);
    let out = sandbox
        .blindhunk(&DEMO)
        .env("BLINDHUNK_PYTHON", "/nonexistent/python")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("recovered 1 interrupted run(s)"),
        "{stderr}"
    );
    assert!(!planted.exists());
}

/// A run can die while a preparation waits for the lock, so it looks again once it has it.
#[test]
fn preparation_recovers_again_once_it_holds_its_lock() {
    let sandbox = Sandbox::new();
    let apply = ["demo", "prepare", "--runtime", "python", "--apply"];
    let dead = "unix:///nonexistent/docker.sock";
    // Creates the store and the lock file, then fails for want of a daemon.
    let first = sandbox.blindhunk(&apply).env("DOCKER_HOST", dead).output();
    assert_eq!(first.unwrap().status.code(), Some(2));
    let lock = sandbox.home.join("cache/deps/python/.lock");
    let held = fs::File::options().write(true).open(&lock).unwrap();
    held.lock().unwrap();
    let child = sandbox
        .blindhunk(&apply)
        .env("DOCKER_HOST", dead)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let fds = format!("/proc/{}/fd", child.id());
    let waits = || {
        fs::read_dir(&fds).is_ok_and(|dir| {
            dir.flatten()
                .any(|fd| fs::read_link(fd.path()).is_ok_and(|to| to == lock))
        })
    };
    let end = Instant::now() + Duration::from_secs(60);
    while !waits() {
        assert!(
            Instant::now() < end,
            "the preparation never reached its lock"
        );
        sleep(Duration::from_millis(20));
    }
    let (_sleeper, _, planted) = plant(&sandbox);
    drop(held);
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("recovered 1 interrupted run(s)"),
        "{stderr}"
    );
    assert!(!planted.exists());
}

#[test]
fn a_cancelled_run_still_tells_what_recovery_did() {
    let sandbox = Sandbox::new();
    let (_sleeper, _, planted) = plant(&sandbox);
    let (python, pids) = sleeper(&sandbox.tmp);
    let child = sandbox
        .blindhunk(&DEMO)
        .env("BLINDHUNK_PYTHON", &python)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for(&pids);
    let kill = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(130), "{stderr}");
    assert!(
        stderr.contains("recovered 1 interrupted run(s)"),
        "{stderr}"
    );
    assert!(!planted.exists());
}
