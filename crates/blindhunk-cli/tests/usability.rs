//! What the text and the errors tell a user to do next. No test here needs a Docker daemon:
//! `DOCKER_HOST` names a socket that is not there.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const APPLY: &str = "blindhunk demo prepare --runtime python --apply";
const ISOLATED: [&str; 5] = ["demo", "--runtime", "python", "--tier", "isolated"];

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_blindhunk"));
    cmd.args(args)
        .current_dir(dir)
        .env("BLINDHUNK_HOME", dir.join("home"))
        .env("DOCKER_HOST", "unix:///nonexistent/docker.sock");
    cmd
}

fn run(dir: &Path, args: &[&str], code: i32) -> (String, String) {
    text(command(dir, args).output().unwrap(), code)
}

fn text(out: Output, code: i32) -> (String, String) {
    let [stdout, stderr] = [out.stdout, out.stderr].map(|b| String::from_utf8(b).unwrap());
    assert_eq!(out.status.code(), Some(code), "{stdout}{stderr}");
    (stdout, stderr)
}

#[test]
fn a_refused_run_says_why_once_and_a_written_report_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let (stdout, stderr) = run(dir.path(), &ISOLATED, 2);
    for start in [
        "  check cell:old@base: inconclusive refused: install or start Docker",
        "  check probe:candidate: inconclusive refused: ",
        "  diagnostics: ",
    ] {
        assert!(stdout.lines().any(|l| l.starts_with(start)), "{stdout}");
    }
    let checks = stdout
        .lines()
        .filter(|l| l.starts_with("  check cell:old@base:"));
    assert_eq!(checks.count(), 1, "{stdout}");
    assert!(!stderr.contains("runner unavailable"), "{stderr}");
    assert!(
        stderr.contains("refused: isolation_unavailable: "),
        "{stderr}"
    );

    let mut args = ISOLATED.to_vec();
    args.extend(["--output", "report.txt"]);
    run(dir.path(), &args, 2);
    let written = fs::read_to_string(dir.path().join("report.txt")).unwrap();
    assert!(
        written.contains("\nrefused: isolation_unavailable: "),
        "{written}"
    );
}

#[test]
fn invocation_errors_and_help_name_the_next_step() {
    let dir = tempfile::tempdir().unwrap();
    let (_, stderr) = run(dir.path(), &["demo", "prepare"], 3);
    assert!(stderr.contains("--runtime <RUNTIME>"), "{stderr}");
    assert!(
        stderr.contains("`blindhunk demo prepare --help`"),
        "{stderr}"
    );
    let (_, stderr) = run(dir.path(), &["demo", "--tier", "isolated"], 3);
    assert!(
        stderr.contains("`--runtime python` or `--runtime typescript`, or drop `--tier`"),
        "{stderr}"
    );
    let (help, _) = run(dir.path(), &["demo", "--help"], 0);
    for (tier, needs) in [("trusted-local:", "pytest"), ("isolated:", "Docker 29")] {
        let line = help.lines().find(|l| l.trim().starts_with(tier));
        assert!(line.is_some_and(|l| l.contains(needs)), "{help}");
    }
}

#[test]
fn preparation_names_the_next_command() {
    let dir = tempfile::tempdir().unwrap();
    let preview = ["demo", "prepare", "--runtime", "python"];
    let (stdout, _) = run(dir.path(), &preview, 0);
    let last = format!("to prepare, run: {APPLY}");
    assert_eq!(stdout.lines().last(), Some(last.as_str()), "{stdout}");
    let apply = ["demo", "prepare", "--runtime", "python", "--apply"];
    let (_, stderr) = run(dir.path(), &apply, 2);
    let remedy = stderr.lines().find(|l| l.starts_with("remedy: "));
    assert!(
        remedy.is_some_and(|l| l.contains("start Docker") && l.ends_with(APPLY)),
        "{stderr}"
    );
}

#[test]
fn a_version_probe_that_is_not_utf8_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("runner");
    fs::write(&program, "#!/bin/sh\nprintf 'v24.0\\377\\n'\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    for (runtime, var) in [
        ("python", "BLINDHUNK_PYTHON"),
        ("typescript", "BLINDHUNK_NODE"),
    ] {
        let out = command(dir.path(), &["demo", "--runtime", runtime, "--json"])
            .env(var, &program)
            .output()
            .unwrap();
        let (stdout, _) = text(out, 2);
        let want = "the version probe printed bytes that are not UTF-8";
        assert!(stdout.contains(want), "{runtime}: {stdout}");
    }
}

#[test]
fn a_relative_store_is_the_same_error_at_both_tiers() {
    let dir = tempfile::tempdir().unwrap();
    for args in [&ISOLATED[..], &ISOLATED[..3]] {
        let out = command(dir.path(), args)
            .env("BLINDHUNK_HOME", "relative")
            .output()
            .unwrap();
        let (_, stderr) = text(out, 3);
        let want = "BLINDHUNK_HOME must be an absolute path";
        assert!(stderr.contains(want), "{args:?}: {stderr}");
    }
    assert!(!dir.path().join("relative").exists());
}

/// A `docker` that answers like the real one until `fails`, and then quotes a URL with a login.
fn docker(dir: &Path, fails: &str, pad: usize) -> String {
    let bin = dir.join(fails);
    fs::create_dir(&bin).unwrap();
    let message = format!(
        "Error response from daemon: {} https://alice:hunter2-sentinel@registry.invalid/v2/ denied",
        "x".repeat(pad)
    );
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do\n  [ \"$a\" = {fails} ] && {{ echo '{message}' >&2; exit 1; }}\n  [ \"$a\" = version ] && {{ echo 29.0.0; exit 0; }}\ndone\nexit 0\n"
    );
    let path = bin.join("docker");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:/usr/bin:/bin", bin.display())
}

#[test]
fn a_login_in_docker_messages_is_never_shown() {
    let dir = tempfile::tempdir().unwrap();
    let shown = |args: &[&str], path: &str| {
        let out = command(dir.path(), args)
            .env("PATH", path)
            .output()
            .unwrap();
        let (stdout, stderr) = text(out, 2);
        let all = format!("{stdout}{stderr}");
        assert!(!all.contains("hunter2"), "{all}");
        all
    };
    let version = docker(dir.path(), "version", 0);
    let mut json = ISOLATED.to_vec();
    json.push("--json");
    for args in [&ISOLATED[..], &json] {
        let all = shown(args, &version);
        assert!(all.contains("@registry.invalid"), "{all}");
    }
    // The second padding makes the runner's quote of 240 characters end inside the password.
    let apply = ["demo", "prepare", "--runtime", "python", "--apply"];
    for pad in [0, 181] {
        let home = dir.path().join(pad.to_string());
        fs::create_dir(&home).unwrap();
        let create = docker(&home, "create", pad);
        let all = shown(&apply, &create);
        assert!(all.contains("the create step failed"), "{all}");
    }
}
