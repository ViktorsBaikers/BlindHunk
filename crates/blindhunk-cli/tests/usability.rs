//! What the text and the errors tell a user to do next. No test here needs a Docker daemon:
//! `DOCKER_HOST` names a socket that is not there.
#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};

use blindhunk_cli::prepare;

const BIN: &str = env!("CARGO_BIN_EXE_blindhunk");
const ISOLATED: [&str; 5] = ["demo", "--runtime", "python", "--tier", "isolated"];

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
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
    assert!(
        stdout.lines().any(|l| l.starts_with("  diagnostics: ")),
        "{stdout}"
    );
    // One cause, so one line: some ids, how many there are, the reason once.
    let checks: Vec<&str> = stdout
        .lines()
        .filter(|l| l.starts_with("  check"))
        .collect();
    assert_eq!(checks.len(), 1, "{stdout}");
    let line = checks[0];
    assert!(
        line.starts_with("  checks ") && line.contains("cell:old@base"),
        "{line}"
    );
    assert!(line.contains(" more ("), "{line}");
    assert!(
        line.contains(" in all): inconclusive refused: install or start Docker"),
        "{line}"
    );
    // Five ids, the rest counted.
    let named = line.split(" and ").next().unwrap_or_default();
    assert_eq!(named.matches(", ").count(), 4, "{line}");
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
    let help = format!("`{BIN} demo prepare --help`");
    assert!(stderr.contains(&help), "{stderr}");
    let (_, stderr) = run(dir.path(), &["demo", "--tier", "isolated"], 3);
    assert!(
        stderr.contains("`--runtime python` or `--runtime typescript`, or drop `--tier`"),
        "{stderr}"
    );
    let (help, _) = run(dir.path(), &["demo", "--help"], 0);
    // Each tier names its risk and what it needs.
    for (tier, risk, needs) in [
        ("trusted-local:", "with your permissions", "pytest"),
        ("isolated:", "shares the host kernel", "Docker 29"),
    ] {
        let line = help.lines().find(|l| l.trim().starts_with(tier));
        assert!(
            line.is_some_and(|l| l.contains(risk) && l.contains(needs)),
            "{help}"
        );
    }
}

#[test]
fn preparation_names_the_next_command() {
    let dir = tempfile::tempdir().unwrap();
    let preview = ["demo", "prepare", "--runtime", "python"];
    let (stdout, _) = run(dir.path(), &preview, 0);
    let apply_command = format!("{BIN} demo prepare --runtime python --apply");
    let last = format!("to prepare, run: {apply_command}");
    assert_eq!(stdout.lines().last(), Some(last.as_str()), "{stdout}");
    let apply = ["demo", "prepare", "--runtime", "python", "--apply"];
    let (_, stderr) = run(dir.path(), &apply, 2);
    let remedy = stderr.lines().find(|l| l.starts_with("remedy: "));
    assert!(
        remedy.is_some_and(|l| l.contains("start Docker") && l.ends_with(&apply_command)),
        "{stderr}"
    );
}

#[test]
fn preparation_names_the_program_as_it_was_called() {
    let dir = tempfile::tempdir().unwrap();
    let out = command(dir.path(), &["demo", "prepare", "--runtime", "python"])
        .arg0("./my tools/blindhunk")
        .output()
        .unwrap();
    let (stdout, _) = text(out, 0);
    let want = "to prepare, run: './my tools/blindhunk' demo prepare --runtime python --apply";
    assert_eq!(stdout.lines().last(), Some(want), "{stdout}");
    // A name that cannot be typed back gives the usual one.
    for program in [&b""[..], b"\xff"] {
        let out = command(dir.path(), &["demo", "prepare", "--runtime", "python"])
            .arg0(OsStr::from_bytes(program))
            .output()
            .unwrap();
        let (stdout, _) = text(out, 0);
        let want = "to prepare, run: blindhunk demo prepare --runtime python --apply";
        assert_eq!(stdout.lines().last(), Some(want), "{stdout}");
    }
    let apply = ["demo", "prepare", "--runtime", "python", "--apply"];
    let (_, stderr) = run(dir.path(), &apply, 2);
    assert!(
        stderr.contains("prepare: step 1/4: check or pull the image\n"),
        "{stderr}"
    );
}

/// The isolated tier's own mount is `/scratch`; a host path that starts like it is not it.
#[test]
fn a_host_path_in_a_docker_message_is_not_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let image = blindhunk_runner::oci::images::PYTHON.reference;
    let lock = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/retry/python/requirements-dev.txt");
    let lock = fs::read(lock).unwrap();
    // Looks prepared, so the run gets as far as making its container.
    let deps = prepare::deps_dir(
        &dir.path().join("home/cache"),
        prepare::Runtime::Python,
        &prepare::deps_key(image, &lock),
    );
    fs::create_dir_all(&deps).unwrap();
    let stamp = format!("{image}\n{}\n", blake3::hash(&lock).to_hex());
    fs::write(deps.join(".blindhunk-prepared"), stamp).unwrap();
    let message = "mkdir /scratch/user/scratch-data: no space left on device";
    let path = docker(dir.path(), "create", message);
    let mut json = ISOLATED.to_vec();
    json.push("--json");
    let out = command(dir.path(), &json)
        .env("PATH", path)
        .output()
        .unwrap();
    let (stdout, _) = text(out, 2);
    assert!(stdout.contains("the create step failed"), "{stdout}");
    assert!(!stdout.contains("{scratch}"), "{stdout}");
}

#[test]
fn a_version_probe_that_is_not_utf8_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("runner");
    script(&program, "#!/bin/sh\nprintf 'v24.0\\377\\n'\n");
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
        assert!(stdout.contains("malformed_output"), "{runtime}: {stdout}");
        assert!(
            !stdout.contains("runner_unavailable"),
            "{runtime}: {stdout}"
        );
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

/// An executable script that is ready to run.
fn script(path: &Path, text: &str) {
    let draft = path.with_extension("draft");
    fs::write(&draft, text).unwrap();
    fs::set_permissions(&draft, fs::Permissions::from_mode(0o755)).unwrap();
    // `cp` writes the file that runs: a write descriptor held here would be inherited by another
    // test's fork and make the script "Text file busy".
    let copy = Command::new("cp").arg("-p").args([&draft, path]).status();
    assert!(copy.unwrap().success());
}

/// A `docker` that answers like the real one until `fails`, and then says `message`.
fn docker(dir: &Path, fails: &str, message: &str) -> String {
    let bin = dir.join(fails);
    fs::create_dir(&bin).unwrap();
    let text = format!(
        "#!/bin/sh\nfor a in \"$@\"; do\n  [ \"$a\" = {fails} ] && {{ echo '{message}' >&2; exit 1; }}\n  [ \"$a\" = version ] && {{ echo 29.0.0; exit 0; }}\ndone\nexit 0\n"
    );
    script(&bin.join("docker"), &text);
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
    let login = |pad: usize| {
        format!(
            "Error response from daemon: {} https://alice:hunter2-sentinel@registry.invalid/v2/ denied",
            "x".repeat(pad)
        )
    };
    let version = docker(dir.path(), "version", &login(0));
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
        let create = docker(&home, "create", &login(pad));
        let all = shown(&apply, &create);
        assert!(all.contains("the create step failed"), "{all}");
    }
}
