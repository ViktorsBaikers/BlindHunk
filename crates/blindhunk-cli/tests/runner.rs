#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

mod support;

use blindhunk_cli::runtime::runner::{self, Invocation};
use blindhunk_core::report::{ErrorClass, ExitKind, Report};

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const LIMIT: Duration = Duration::from_secs(60);

fn alive(pid: &str) -> bool {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok();
    match stat {
        Some(s) => s
            .rsplit(')')
            .next()
            .is_some_and(|t| !t.trim_start().starts_with('Z')),
        None => Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success()),
    }
}

fn wait_gone(pids: &[&str]) {
    let end = Instant::now() + LIMIT;
    while pids.iter().any(|p| alive(p)) {
        assert!(Instant::now() < end, "survivors among {pids:?}");
        sleep(Duration::from_millis(20));
    }
}

fn wait_for(path: &Path) -> String {
    let end = Instant::now() + LIMIT;
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && text.ends_with('\n')
        {
            return text;
        }
        assert!(Instant::now() < end, "{} never written", path.display());
        sleep(Duration::from_millis(20));
    }
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn bh_entries(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("bh-"))
        .collect()
}

#[test]
fn timeout_kills_process_group() {
    support::temp_home();
    let scratch = tempfile::tempdir().unwrap();
    let pidfile = scratch.path().join("pids");
    let work = runner::work_dir().unwrap();
    let cwd = work.path().to_path_buf();
    let body = format!("sleep 600 & echo \"$$ $!\" > {}; wait", pidfile.display());
    let started = Instant::now();
    let outcome = runner::run(&Invocation {
        argv: vec![
            "sh".into(),
            "-c".into(),
            body,
            format!("{}/probe", cwd.display()),
        ],
        env: runner::sanitized_env(Path::new("/usr/bin"), &cwd),
        cwd: cwd.clone(),
        // The shell must have written its pids by then, and only the timeout ends the run.
        timeout: Duration::from_secs(10),
    })
    .unwrap();
    assert!(started.elapsed() < LIMIT);
    assert_eq!(outcome.exit.kind, ExitKind::Timeout);
    assert!(!outcome.oversized);
    assert_eq!(outcome.argv[3], "{work}/probe");
    let pids = fs::read_to_string(&pidfile).unwrap();
    let pids: Vec<&str> = pids.split_whitespace().collect();
    assert_eq!(pids.len(), 2);
    wait_gone(&pids);
}

fn fake_python(dir: &Path, body: &str) -> PathBuf {
    script(
        dir,
        "fake-python",
        &format!("for a in \"$@\"; do [ \"$a\" = -c ] && {{ echo 9.2.0; exit 0; }}; done\n{body}"),
    )
}

#[test]
fn oversized_output_is_budget_exhausted() {
    support::temp_home();
    let work = runner::work_dir().unwrap();
    let outcome = runner::run(&Invocation {
        argv: vec![
            "sh".into(),
            "-c".into(),
            "head -c 17000000 /dev/zero".into(),
        ],
        env: runner::sanitized_env(Path::new("/usr/bin"), work.path()),
        cwd: work.path().to_path_buf(),
        timeout: LIMIT,
    })
    .unwrap();
    assert!(outcome.oversized);
    assert!(outcome.stdout.len() as u64 <= runner::OUTPUT_CAP);

    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let fake = fake_python(scratch.path(), "head -c 17000000 /dev/zero");
    let out = Command::new(BIN)
        .args(["demo", "--runtime", "python", "--format", "json"])
        .env("BLINDHUNK_PYTHON", &fake)
        .env("TMPDIR", tmp.path())
        .env("BLINDHUNK_HOME", tmp.path().join("home"))
        .output()
        .unwrap();
    let report: Report = serde_json::from_slice(&out.stdout).unwrap();
    let suites: Vec<_> = report
        .observations
        .iter()
        .filter(|o| o.suite.is_some())
        .collect();
    assert_eq!(suites.len(), 9);
    assert!(suites.iter().all(|o| {
        o.error_class == Some(blindhunk_core::report::ErrorClass::BudgetExhausted)
            && o.status == blindhunk_core::report::CheckStatus::Inconclusive
    }));
    assert_eq!(out.status.code(), Some(2));
    assert!(bh_entries(tmp.path()).is_empty());
}

#[test]
fn sigint_exits_130_without_survivors() {
    let scratch = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let pidfile = scratch.path().join("pids");
    let fake = fake_python(
        scratch.path(),
        &format!("sleep 60 &\necho \"$$ $!\" > {}\nwait", pidfile.display()),
    );
    let child = Command::new(BIN)
        .args(["demo", "--runtime", "python", "--format", "json"])
        .env("BLINDHUNK_PYTHON", &fake)
        .env("TMPDIR", tmp.path())
        .env("BLINDHUNK_HOME", tmp.path().join("home"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pids = wait_for(&pidfile);
    let pids: Vec<&str> = pids.split_whitespace().collect();
    assert_eq!(pids.len(), 2);
    assert!(
        bh_entries(tmp.path())
            .iter()
            .any(|n| n.starts_with("bh-work-"))
    );
    let sent = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130));
    assert!(out.stdout.is_empty(), "stdout: {:?}", out.stdout);
    assert_eq!(
        String::from_utf8_lossy(&out.stderr).trim(),
        "cancelled; 9 cells not run"
    );
    wait_gone(&pids);
    assert!(bh_entries(tmp.path()).is_empty());
}

fn sh(work: &Path, body: &str, timeout: Duration) -> runner::RunOutcome {
    support::temp_home();
    runner::run(&Invocation {
        argv: vec!["sh".into(), "-c".into(), body.into()],
        env: runner::sanitized_env(Path::new("/usr/bin"), work),
        cwd: work.to_path_buf(),
        timeout,
    })
    .unwrap()
}

#[test]
fn child_env_is_exactly_the_sanitized_set() {
    assert!(
        std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
        "parent env has nothing to leak"
    );
    let work = runner::work_dir().unwrap();
    let outcome = sh(work.path(), "env", LIMIT);
    let seen: std::collections::BTreeMap<_, _> = outcome
        .stdout
        .lines()
        .filter_map(|l| l.split_once('='))
        .filter(|(k, _)| !["PWD", "OLDPWD", "SHLVL", "_"].contains(k))
        .collect();
    let root = seen["HOME"].strip_suffix("/home").expect("scratch home");
    let name = Path::new(root).file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("bh-work-"), "{root}");
    let at = |rel: &str| format!("{root}/{rel}");
    let scratch = [
        ("HOME", at("home")),
        ("TMPDIR", at("tmp")),
        ("XDG_CACHE_HOME", at("xdg/cache")),
        ("XDG_CONFIG_HOME", at("xdg/config")),
        ("XDG_DATA_HOME", at("xdg/data")),
        ("XDG_RUNTIME_DIR", at("xdg/runtime")),
        ("XDG_STATE_HOME", at("xdg/state")),
    ];
    let mut expected = std::collections::BTreeMap::from([
        ("CI", "1"),
        ("LANG", "C.UTF-8"),
        ("NO_COLOR", "1"),
        ("PATH", "/usr/bin:/usr/bin:/bin"),
        ("TZ", "UTC"),
    ]);
    expected.extend(scratch.iter().map(|(k, v)| (*k, v.as_str())));
    assert_eq!(seen, expected);
}

#[test]
fn leader_exit_does_not_leave_stragglers() {
    let scratch = tempfile::tempdir().unwrap();
    let pidfile = scratch.path().join("pid");
    let work = runner::work_dir().unwrap();
    let body = format!("sleep 60 &\necho $! > {}", pidfile.display());
    let outcome = sh(work.path(), &body, LIMIT);
    assert_eq!(
        (outcome.exit.kind, outcome.exit.code),
        (ExitKind::Exited, Some(0))
    );
    let pid = wait_for(&pidfile);
    wait_gone(&[pid.trim()]);
}

#[test]
fn running_oversize_kills_group_without_waiting_for_timeout() {
    let scratch = tempfile::tempdir().unwrap();
    let pidfile = scratch.path().join("pid");
    let work = runner::work_dir().unwrap();
    let body = format!("sleep 60 &\necho $! > {}\ncat /dev/zero", pidfile.display());
    let started = Instant::now();
    let outcome = sh(work.path(), &body, LIMIT);
    assert!(outcome.oversized);
    assert_ne!(outcome.exit.kind, ExitKind::Timeout);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let pid = wait_for(&pidfile);
    wait_gone(&[pid.trim()]);
}

/// A directory sits where the result file goes back, so the write fails after the run.
#[test]
fn an_unwritable_result_file_is_an_internal_ending_that_keeps_the_record() {
    support::temp_home();
    let work = runner::work_dir().unwrap();
    let cwd = work.path().to_path_buf();
    fs::create_dir(cwd.join("junit.xml")).unwrap();
    let inv = Invocation {
        argv: ["/bin/sh", "-c", "echo result > junit.xml"]
            .map(String::from)
            .to_vec(),
        env: vec![("PATH".into(), "/usr/bin:/bin".into())],
        cwd,
        timeout: LIMIT,
    };
    let outcome = runner::run(&inv).expect("an ending, not an error");
    assert_eq!(outcome.class, Some(ErrorClass::Internal));
    assert_eq!(outcome.exit.kind, ExitKind::InProcess);
    let remedy = outcome.remedy.unwrap_or_default();
    assert!(remedy.contains("junit.xml"), "{remedy}");
    assert!(outcome.execution.is_some());
}
